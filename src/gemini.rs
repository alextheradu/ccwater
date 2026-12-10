//! Gemini CLI: every `*.json` and `*.jsonl` below `${GEMINI_DATA_DIR:-~/.gemini/tmp}`.
//! Accounting rules ported from ccusage's gemini adapter (MIT).

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "gemini";

type Record = Map<String, Value>;

/// GEMINI_DATA_DIR (comma-separated) replaces the default root.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    env.list("GEMINI_DATA_DIR").unwrap_or_else(|| env.home_dirs(&[".gemini/tmp"]))
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let is_jsonl = |p: &Path| p.extension().is_some_and(|e| e == "jsonl");
    for path in common::files(roots, |p| is_jsonl(p) || p.extension().is_some_and(|e| e == "json")) {
        if is_jsonl(&path) { parse_jsonl(&path, &mut parsed) } else { parse_json(&path, &mut parsed) }
    }
    parsed
}

/// A whole-file document: a session with `messages`, one message, or a stats report.
fn parse_json(path: &Path, parsed: &mut Parsed) {
    let Some(doc) = std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else {
        parsed.skipped += 1;
        return;
    };
    // Anything else is not a chat, e.g. the `logs.json` prompt array next to the sessions.
    let Value::Object(doc) = doc else { return };
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok().map(DateTime::<Utc>::from);
    if let Some(messages) = doc.get("messages").and_then(Value::as_array) {
        let start = time_in(&doc, &["startTime", "lastUpdated"]).or(mtime);
        for message in messages.iter().filter_map(Value::as_object).filter(|m| is_gemini(m)) {
            parsed.events.extend(direct(message, None, start, &mut parsed.skipped));
        }
    } else if is_gemini(&doc) {
        parsed.events.extend(direct(&doc, None, mtime, &mut parsed.skipped));
    } else {
        parsed.events.extend(stats(&doc, name(&doc, "model"), mtime, &mut parsed.skipped));
    }
}

fn parse_jsonl(path: &Path, parsed: &mut Parsed) {
    let mut model: Option<String> = None;
    let mut events: Vec<UsageEvent> = Vec::new();
    let mut slots: HashMap<String, usize> = HashMap::new();
    let mut skipped = 0;
    let torn = common::read_lines(path, |line| {
        if line.trim().is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            skipped += 1;
            return;
        };
        let Value::Object(record) = value else { return };
        if let Some(m) = name(&record, "model") {
            model = Some(m.to_string());
        }
        if !is_gemini(&record) {
            events.extend(stats(&record, model.as_deref(), None, &mut skipped));
            return;
        }
        let Some(event) = direct(&record, model.as_deref(), None, &mut skipped) else { return };
        // A message can be written again under the same id with updated counts: the last one wins.
        let slot = name(&record, "id").map(|id| *slots.entry(id.to_string()).or_insert(events.len()));
        match slot.and_then(|i| events.get_mut(i)) {
            Some(previous) => *previous = event,
            None => events.push(event),
        }
    });
    parsed.events.extend(events);
    parsed.skipped += skipped + torn;
}

fn is_gemini(record: &Record) -> bool {
    record.get("type").and_then(Value::as_str) == Some("gemini")
}

/// Trimmed string field, None when blank or not a string.
fn name<'a>(record: &'a Record, key: &str) -> Option<&'a str> {
    record.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn time_in(record: &Record, keys: &[&str]) -> Option<DateTime<Utc>> {
    let parse = |key: &&str| DateTime::parse_from_rfc3339(record.get(*key)?.as_str()?).ok();
    keys.iter().find_map(parse).map(|t| t.with_timezone(&Utc))
}

/// The record's own time, else the fallback. Usage that cannot be dated is counted as skipped.
fn dated(record: &Record, fallback: Option<DateTime<Utc>>, skipped: &mut usize) -> Option<DateTime<Utc>> {
    let time = time_in(record, &["timestamp", "created_at"]).or(fallback);
    if time.is_none() {
        *skipped += 1;
    }
    time
}

