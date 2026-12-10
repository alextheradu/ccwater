//! Amp: `<data dir>/threads/**/*.json`, one thread per file. Usage is in the thread's
//! `usageLedger.events[]` (older schema) or on each assistant message's `usage` (current one).

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "amp";

/// Amp data directories. AMP_DATA_DIR (comma-separated) overrides the default.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let configured = env.list("AMP_DATA_DIR").filter(|dirs| !dirs.is_empty());
    configured.unwrap_or_else(|| env.home_dirs(&[".local/share/amp"]))
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let threads: Vec<PathBuf> = roots.iter().map(|root| root.join("threads")).collect();
    for path in common::files(&threads, |p| p.extension().is_some_and(|e| e == "json")) {
        match read_json(&path) {
            Ok(Some(thread)) if thread.is_object() => parse_thread(&thread, &mut parsed),
            Ok(None) => {}
            _ => parsed.skipped += 1,
        }
    }
    parsed
}

/// Ok(None) = empty file (created, not written yet), Err = unreadable or not JSON.
fn read_json(path: &Path) -> Result<Option<Value>, ()> {
    let bytes = std::fs::read(path).map_err(drop)?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes).map(Some).map_err(drop)
}

fn parse_thread(thread: &Value, parsed: &mut Parsed) {
    let no_messages = Vec::new();
    let messages = thread.get("messages").and_then(Value::as_array).unwrap_or(&no_messages);
    let ledger = thread.get("usageLedger").and_then(|ledger| ledger.get("events")).and_then(Value::as_array);
    // A ledger and the message usage beside it describe the same calls, so the ledger wins
    // whenever it exists, even when it is empty.
    let records: Vec<Option<UsageEvent>> = match ledger {
        Some(events) => {
            let cache = cache_by_message_id(messages);
            events.iter().filter_map(|event| ledger_record(event, &cache)).collect()
        }
        None => messages.iter().filter_map(message_record).collect(),
    };
    if text(thread, "id").is_none() {
        // ccusage rejects a thread that has usage but no id as a whole.
        parsed.skipped += usize::from(!records.is_empty());
        return;
    }
    for record in records {
        match record {
            Some(event) => parsed.events.push(event),
            None => parsed.skipped += 1,
        }
    }
}

/// (cache write, cache read) of each assistant message with a numeric id: ledger events only
/// carry input and output, and point at the message that has the rest.
fn cache_by_message_id(messages: &[Value]) -> HashMap<i64, (u64, u64)> {
    let assistants = messages.iter().filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"));
    assistants
        .filter_map(|m| {
            let usage = m.get("usage").unwrap_or(&Value::Null);
            let cache = (count(usage, "cacheCreationInputTokens"), count(usage, "cacheReadInputTokens"));
            Some((m.get("messageId")?.as_i64()?, cache))
        })
        .collect()
}

/// None = not a usage record. Some(None) = usage that lacks a model or a timestamp.
fn ledger_record(event: &Value, cache: &HashMap<i64, (u64, u64)>) -> Option<Option<UsageEvent>> {
    let tokens = event.get("tokens").filter(|t| t.is_object())?;
    let message = event.get("toMessageId").and_then(Value::as_i64);
    let (cache_write, cache_read) = message.and_then(|id| cache.get(&id).copied()).unwrap_or_default();
    let counts = counted(count(tokens, "input"), count(tokens, "output"), cache_write, cache_read, count(tokens, "total"))?;
    Some(event_for(counts, text(event, "model"), time(event)))
}

fn message_record(message: &Value) -> Option<Option<UsageEvent>> {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let usage = message.get("usage").filter(|u| u.is_object())?;
    let counts = counted(
        count(usage, "inputTokens"),
        count(usage, "outputTokens"),
        count(usage, "cacheCreationInputTokens"),
        count(usage, "cacheReadInputTokens"),
        count(usage, "totalTokens"),
    )?;
    let model = text(usage, "model").or_else(|| text(message, "model"));
    Some(event_for(counts, model, time(usage).or_else(|| time(message))))
}

