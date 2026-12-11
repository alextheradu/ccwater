//! GitHub Copilot CLI: `<home>/session-state/*/events.jsonl` plus OpenTelemetry JSONL exports
//! (`<home>/otel/**/*.jsonl` and the file named by COPILOT_OTEL_FILE_EXPORTER_PATH).
//!
//! Three sources describe the same calls: per-call receipts (`session.usage_record`), cumulative
//! per-model snapshots (`session.shutdown`) and OpenTelemetry rows. The rules deciding which one
//! counts a call follow ccusage's copilot adapter, without its credit accounting.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::DateTime;
use serde::de::IgnoredAny;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

mod otel;

pub const PROVIDER: &str = "copilot";

/// The Copilot home (COPILOT_HOME replaces `~/.copilot`), then the explicit OpenTelemetry file.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let mut roots = match env.var("COPILOT_HOME") {
        Some(home) => vec![PathBuf::from(home)],
        None => env.home_dirs(&[".copilot"]),
    };
    roots.extend(env.var("COPILOT_OTEL_FILE_EXPORTER_PATH").map(PathBuf::from));
    roots
}

/// A root that is a file is an OpenTelemetry export; a directory is a Copilot home.
// shortcut: no date window, so "the latest shutdown visible through --until" is simply the latest
// shutdown. Port ccusage's visible/full cutoffs if parsing ever takes a date range.
pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut skipped = 0;
    let (mut snapshots, mut receipts) = (Vec::new(), Vec::new());
    let mut cwds: HashMap<String, String> = HashMap::new();
    for root in roots {
        let Ok(dir) = std::fs::read_dir(root.join("session-state")) else { continue };
        let mut sessions: Vec<PathBuf> = dir.filter_map(Result::ok).map(|entry| entry.path()).collect();
        sessions.sort();
        for session in sessions {
            let file = session.join("events.jsonl");
            let id = session.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if !id.is_empty() && file.is_file() {
                skipped += read_session(&file, id, &mut snapshots, &mut receipts);
                if let Some(cwd) = start_cwd(&file) {
                    cwds.insert(id.to_string(), cwd);
                }
            }
        }
    }

    let otel_roots: Vec<PathBuf> = roots.iter().map(|root| if root.is_file() { root.clone() } else { root.join("otel") }).collect();
    let is_otel = |path: &Path| path.extension().is_some_and(|ext| ext == "jsonl") || roots.iter().any(|root| root == path);
    let (otel, unreadable) = otel::load(&common::files(&otel_roots, is_otel));
    skipped += unreadable;

    let (intervals, covered_until) = shutdown_intervals(&snapshots, &otel);
    let receipts = dedupe_receipts(receipts);
    let replaced = rows_replaced_by_receipts(&otel, &receipts);
    let uncovered = otel.into_iter().enumerate().filter(|(i, row)| {
        let shutdown = covered_until.get(&(row.session.as_str(), row.model.as_str()));
        !replaced.contains(i) && shutdown.is_none_or(|until| row.ts > *until)
    });
    let events = intervals
        .into_iter()
        .chain(receipts)
        .chain(uncovered.map(|(_, row)| row))
        .filter_map(|e| {
            Some(UsageEvent {
                input: e.input,
                output: e.output,
                cache_read: e.cache_read,
                cache_write: e.cache_write,
                reasoning: e.reasoning,
                project: cwds.get(&e.session).cloned(),
                ..UsageEvent::new(PROVIDER, e.model, common::from_ms(e.ts)?)
            })
        })
        .collect();
    Parsed { events, skipped }
}

/// A receipt, a shutdown snapshot (or the interval between two) or an OpenTelemetry row.
#[derive(Clone, Default)]
struct Entry {
    /// Epoch milliseconds, the precision ccusage compares the sources at.
    ts: i64,
    session: String,
    model: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
    requests: u64,
    /// Identity among receipts or among snapshots. Unused for OpenTelemetry rows.
    key: String,
    response_id: Option<String>,
    service_request_id: Option<String>,
}