/// One assistant message with its own `tokens` block.
fn direct(record: &Record, model_hint: Option<&str>, fallback: Option<DateTime<Utc>>, skipped: &mut usize) -> Option<UsageEvent> {
    let tokens = tokens(record.get("tokens").and_then(Value::as_object), skipped)?;
    let usage = build(name(record, "model").or(model_hint), &tokens, true)?;
    Some(UsageEvent { timestamp: dated(record, fallback, skipped)?, ..usage })
}

/// A `stats` report (`stats` or `result.stats`): per-model token blocks, else one flat block.
fn stats(record: &Record, model_hint: Option<&str>, fallback: Option<DateTime<Utc>>, skipped: &mut usize) -> Vec<UsageEvent> {
    let own = record.get("stats").filter(|v| !v.is_null());
    let Some(stats) = own.or_else(|| record.get("result")?.get("stats")).and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut usages = Vec::new();
    for (model, data) in stats.get("models").and_then(Value::as_object).into_iter().flatten() {
        let block = data.get("tokens").and_then(Value::as_object);
        usages.extend(tokens(block, skipped).and_then(|t| build(Some(model), &t, false)));
    }
    if usages.is_empty() {
        usages.extend(tokens(Some(stats), skipped).and_then(|t| build(model_hint.or(Some("unknown")), &t, false)));
    }
    if usages.is_empty() {
        return usages;
    }
    let Some(timestamp) = dated(record, fallback, skipped) else { return Vec::new() };
    usages.into_iter().map(|usage| UsageEvent { timestamp, ..usage }).collect()
}

struct Tokens {
    input: u64,
    output: u64,
    cached: u64,
    thoughts: u64,
    tool: u64,
    total: Option<u64>,
}

/// None when there is no token block, or when its counts do not fit u64 (counted as skipped).
fn tokens(block: Option<&Record>, skipped: &mut usize) -> Option<Tokens> {
    let block = block?;
    let pick = |keys: &[&str]| keys.iter().find_map(|key| count(block.get(*key)?));
    let t = Tokens {
        input: pick(&["input", "prompt", "input_tokens", "prompt_tokens"]).unwrap_or(0),
        output: pick(&["output", "candidates", "output_tokens", "candidates_tokens"]).unwrap_or(0),
        cached: pick(&["cached", "cached_tokens"]).unwrap_or(0),
        thoughts: pick(&["thoughts", "reasoning", "thoughts_tokens", "reasoning_tokens"]).unwrap_or(0),
        tool: pick(&["tool", "tool_tokens"]).unwrap_or(0),
        total: pick(&["total", "total_tokens"]),
    };
    let sum = [t.output, t.cached, t.thoughts, t.tool].iter().try_fold(t.input, |sum, n| sum.checked_add(*n));
    if sum.is_none() {
        *skipped += 1;
    }
    sum.map(|_| t)
}

/// Counts can be floats: truncate them, clamp negatives to zero.
fn count(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_f64().filter(|f| f.is_finite()).map(|f| f.max(0.0) as u64))
}

