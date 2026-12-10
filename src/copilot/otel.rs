//! Copilot's OpenTelemetry JSONL exports: chat spans, inference logs, agent turn logs and agent
//! summary spans, any of which may describe the same call, in one file or several.

use super::{Entry, malformed, normalize, number, text};
use crate::common;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Every distinct call in `files`, plus how many lines had to be skipped.
pub(super) fn load(files: &[PathBuf]) -> (Vec<Entry>, usize) {
    let (mut contexts, mut rows, mut skipped) = (HashMap::new(), Vec::new(), 0);
    for file in files {
        skipped += read_otel(file, &mut contexts, &mut rows);
    }
    (reconcile(rows, &contexts), skipped)
}

/// Record kinds that can describe one call, best first: a worse kind yields to a better one in
/// the same trace or with the same response id.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    ChatSpan,
    InferenceLog,
    AgentTurnLog,
    AgentSummarySpan,
}

/// (kind, trace id, span id or turn index). Equal keys are one call, in one file or several.
type CallKey = (&'static str, String, String);

struct OtelRow {
    source: Source,
    trace: Option<String>,
    call: Option<CallKey>,
    /// Token fields are filled in at the end; an empty model or session means the row has none
    /// of its own and takes its trace's.
    entry: Entry,
    /// Uncached input, output, cache write, cache read, reasoning, and what the reported total
    /// holds beyond those buckets. A row without output carries that excess in the output slot,
    /// so that it compares equal to a complete copy of the same call.
    counts: [u64; 6],
    /// How much of the output slot is that stand-in rather than recorded output.
    fallback: u64,
}

/// What the records of one trace say about it, for rows lacking a model or a session.
#[derive(Default)]
struct TraceContext {
    model: Option<String>,
    session: Option<(u8, String)>,
}

/// Session attributes with their trust: a conversation id beats an interaction id beats a
/// response id.
const SESSION_ATTRS: [(&str, u8); 6] = [
    ("gen_ai.conversation.id", 3),
    ("copilot_chat.session_id", 3),
    ("copilot_chat.chat_session_id", 3),
    ("session.id", 3),
    ("github.copilot.interaction_id", 2),
    ("gen_ai.response.id", 1),
];

fn read_otel(path: &Path, contexts: &mut HashMap<String, TraceContext>, rows: &mut Vec<OtelRow>) -> usize {
    let mut skipped = 0;
    let torn = common::read_lines(path, |line| {
        if !line.contains("\"attributes\"") {
            skipped += malformed(line);
            return;
        }
        match serde_json::from_str::<Value>(line).map_err(drop).and_then(|record| otel_row(&record, contexts)) {
            Ok(row) => rows.extend(row),
            Err(()) => skipped += 1,
        }
    });
    skipped + torn
}

/// Ok(None) = not a usage row, Err = usage that cannot be counted.
fn otel_row(record: &Value, contexts: &mut HashMap<String, TraceContext>) -> Result<Option<OtelRow>, ()> {
    let Some(attrs) = record.get("attributes").and_then(Value::as_object) else { return Ok(None) };
    let own = |key: &str| text(record.get(key));
    let attr = |key: &str| text(attrs.get(key));
    let trace = own("traceId").or_else(|| text(record.pointer("/spanContext/traceId"))).map(str::to_string);
    let span = own("spanId").or_else(|| text(record.pointer("/spanContext/spanId")));
    let model = ["gen_ai.response.model", "gen_ai.request.model"].iter().find_map(|key| attr(key));
    let session = SESSION_ATTRS.iter().filter_map(|(key, trust)| Some((*trust, attr(key)?.to_string()))).max_by_key(|(trust, _)| *trust);
    if let Some(trace) = &trace {
        let context = contexts.entry(trace.clone()).or_default();
        if context.model.is_none() {
            context.model = model.map(str::to_string);
        }
        if session.as_ref().map(|(trust, _)| trust) > context.session.as_ref().map(|(trust, _)| trust) {
            context.session.clone_from(&session);
        }
    }

    let is_span = match record.get("type").and_then(Value::as_str) {
        Some(kind) => kind == "span",
        None => {
            let present = |key: &&str| record.get(*key).is_some_and(|value| !value.is_null());
            own("name").is_some() && (own("spanId").or(own("traceId")).is_some() || ["startTime", "endTime", "duration", "kind"].iter().any(present))
        }
    };
    let named = |prefix: &str| own("name").is_some_and(|name| name.starts_with(prefix));
    let body = own("body").or_else(|| own("_body")).unwrap_or_default();
    let (operation, event) = (attr("gen_ai.operation.name"), attr("event.name"));
    let source = if is_span && (operation == Some("chat") || named("chat ")) {
        Source::ChatSpan
    } else if !is_span && (event == Some("gen_ai.client.inference.operation.details") || body.starts_with("GenAI inference:")) {
        Source::InferenceLog
    } else if !is_span && (event == Some("copilot_chat.agent.turn") || body.starts_with("copilot_chat.agent.turn")) {
        Source::AgentTurnLog
    } else if is_span && (operation == Some("invoke_agent") || named("invoke_agent ")) {
        Source::AgentSummarySpan
    } else {
        return Ok(None);
    };

    let count = |keys: &[&str]| keys.iter().filter_map(|key| number(attrs.get(*key))).find(|n| *n > 0).unwrap_or(0);
    let cache_read = count(&["gen_ai.usage.cache_read.input_tokens"]);
    let cache_write = count(&["gen_ai.usage.cache_write.input_tokens", "gen_ai.usage.cache_creation.input_tokens"]);
    // Like session-state, the input counter includes cache reads and writes.
    let input = count(&["gen_ai.usage.input_tokens"]).saturating_sub(cache_read.saturating_add(cache_write));
    let output = count(&["gen_ai.usage.output_tokens"]);
    let reasoning = count(&["gen_ai.usage.reasoning.output_tokens", "gen_ai.usage.reasoning_tokens"]);
    let total = count(&["gen_ai.usage.total_tokens", "gen_ai.usage.total.token_count"]);
    let sum = [input, output, cache_read, cache_write].iter().try_fold(0u64, |sum, n| sum.checked_add(*n)).ok_or(())?;
    let excess = total.saturating_sub(sum);
    if sum == 0 && excess == 0 {
        return Ok(None);
    }
    let ts = otel_ts(record).ok_or(())?;
    let turn = number(attrs.get("turn.index")).or_else(|| number(attrs.get("copilot_chat.turn.index")));
    let call = trace.clone().and_then(|trace| {
        Some(match source {
            Source::ChatSpan | Source::AgentSummarySpan => ("span", trace, span?.to_string()),
            Source::InferenceLog => ("log", trace, span?.to_string()),
            Source::AgentTurnLog => ("turn", trace, turn?.to_string()),
        })
    });
    let (output_slot, excess_slot, fallback) = if output == 0 { (excess, 0, excess) } else { (output, excess, 0) };
    let entry = Entry {
        ts,
        session: session.map(|(_, session)| session).unwrap_or_default(),
        model: model.unwrap_or_default().to_string(),
        requests: 1,
        response_id: attr("gen_ai.response.id").map(str::to_string),
        service_request_id: attr("github.copilot.service_request_id").map(str::to_string),
        ..Entry::default()
    };
    Ok(Some(OtelRow { source, trace, call, entry, counts: [input, output_slot, cache_write, cache_read, reasoning, excess_slot], fallback }))
}

/// Exporters write `[seconds, nanos]` pairs or scalars in seconds, milli-, micro- or nanoseconds.
fn otel_ts(record: &Value) -> Option<i64> {
    let valid = |ms: u64| i64::try_from(ms).ok().filter(|ms| common::from_ms(*ms).is_some());
    let pair = |key: &&str| {
        let pair = record.get(*key)?.as_array()?;
        valid(number(pair.first())?.checked_mul(1000)?.checked_add(number(pair.get(1))? / 1_000_000)?)
    };
    let scalar = |key: &&str| match number(record.get(*key))? {
        0 => None,
        nanos if nanos >= 100_000_000_000_000_000 => valid(nanos / 1_000_000),
        micros if micros >= 100_000_000_000_000 => valid(micros / 1000),
        millis if millis >= 10_000_000_000 => valid(millis),
        seconds => valid(seconds * 1000),
    };
    let nanos = || valid(number(record.get("timeUnixNano")).filter(|nanos| *nanos > 0)? / 1_000_000);
    let pairs = ["endTime", "startTime", "hrTime", "_hrTime", "time"];
    pairs.iter().find_map(pair).or_else(|| ["timestamp", "observedTimestamp"].iter().find_map(scalar)).or_else(nanos)
}

/// Settle which rows are distinct calls, across every file at once.
fn reconcile(mut rows: Vec<OtelRow>, contexts: &HashMap<String, TraceContext>) -> Vec<Entry> {
    for row in &mut rows {
        let context = row.trace.as_ref().and_then(|trace| contexts.get(trace));
        if row.entry.model.is_empty() {
            row.entry.model = context.and_then(|c| c.model.clone()).unwrap_or_else(|| "unknown".to_string());
        }
        row.entry.model = normalize(&row.entry.model);
        if row.entry.session.is_empty() {
            let inherited = context.and_then(|c| Some(c.session.as_ref()?.1.clone())).or_else(|| row.trace.clone());
            row.entry.session = inherited.unwrap_or_else(|| "unknown-session".to_string());
        }
    }

    // One call key is one call: keep its earliest copy. That copy takes the request ids its
    // other copies carry, and the smallest fallback among copies reporting the same usage.
    let mut earliest: HashMap<&CallKey, usize> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(call) = &row.call else { continue };
        let kept = earliest.entry(call).or_insert(i);
        if rows.get(*kept).is_some_and(|kept| row.entry.ts < kept.entry.ts) {
            *kept = i;
        }
    }
    let mut merged: HashMap<usize, (Option<String>, Option<String>, u64)> = HashMap::new();
    for row in &rows {
        let Some((i, first)) = row.call.as_ref().and_then(|call| earliest.get(call)).and_then(|i| Some((*i, rows.get(*i)?))) else { continue };
        let (response_id, service_request_id, fallback) =
            merged.entry(i).or_insert_with(|| (first.entry.response_id.clone(), first.entry.service_request_id.clone(), first.fallback));
        if response_id.is_none() {
            response_id.clone_from(&row.entry.response_id);
        }
        if service_request_id.is_none() {
            service_request_id.clone_from(&row.entry.service_request_id);
        }
        if first.entry.model == row.entry.model && first.counts == row.counts {
            *fallback = (*fallback).min(row.fallback);
        }
    }
    let mut position = 0..;
    rows.retain_mut(|row| match (row.call.is_some(), position.next().and_then(|i| merged.remove(&i))) {
        (false, _) => true,
        (true, None) => false,
        (true, Some((response_id, service_request_id, fallback))) => {
            (row.entry.response_id, row.entry.service_request_id, row.fallback) = (response_id, service_request_id, fallback);
            true
        }
    });

    // The CLI re-exports a chat span under new ids with the response id and usage of the
    // original: one call, at its earliest time. VS Code shares a response id across the calls of
    // a turn, hence the usage. A service request id names one request, so two different ones are
    // two calls even then.
    let mut copies: HashMap<_, Vec<(usize, u64)>> = HashMap::new();
    let mut repeated = HashSet::new();
    for (i, row) in rows.iter().enumerate() {
        let (Source::ChatSpan, Some(response_id)) = (row.source, row.entry.response_id.as_deref()) else { continue };
        let kept = copies.entry((response_id, row.entry.model.as_str(), row.counts)).or_default();
        let same_request = kept.iter_mut().find(|(kept, _)| {
            let kept_request = rows.get(*kept).and_then(|kept| kept.entry.service_request_id.as_ref());
            kept_request.zip(row.entry.service_request_id.as_ref()).is_none_or(|(kept, current)| kept == current)
        });
        let Some((first, fallback)) = same_request else {
            kept.push((i, row.fallback));
            continue;
        };
        *fallback = (*fallback).min(row.fallback);
        if rows.get(*first).is_some_and(|first| row.entry.ts < first.entry.ts) {
            repeated.insert(std::mem::replace(first, i));
        } else {
            repeated.insert(i);
        }
    }
    let fallbacks: HashMap<usize, u64> = copies.into_values().flatten().collect();

    let (mut best_in_trace, mut best_for_response) = (HashMap::<&str, Source>::new(), HashMap::<&str, Source>::new());
    for row in &rows {
        for (best, id) in [(&mut best_in_trace, &row.trace), (&mut best_for_response, &row.entry.response_id)] {
            if let Some(id) = id {
                let best = best.entry(id).or_insert(row.source);
                *best = row.source.min(*best);
            }
        }
    }
    let outranked = |row: &OtelRow| {
        let better = |best: &HashMap<&str, Source>, id: &Option<String>| id.as_deref().and_then(|id| best.get(id)).is_some_and(|best| *best < row.source);
        better(&best_in_trace, &row.trace) || better(&best_for_response, &row.entry.response_id)
    };
    let keep: Vec<bool> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| if row.source == Source::ChatSpan { !repeated.contains(&i) } else { !outranked(row) })
        .collect();

    rows.into_iter()
        .enumerate()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|((i, row), _)| {
            let fallback = fallbacks.get(&i).copied().unwrap_or(row.fallback);
            let [input, output_slot, cache_write, cache_read, reasoning, excess_slot] = row.counts;
            // Reasoning that the total shows to be outside output is added to it.
            // shortcut: the rest of the excess has no bucket and is dropped (ccusage shows it
            // only in totalTokens). Give it one if a real export ever reports such a remainder.
            let output = output_slot.saturating_sub(fallback).saturating_add(reasoning.min(excess_slot.max(fallback)));
            Entry { input, output, cache_read, cache_write, reasoning: reasoning.min(output), ..row.entry }
        })
        .collect()
}