impl Entry {
    fn has_tokens(&self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write, self.reasoning].iter().any(|n| *n > 0)
    }

    fn since(&self, previous: &Entry) -> Entry {
        Entry {
            input: self.input.saturating_sub(previous.input),
            output: self.output.saturating_sub(previous.output),
            cache_read: self.cache_read.saturating_sub(previous.cache_read),
            cache_write: self.cache_write.saturating_sub(previous.cache_write),
            reasoning: self.reasoning.saturating_sub(previous.reasoning),
            requests: self.requests.saturating_sub(previous.requests),
            ..self.clone()
        }
    }
}

struct Receipt {
    entry: Entry,
    /// `accounting.sourceSessionId`: the session this call belongs to, whichever file holds it.
    source: Option<String>,
}

const SHUTDOWN: &str = "session.shutdown";
const CHECKPOINT: &str = "session.usage_checkpoint";
const RECEIPT: &str = "session.usage_record";

fn text(value: Option<&Value>) -> Option<&str> {
    Some(value?.as_str()?.trim()).filter(|text| !text.is_empty())
}

fn number(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Internal context-window suffixes are not part of the model's name.
fn normalize(model: &str) -> String {
    let model = model.trim();
    model.strip_suffix("-1m-internal").or_else(|| model.strip_suffix("-1m")).unwrap_or(model).to_string()
}

/// 1 for a line that is not JSON. Lines we do not need hold prompts and tool output, so they
/// are checked without being built.
fn malformed(line: &str) -> usize {
    usize::from(!line.trim().is_empty() && serde_json::from_str::<IgnoredAny>(line).is_err())
}

/// Session-state counters: input includes cache reads and writes, output includes reasoning.
fn session_entry(session: &str, model: String, ts: i64, usage: &Value, requests: u64) -> Entry {
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let (cache_read, cache_write) = (count("cacheReadTokens"), count("cacheWriteTokens"));
    Entry {
        ts,
        session: session.to_string(),
        model,
        input: count("inputTokens").saturating_sub(cache_read.saturating_add(cache_write)),
        output: count("outputTokens"),
        cache_read,
        cache_write,
        reasoning: count("reasoningTokens"),
        requests,
        ..Entry::default()
    }
}

/// The working directory a session started in: `data.context.cwd` of its first line, the
/// `session.start` event.
fn start_cwd(path: &Path) -> Option<String> {
    use std::io::BufRead;
    let mut first = String::new();
    std::io::BufReader::new(std::fs::File::open(path).ok()?).read_line(&mut first).ok()?;
    let event: Value = serde_json::from_str(&first).ok()?;
    (event.get("type")?.as_str()? == "session.start").then_some(())?;
    text(event.pointer("/data/context/cwd")).map(str::to_string)
}

fn read_session(path: &Path, session: &str, snapshots: &mut Vec<Entry>, receipts: &mut Vec<Receipt>) -> usize {
    let mut skipped = 0;
    // Shutdown and checkpoint totals include receipted calls. After the first receipt, or a
    // watermark saying receipts exist (possibly in another session's file), a snapshot would
    // count those calls a second time.
    let mut covered = false;
    let mut receipts_here = 0;
    let torn = common::read_lines(path, |line| {
        if ![SHUTDOWN, CHECKPOINT, RECEIPT].iter().any(|kind| line.contains(kind)) {
            skipped += malformed(line);
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            skipped += 1;
            return;
        };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
        let (id, data) = (text(event.get("id")), event.get("data"));
        let ts = text(event.get("timestamp")).and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp_millis());
        if kind == RECEIPT {
            let Some(usage) = data.and_then(|d| d.get("usage")).filter(|u| u.is_object()) else { return };
            let model = text(usage.get("model")).map(normalize).unwrap_or_default();
            let (Some(ts), false) = (ts, model.is_empty()) else {
                skipped += 1;
                return;
            };
            let accounting = usage.get("accounting");
            let sequence = accounting.and_then(|a| a.get("sequence")?.as_u64()).filter(|sequence| *sequence > 0);
            let source = accounting.and_then(|a| text(a.get("sourceSessionId"))).zip(sequence);
            // (sourceSessionId, sequence) names a call across every session file; an event id
            // only tells copies apart inside its own file.
            let key = match (source, id) {
                (Some((source, sequence)), _) => format!("usage-record:{source}:{sequence}"),
                (None, Some(id)) => format!("usage-record:{session}:event:{id}"),
                (None, None) => format!("usage-record:{session}:line:{receipts_here}"),
            };
            let entry = Entry {
                key,
                response_id: text(usage.get("apiCallId")).map(str::to_string),
                service_request_id: text(usage.get("serviceRequestId")).map(str::to_string),
                ..session_entry(session, model, ts, usage, 1)
            };
            receipts.push(Receipt { entry, source: source.map(|(source, _)| source.to_string()) });
            receipts_here += 1;
            covered = true;
            return;
        }
        if kind != SHUTDOWN && kind != CHECKPOINT {
            return;
        }
        let watermarks = data.and_then(|d| d.get("usageAccountingWatermarks")?.as_object());
        covered |= watermarks.is_some_and(|w| w.values().any(|sequence| sequence.as_u64().is_some_and(|s| s > 0)));
        // Checkpoints only carry credits; tokens come from the shutdown's per-model breakdown.
        let models = data.and_then(|d| d.get("modelMetrics")?.as_object()).filter(|_| kind == SHUTDOWN && !covered);
        for (logged_model, metrics) in models.into_iter().flatten() {
            let Some(usage) = metrics.get("usage").filter(|u| u.is_object()) else { continue };
            let Some(ts) = ts else {
                skipped += 1;
                return;
            };
            let requests = metrics.pointer("/requests/count").and_then(Value::as_u64).unwrap_or(0);
            let mut entry = session_entry(session, normalize(logged_model), ts, usage, requests);
            if entry.model.is_empty() || !entry.has_tokens() && requests == 0 {
                continue;
            }
            let counts = [entry.input, entry.output, entry.cache_read, entry.cache_write, entry.reasoning, requests];
            entry.key = match id {
                Some(id) => format!("shutdown:{session}:{id}:{}", entry.model),
                None => format!("shutdown:{session}:{ts}:{}:{counts:?}", entry.model),
            };
            snapshots.push(entry);
        }
    });
    skipped + torn
}