/// Counters for one request, timestamp still unset. None when there is no model or nothing to count.
fn build(model: Option<&str>, t: &Tokens, session_message: bool) -> Option<UsageEvent> {
    let model = model.filter(|m| !m.trim().is_empty())?;
    // Stats blocks count cached tokens inside the prompt. A session message only proves that when
    // its total adds up without them; otherwise ccusage keeps `cached` beside the prompt.
    let sum_without_cached = t.input.saturating_add(t.output).saturating_add(t.thoughts).saturating_add(t.tool);
    let cached_inside = !session_message || t.total == Some(sum_without_cached);
    let prompt = if cached_inside { t.input.saturating_sub(t.cached) } else { t.input };
    let event = UsageEvent {
        input: prompt.saturating_add(t.tool),
        // Gemini reports thoughts outside the candidates count, and bills them as output.
        output: t.output.saturating_add(t.thoughts),
        cache_read: t.cached,
        reasoning: t.thoughts,
        ..UsageEvent::new(PROVIDER, model, DateTime::UNIX_EPOCH)
    };
    (event.input > 0 || event.output > 0 || event.cache_read > 0).then_some(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};
    use crate::usage::UsageEvent;

    fn parsed() -> Parsed {
        parse(&[fixture("gemini/tmp")])
    }

    fn counts(e: &UsageEvent) -> (u64, u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)
    }

    fn at<'a>(p: &'a Parsed, ts: &str) -> &'a UsageEvent {
        p.events.iter().find(|e| e.timestamp.to_rfc3339() == ts).unwrap_or_else(|| panic!("no event at {ts}"))
    }

    #[test]
    fn cached_inside_the_prompt_is_subtracted_and_thoughts_join_output() {
        let p = parsed();
        let e = at(&p, "2026-03-01T10:00:03+00:00");
        assert_eq!((e.provider, e.model.as_str()), ("gemini", "gemini-3-flash-preview"));
        // 1000 prompt - 600 cached + 5 tool; 20 candidates + 30 thoughts
        assert_eq!(counts(e), (405, 50, 600, 0, 30));
        assert_eq!(e.dedupe_key, None);
    }

    #[test]
    fn a_rewritten_message_id_keeps_only_its_last_version() {
        let p = parsed();
        assert!(p.events.iter().all(|e| e.timestamp.to_rfc3339() != "2026-03-01T10:00:02+00:00"));
    }

    #[test]
    fn without_a_total_cached_is_kept_beside_the_prompt_and_model_is_inherited() {
        let p = parsed();
        let e = at(&p, "2026-03-01T10:00:04+00:00");
        assert_eq!(e.model, "gemini-3-flash-preview");
        assert_eq!(counts(e), (200, 10, 100, 0, 0));
    }

    #[test]
    fn stats_records_yield_one_event_per_model_with_cached_subtracted() {
        let p = parsed();
        let e = at(&p, "2026-03-01T10:00:05+00:00");
        assert_eq!(e.model, "gemini-2.5-pro");
        assert_eq!(counts(e), (300, 50, 200, 0, 10));
    }

    #[test]
    fn fractional_counts_are_truncated() {
        assert_eq!(counts(at(&parsed(), "2026-03-01T10:00:07+00:00")), (12, 3, 0, 0, 0));
    }

    #[test]
    fn whole_file_json_reads_gemini_messages_and_falls_back_to_the_session_start() {
        let p = parsed();
        assert_eq!(counts(at(&p, "2026-03-02T08:00:02+00:00")), (300, 40, 0, 0, 15));
        assert_eq!(counts(at(&p, "2026-03-02T08:00:00+00:00")), (50, 5, 0, 0, 0));
    }

    #[test]
    fn counts_events_and_skips_across_the_fixture() {
        let p = parsed();
        assert_eq!(p.events.len(), 6);
        // jsonl: broken line, undated usage, u64 overflow. json: broken.json.
        assert_eq!(p.skipped, 4);
    }

    #[test]
    fn whole_file_usage_without_any_timestamp_uses_the_file_mtime() {
        let dir = scratch("gemini-mtime");
        let path = dir.join("chat.json");
        std::fs::write(&path, r#"{"type":"gemini","model":"gemini-2.5-pro","tokens":{"input":10,"output":2}}"#).unwrap();
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_767_312_000);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        let p = parse(&[dir]);
        assert_eq!(p.skipped, 0);
        assert_eq!(p.events.len(), 1);
        assert_eq!(p.events[0].timestamp.timestamp(), 1_767_312_000);
    }

    #[test]
    fn whole_file_stats_document_uses_the_top_level_model() {
        let dir = scratch("gemini-stats");
        std::fs::write(
            dir.join("out.json"),
            r#"{"model":"gemini-2.5-flash","created_at":"2026-03-03T00:00:00Z","result":{"stats":{"input_tokens":90,"output_tokens":9,"cached_tokens":40}}}"#,
        )
        .unwrap();
        let p = parse(&[dir]);
        assert_eq!(p.events.len(), 1);
        assert_eq!(p.events[0].model, "gemini-2.5-flash");
        assert_eq!(counts(&p.events[0]), (50, 9, 40, 0, 0));
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_default_to_gemini_tmp_and_the_env_list_replaces_it() {
        assert_eq!(roots(&Env::fake("/home/me", &[])), vec![PathBuf::from("/home/me/.gemini/tmp")]);
        assert_eq!(
            roots(&Env::fake("/home/me", &[("GEMINI_DATA_DIR", "/a, /b")])),
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
    }
}