/// `[input, output, cache_write, cache_read]`, or None when the record counts no tokens.
fn counted(input: u64, output: u64, cache_write: u64, cache_read: u64, total: u64) -> Option<[u64; 4]> {
    let known = input.saturating_add(output).saturating_add(cache_write).saturating_add(cache_read);
    // Tokens of the reported total that no counter explains have no known kind.
    // shortcut: they are counted as input (ccusage keeps them in a separate total-only bucket),
    // revisit if UsageEvent gets a counter for unclassified tokens.
    let input = input.saturating_add(total.saturating_sub(known));
    (known > 0 || total > 0).then_some([input, output, cache_write, cache_read])
}

fn event_for(counts: [u64; 4], model: Option<&str>, timestamp: Option<DateTime<Utc>>) -> Option<UsageEvent> {
    let [input, output, cache_write, cache_read] = counts;
    Some(UsageEvent { input, output, cache_read, cache_write, ..UsageEvent::new(PROVIDER, model?, timestamp?) })
}

fn count(record: &Value, key: &str) -> u64 {
    record.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn text<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn time(record: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text(record, "timestamp")?).ok().map(|t| t.to_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};

    fn parsed() -> Parsed {
        parse(&[fixture("amp")])
    }

    fn tokens(p: &Parsed, model: &str) -> Vec<(u64, u64, u64, u64)> {
        let mut events: Vec<_> = p.events.iter().filter(|e| e.model == model).collect();
        events.sort_by_key(|e| e.timestamp);
        events.iter().map(|e| (e.input, e.output, e.cache_read, e.cache_write)).collect()
    }

    #[test]
    fn ledger_events_take_cache_breakdown_from_the_message_they_point_to() {
        let p = parsed();
        assert_eq!(tokens(&p, "claude-sonnet-4-20250514"), [(1200, 340, 7000, 500)]);
        let e = p.events.iter().find(|e| e.model == "claude-sonnet-4-20250514").unwrap();
        assert_eq!((e.provider, e.timestamp.to_rfc3339().as_str()), ("amp", "2026-01-30T23:30:00+00:00"));
    }

    #[test]
    fn ledger_wins_over_message_usage_and_offsets_are_converted_to_utc() {
        let p = parsed();
        // The haiku message usage in T-ledger.json (99/99) must not appear: only T-messages.json's.
        assert_eq!(tokens(&p, "claude-haiku-4-5-20251001"), [(10, 178, 11372, 986)]);
        let e = p.events.iter().find(|e| e.cache_read == 12000).unwrap();
        assert_eq!((e.model.as_str(), e.input, e.output), ("gpt-5", 0, 0));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-31T01:00:00+00:00");
    }

    #[test]
    fn message_usage_is_read_when_there_is_no_ledger() {
        let p = parsed();
        assert_eq!(
            tokens(&p, "gpt-5"),
            // message-level model and timestamp, T-ledger e2, then the two total-only records
            [(5, 42, 0, 0), (0, 0, 12000, 0), (345, 0, 0, 0), (345, 0, 0, 0)]
        );
        assert_eq!(tokens(&p, "gemini-3-pro"), [(11, 22, 0, 0)]);
    }

    #[test]
    fn counts_only_broken_usage_records_and_broken_files() {
        let p = parsed();
        assert_eq!(p.events.len(), 7);
        // ledger: no model, no timestamp; messages: no model, no timestamp; no thread id; truncated file
        assert_eq!(p.skipped, 6);
        assert!(p.events.iter().all(|e| e.dedupe_key.is_none() && !e.local && e.reasoning == 0));
    }

    #[test]
    fn an_empty_events_array_does_not_fall_back_to_messages() {
        let dir = scratch("amp-empty-events");
        std::fs::create_dir_all(dir.join("threads")).unwrap();
        let body = r#"{"id":"T-x","usageLedger":{"events":[]},"messages":[{"role":"assistant","usage":{"model":"gpt-5","inputTokens":5,"timestamp":"2026-01-01T00:00:00Z"}}]}"#;
        std::fs::write(dir.join("threads/T-x.json"), body).unwrap();
        let p = parse(&[dir]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_default_to_local_share_and_env_overrides() {
        assert_eq!(roots(&Env::fake("/h", &[])), [PathBuf::from("/h/.local/share/amp")]);
        assert_eq!(roots(&Env::fake("/h", &[("AMP_DATA_DIR", "/a, /b")])), [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(roots(&Env::fake("/h", &[("AMP_DATA_DIR", " ")])), [PathBuf::from("/h/.local/share/amp")]);
    }
}