/// Each receipt identity counts once. Of several copies, keep the one in its source session's
/// own file, else the one in the lowest session id.
fn dedupe_receipts(receipts: Vec<Receipt>) -> Vec<Entry> {
    let rank = |r: &Receipt| (r.source.as_deref() != Some(r.entry.session.as_str()), r.entry.session.clone());
    let mut position: HashMap<String, usize> = HashMap::new();
    let mut kept: Vec<Receipt> = Vec::new();
    for receipt in receipts {
        match position.get(&receipt.entry.key).and_then(|at| kept.get_mut(*at)) {
            Some(first) if rank(&receipt) < rank(first) => *first = receipt,
            Some(_) => {}
            None => {
                position.insert(receipt.entry.key.clone(), kept.len());
                kept.push(receipt);
            }
        }
    }
    kept.into_iter().map(|receipt| receipt.entry).collect()
}

/// Snapshots are cumulative per (session, model): each is reported as what it adds to its
/// predecessor. Also returns, per pair, the time up to which the reported snapshots already
/// include the pair's OpenTelemetry rows.
fn shutdown_intervals<'a>(snapshots: &'a [Entry], otel: &[Entry]) -> (Vec<Entry>, HashMap<(&'a str, &'a str), i64>) {
    let mut latest: HashMap<&str, usize> = HashMap::new();
    for (i, snapshot) in snapshots.iter().enumerate() {
        let kept = latest.get(snapshot.key.as_str()).and_then(|kept| snapshots.get(*kept));
        if kept.is_none_or(|kept| kept.ts <= snapshot.ts) {
            latest.insert(&snapshot.key, i);
        }
    }
    let mut pairs: BTreeMap<(&str, &str), Vec<&Entry>> = BTreeMap::new();
    for (i, snapshot) in snapshots.iter().enumerate() {
        if latest.get(snapshot.key.as_str()) == Some(&i) {
            pairs.entry((&snapshot.session, &snapshot.model)).or_default().push(snapshot);
        }
    }
    let mut calls: HashMap<(&str, &str), Vec<i64>> = HashMap::new();
    for row in otel {
        calls.entry((&row.session, &row.model)).or_default().push(row.ts);
    }

    let (mut intervals, mut covered_until) = (Vec::new(), HashMap::new());
    for (pair, mut sorted) in pairs {
        sorted.sort_by_key(|snapshot| snapshot.ts);
        let calls = calls.get_mut(&pair).map(|calls| {
            calls.sort_unstable();
            calls.as_slice()
        });
        let reported = calls.and_then(|calls| otel_replacement_start(&sorted, calls)).unwrap_or(sorted.len());
        if let Some(last) = reported.checked_sub(1).and_then(|last| sorted.get(last)) {
            covered_until.insert(pair, last.ts);
        }
        let mut previous: Option<&Entry> = None;
        for snapshot in sorted.iter().take(reported) {
            let interval = previous.map_or_else(|| (*snapshot).clone(), |previous| snapshot.since(previous));
            if interval.has_tokens() || interval.requests > 0 {
                intervals.push(interval);
            }
            previous = Some(snapshot);
        }
    }
    (intervals, covered_until)
}

/// A resumed Copilot process restores the breakdown of the session's last shutdown, so the calls
/// of a process that died without one are in no snapshot. When the export holds more calls than
/// the snapshots report, counted from the first interval the export reaches, its rows replace
/// the snapshots from that interval on. Returns that interval's position.
fn otel_replacement_start(snapshots: &[&Entry], calls: &[i64]) -> Option<usize> {
    if snapshots.iter().any(|snapshot| snapshot.requests == 0) {
        return None; // no request counts to compare against
    }
    let (mut start, mut counted, mut exported, mut reported, mut previous) = (None, 0, 0, 0, 0);
    for (position, snapshot) in snapshots.iter().enumerate() {
        let through = calls.partition_point(|call| *call <= snapshot.ts);
        if start.is_none() && through > counted {
            start = Some(position);
        }
        if start.is_some() {
            exported += (through - counted) as u64;
            reported += snapshot.requests.saturating_sub(previous);
        }
        (counted, previous) = (through, snapshot.requests);
    }
    start.filter(|_| exported > reported)
}

/// A receipt and an OpenTelemetry row of the same call would count it twice, so each receipt
/// removes at most one row of its model. Returns the removed rows' positions.
fn rows_replaced_by_receipts(otel: &[Entry], receipts: &[Entry]) -> HashSet<usize> {
    fn call_id(entry: &Entry, service_request: bool) -> Option<&str> {
        if service_request { entry.service_request_id.as_deref() } else { entry.response_id.as_deref() }
    }
    let mut ordered: Vec<&Entry> = receipts.iter().collect();
    ordered.sort_by_key(|receipt| (receipt.ts, receipt.key.as_str()));
    let (mut matched, mut replaced) = (HashSet::new(), HashSet::new());
    // A service request id names one request, so it settles first. VS Code repeats one response
    // id on every call of a turn: receipts still unmatched take the nearest remaining row in time.
    for service_request in [true, false] {
        let mut rows_by_id: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, row) in otel.iter().enumerate() {
            if let Some(id) = call_id(row, service_request) {
                rows_by_id.entry(id).or_default().push(i);
            }
        }
        for (position, receipt) in ordered.iter().enumerate() {
            if matched.contains(&position) {
                continue;
            }
            let candidates = call_id(receipt, service_request).and_then(|id| rows_by_id.get(id));
            let nearest = candidates
                .into_iter()
                .flatten()
                .filter_map(|i| Some((*i, otel.get(*i)?)))
                .filter(|(i, row)| row.model == receipt.model && !replaced.contains(i))
                .min_by_key(|(i, row)| (row.ts.abs_diff(receipt.ts), row.ts, *i));
            if let Some((i, _)) = nearest {
                replaced.insert(i);
                matched.insert(position);
            }
        }
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};
    use serde_json::json;

    /// (time, model, [input, output, cache_read, cache_write, reasoning])
    type Row = (String, String, [u64; 5]);

    fn row(time: &str, model: &str, tokens: [u64; 5]) -> Row {
        (time.to_string(), model.to_string(), tokens)
    }

    fn rows(parsed: &Parsed) -> Vec<Row> {
        let mut rows: Vec<Row> = parsed
            .events
            .iter()
            .map(|e| {
                assert_eq!((e.provider, e.local), ("copilot", false));
                let time = e.timestamp.format("%m-%dT%H:%M:%S").to_string();
                (time, e.model.clone(), [e.input, e.output, e.cache_read, e.cache_write, e.reasoning])
            })
            .collect();
        rows.sort();
        rows
    }

    fn in_session(parsed: &Parsed, days: &[&str]) -> Vec<Row> {
        rows(parsed).into_iter().filter(|r| days.iter().any(|d| r.0.starts_with(d))).collect()
    }

    fn home() -> Parsed {
        parse(&[fixture("copilot/home")])
    }

    /// A Copilot home with one session (`session-1`) and one OpenTelemetry file.
    fn home_with(name: &str, session: &[String], otel: &[String]) -> Parsed {
        let dir = scratch(name);
        std::fs::create_dir_all(dir.join("session-state/session-1")).unwrap();
        std::fs::create_dir_all(dir.join("otel")).unwrap();
        std::fs::write(dir.join("session-state/session-1/events.jsonl"), session.join("\n")).unwrap();
        std::fs::write(dir.join("otel/otel.jsonl"), otel.join("\n")).unwrap();
        parse(&[dir])
    }

    /// Cumulative snapshot: every request so far cost 100 input and 10 output tokens.
    fn shutdown(id: &str, time: &str, requests: u64) -> String {
        let usage = json!({"inputTokens": requests * 100, "outputTokens": requests * 10});
        json!({"type": "session.shutdown", "id": id, "timestamp": time,
            "data": {"modelMetrics": {"test-model": {"usage": usage, "requests": {"count": requests}}}}})
        .to_string()
    }

    fn receipt(id: &str, time: &str, model: &str, ids: serde_json::Value) -> String {
        let mut usage = json!({"model": model, "inputTokens": 50, "outputTokens": 5});
        usage.as_object_mut().unwrap().extend(ids.as_object().unwrap().clone());
        json!({"type": "session.usage_record", "id": id, "timestamp": time, "data": {"usage": usage}}).to_string()
    }

    /// One-token chat span of `session-1`, with extra attributes merged in.
    fn span(id: &str, secs: u64, extra: serde_json::Value) -> String {
        let mut attributes = json!({"gen_ai.operation.name": "chat", "gen_ai.response.model": "test-model",
            "gen_ai.conversation.id": "session-1", "gen_ai.usage.input_tokens": 1, "gen_ai.usage.output_tokens": 1});
        attributes.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({"type": "span", "traceId": "trace-1", "spanId": id, "name": "chat test-model",
            "endTime": [secs, 0], "attributes": attributes})
        .to_string()
    }

    const DAY5_10H: u64 = 1_772_704_800; // 2026-03-05T10:00:00Z
    const HOUR: u64 = 3600;

    #[test]
    fn the_session_start_cwd_becomes_the_project_of_that_sessions_usage() {
        let p = home();
        assert!(p.events.iter().any(|e| e.project.as_deref() == Some("/work/receipts")));
        assert!(p.events.iter().any(|e| e.project.is_none()));
    }

    #[test]
    fn shutdown_snapshots_become_intervals_with_uncached_input_and_stripped_model_suffix() {
        assert_eq!(
            in_session(&home(), &["03-01", "03-02T11"]),
            [
                row("03-01T11:00:00", "claude-opus-4.6", [70, 50, 10, 20, 5]),
                row("03-02T11:00:00", "claude-opus-4.6", [80, 30, 10, 10, 5]),
                row("03-02T11:00:00", "gpt-5.4", [40, 10, 0, 0, 0]),
            ]
        );
    }

    #[test]
    fn receipts_count_once_each_and_supersede_later_and_watermarked_shutdowns() {
        // Kept: the shutdown before the first receipt, then one event per receipt identity. The
        // copy in the source session's own file wins over the one in `child` (10:00:09).
        assert_eq!(
            in_session(&home(), &["03-03"]),
            [
                row("03-03T09:00:00", "claude-sonnet-4.6", [100, 40, 300, 100, 0]),
                row("03-03T10:00:00", "claude-sonnet-4.6", [100, 80, 1000, 100, 20]),
                row("03-03T10:05:00", "claude-sonnet-4.6", [50, 60, 400, 50, 0]),
                row("03-03T10:06:00", "gpt-5.4", [100, 40, 200, 0, 0]),
            ]
        );
    }

    #[test]
    fn otel_rows_count_only_where_no_shutdown_receipt_or_other_copy_covers_them() {
        // Gone: the row before the latest shutdown, the row a receipt names, the second file's
        // copy of a span, the re-exported chat span and the inference log of the same response.
        assert_eq!(
            in_session(&home(), &["03-02T12", "03-04"]),
            [
                row("03-02T12:00:00", "claude-opus-4.6", [10, 14, 60, 30, 0]),
                row("03-04T08:00:00", "gpt-5.4", [7, 13, 0, 0, 5]),
            ]
        );
        assert_eq!(home().events.len(), 9);
    }

    #[test]
    fn malformed_and_undated_usage_is_counted_and_other_files_are_not_read() {
        // `not json`, the undated shutdown, the receipt without a model, the undated span, the torn row
        assert_eq!(home().skipped, 5);
    }

    #[test]
    fn explicit_exporter_file_is_read_as_otel_whatever_its_name() {
        let parsed = parse(&[fixture("copilot/home"), fixture("copilot/exported.log")]);
        assert_eq!(in_session(&parsed, &["03-05"]), [row("03-05T09:00:00", "gpt-5.4", [3, 4, 0, 0, 0])]);
        assert_eq!(parsed.events.len(), 10);
    }

    #[test]
    fn otel_rows_replace_shutdown_intervals_only_when_they_hold_more_calls() {
        let shutdowns = [shutdown("down-1", "2026-03-05T10:00:00.000Z", 2), shutdown("down-2", "2026-03-06T10:00:00.000Z", 3)];
        let call = |offset_hours: i64| span(&format!("span-{offset_hours}"), DAY5_10H.saturating_add_signed(offset_hours * HOUR as i64), json!({}));
        let one = |time: &str| row(time, "test-model", [1, 1, 0, 0, 0]);

        // A process died without a shutdown: six calls exported, three in the snapshots.
        let crashed = home_with("copilot-crashed", &shutdowns, &[call(-1), call(-2), call(10), call(11), call(22), call(23), call(25)]);
        assert!(rows(&crashed).iter().all(|r| r.2 == [1, 1, 0, 0, 0]));
        assert_eq!(crashed.events.len(), 7);

        // The export agrees with the snapshots: intervals win, the row after the last one stays.
        let agreeing = home_with("copilot-agreeing", &shutdowns, &[call(-1), call(-2), call(23), call(25)]);
        assert_eq!(
            rows(&agreeing),
            [
                row("03-05T10:00:00", "test-model", [200, 20, 0, 0, 0]),
                row("03-06T10:00:00", "test-model", [100, 10, 0, 0, 0]),
                one("03-06T11:00:00"),
            ]
        );

        // The export started after the first shutdown: that interval stays, rows replace the rest.
        let late = home_with("copilot-late", &shutdowns, &[call(10), call(11), call(23)]);
        assert_eq!(
            rows(&late),
            [
                row("03-05T10:00:00", "test-model", [200, 20, 0, 0, 0]),
                one("03-05T20:00:00"),
                one("03-05T21:00:00"),
                one("03-06T09:00:00"),
            ]
        );
    }

    #[test]
    fn a_receipt_replaces_one_otel_row_by_service_request_id_then_by_nearest_response_id() {
        let vscode = |id: &str, secs: u64, service: Option<&str>| {
            // Calls of one VS Code turn share a response id; their usage tells them apart.
            let mut ids = json!({"gen_ai.conversation.id": "vscode", "gen_ai.response.id": "turn-1", "gen_ai.usage.output_tokens": secs % 1000 + 1});
            if let Some(service) = service {
                ids["github.copilot.service_request_id"] = json!(service);
            }
            span(id, secs, ids)
        };
        let parsed = home_with(
            "copilot-receipt-match",
            &[
                receipt("rec-a", "2026-03-05T10:00:00.000Z", "test-model", json!({"apiCallId": "turn-1", "serviceRequestId": "svc-2"})),
                receipt("rec-b", "2026-03-05T10:04:50.000Z", "test-model", json!({"apiCallId": "turn-1"})),
                receipt("rec-c", "2026-03-05T10:00:00.000Z", "other-model", json!({"apiCallId": "turn-1"})),
            ],
            &[vscode("x", DAY5_10H, Some("svc-1")), vscode("y", DAY5_10H + 200, Some("svc-2")), vscode("z", DAY5_10H + 300, None)],
        );
        // rec-a takes `y` although `x` is nearer, rec-b takes `z`, rec-c names another model.
        assert_eq!(
            rows(&parsed),
            [
                row("03-05T10:00:00", "other-model", [50, 5, 0, 0, 0]),
                row("03-05T10:00:00", "test-model", [1, 801, 0, 0, 0]),
                row("03-05T10:00:00", "test-model", [50, 5, 0, 0, 0]),
                row("03-05T10:04:50", "test-model", [50, 5, 0, 0, 0]),
            ]
        );
    }

    #[test]
    fn otel_rows_take_model_and_session_from_their_trace_and_yield_to_chat_spans() {
        let dir = scratch("copilot-otel-shapes");
        let usage = json!({"gen_ai.usage.input_tokens": 9, "gen_ai.usage.output_tokens": 9});
        let lines = [
            // Sibling record of the trace: names the model and the session, carries no usage.
            json!({"type": "span", "traceId": "t1", "spanId": "tool", "name": "execute_tool",
                "attributes": {"gen_ai.request.model": "test-model-1m", "session.id": "session-1"}}),
            // Chat span that only reports a total, and its later complete copy.
            json!({"type": "span", "spanContext": {"traceId": "t1", "spanId": "chat"}, "name": "chat x", "timeUnixNano": "1772704800000000000",
                "attributes": {"gen_ai.usage.input_tokens": 100, "gen_ai.usage.total_tokens": 110}}),
            json!({"type": "span", "traceId": "t1", "spanId": "chat", "name": "chat x", "timestamp": 1_772_704_801_000_u64,
                "attributes": {"gen_ai.usage.input_tokens": 100, "gen_ai.usage.output_tokens": 10, "gen_ai.usage.total_tokens": 110}}),
            // Inherits session-1 and test-model from the trace, so the 09:00 shutdown covers it.
            json!({"type": "span", "traceId": "t1", "spanId": "early", "name": "chat x", "endTime": [DAY5_10H - 2 * HOUR, 0], "attributes": usage}),
            // Summaries of the same trace: the chat span outranks them.
            json!({"type": "span", "traceId": "t1", "spanId": "agent", "name": "invoke_agent copilot", "endTime": [DAY5_10H, 0], "attributes": usage}),
            json!({"traceId": "t1", "observedTimestamp": DAY5_10H, "body": "copilot_chat.agent.turn", "attributes": usage}),
            // No chat span in this trace: the agent turn log is all there is, once per turn index.
            json!({"traceId": "t2", "time": [DAY5_10H, 0], "attributes": {"event.name": "copilot_chat.agent.turn", "turn.index": 0,
                "gen_ai.usage.input_tokens": 9, "gen_ai.usage.output_tokens": 9}}),
            json!({"traceId": "t2", "time": [DAY5_10H + 5, 0], "attributes": {"event.name": "copilot_chat.agent.turn", "turn.index": 0,
                "gen_ai.usage.input_tokens": 9, "gen_ai.usage.output_tokens": 9}}),
        ];
        let file = dir.join("export.jsonl");
        std::fs::write(&file, lines.map(|l| l.to_string()).join("\n")).unwrap();
        let session = dir.join("session-state/session-1");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("events.jsonl"), shutdown("down-0", "2026-03-05T09:00:00.000Z", 1)).unwrap();

        let parsed = parse(&[dir, file]);
        // The total-only span bills the output its later copy recorded, at its own earlier time.
        assert_eq!(
            rows(&parsed),
            [
                row("03-05T09:00:00", "test-model", [100, 10, 0, 0, 0]),
                row("03-05T10:00:00", "test-model", [100, 10, 0, 0, 0]),
                row("03-05T10:00:00", "unknown", [9, 9, 0, 0, 0]),
            ]
        );
        assert_eq!(parsed.skipped, 0);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let parsed = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((parsed.events.len(), parsed.skipped), (0, 0));
    }

    #[test]
    fn roots_are_the_copilot_home_plus_the_explicit_exporter_file() {
        assert_eq!(roots(&Env::fake("/home/me", &[])), [PathBuf::from("/home/me/.copilot")]);
        let env = Env::fake("/home/me", &[("COPILOT_HOME", "/data/copilot"), ("COPILOT_OTEL_FILE_EXPORTER_PATH", "/tmp/export.jsonl")]);
        assert_eq!(roots(&env), [PathBuf::from("/data/copilot"), PathBuf::from("/tmp/export.jsonl")]);
    }
}
