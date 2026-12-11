//! Grok Build CLI: `<GROK_HOME>/sessions/<cwd>/<session>/updates.jsonl`, `turn_completed` rows.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "grok";

/// The `sessions` directory. GROK_HOME names a single home, not a list.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    match env.var("GROK_HOME") {
        Some(home) => vec![Path::new(home).join("sessions")],
        None => env.home_dirs(&[".grok/sessions"]),
    }
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for path in common::files(roots, |p| p.file_name().is_some_and(|n| n == "updates.jsonl")) {
        let summary = std::fs::read_to_string(path.with_file_name("summary.json")).ok();
        let summary: Value = summary.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        let dir = path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy());
        let project = path.parent().and_then(Path::parent).and_then(Path::file_name).and_then(|n| percent_decode(&n.to_string_lossy()));
        let session = Session {
            project: project.as_deref(),
            file: &path.to_string_lossy(),
            id: text(&summary["info"], "id").or(dir.as_deref()).unwrap_or("unknown"),
            model: text(&summary, "current_model_id").unwrap_or("unknown"),
        };
        let (events, skipped) = (&mut parsed.events, &mut parsed.skipped);
        let torn = common::read_lines(&path, |line| {
            if line.trim().is_empty() {
                return;
            }
            match serde_json::from_str::<Value>(line).map_err(drop).and_then(|v| turn(&v, &session)) {
                Ok(found) => events.extend(found),
                Err(()) => *skipped += 1,
            }
        });
        parsed.skipped += torn;
    }
    parsed
}

struct Session<'a> {
    /// The working directory, percent-encoded as the session's parent directory name.
    project: Option<&'a str>,
    file: &'a str,
    id: &'a str,
    /// For turns that log totals without a per-model breakdown.
    model: &'a str,
}

/// `%2FUsers%2Fme` -> `/Users/me`. None unless the result is an absolute path: other directory
/// names are not working directories.
fn percent_decode(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok().filter(|p| p.starts_with('/') || p.get(1..3) == Some(":\\"))
}

/// Trimmed string field, None when missing, not a string or blank.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).filter(|&n| n > 0)
}

/// The events of one line: one per model of a completed turn. Err = usage we cannot date.
fn turn(v: &Value, session: &Session) -> Result<Vec<UsageEvent>, ()> {
    let params = &v["params"];
    let usage = &params["update"]["usage"];
    if params["update"]["sessionUpdate"].as_str() != Some("turn_completed") || !usage.is_object() {
        return Ok(Vec::new());
    }
    let rows: Vec<(&str, &Value)> = match usage["modelUsage"].as_object().filter(|models| !models.is_empty()) {
        Some(models) => models.iter().map(|(model, row)| (model.as_str(), row)).collect(),
        None => vec![(session.model, usage)],
    };
    let meta = &params["_meta"];
    let mut events = Vec::new();
    for (model, row) in rows {
        let n = |key: &str| row[key].as_u64().unwrap_or(0);
        // inputTokens is the whole prompt: cache reads and cache writes are both inside it.
        let prompt = n("inputTokens");
        let cache_read = n("cachedReadTokens").min(prompt);
        let cache_write = n("cacheCreationTokens").min(prompt - cache_read);
        let input = prompt - cache_read - cache_write;
        let (output, reasoning) = (n("outputTokens"), n("reasoningTokens"));
        if prompt == 0 && output == 0 && reasoning == 0 {
            continue;
        }
        // Milliseconds from the agent first, then the envelope's seconds.
        let timestamp = int(&meta["agentTimestampMs"])
            .and_then(common::from_ms)
            .or_else(|| int(&v["timestamp"]).and_then(common::from_secs))
            .ok_or(())?;
        // Grok can export one server event into several sessions, so event ids dedupe across
        // files. Turns without one only dedupe against identical rows of the same file.
        let dedupe_key = match text(meta, "eventId") {
            Some(event) => format!("event:{event}:{model}"),
            None => format!(
                "content:{}:{}:{}:{model}:{input}:{output}:{cache_read}:{cache_write}:{reasoning}",
                session.file,
                text(params, "sessionId").unwrap_or(session.id),
                timestamp.timestamp_millis()
            ),
        };
        events.push(UsageEvent {
            input,
            output, // reasoning is already inside outputTokens
            cache_read,
            cache_write,
            reasoning: reasoning.min(output),
            dedupe_key: Some(dedupe_key),
            project: session.project.map(str::to_string),
            ..UsageEvent::new(PROVIDER, model, timestamp)
        });
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture;

    fn parsed() -> Parsed {
        parse(&[fixture("grok/sessions")])
    }

    fn find<'a>(p: &'a Parsed, key: &str) -> Vec<&'a UsageEvent> {
        p.events.iter().filter(|e| e.dedupe_key.as_deref() == Some(key)).collect()
    }

    fn counts(e: &UsageEvent) -> (u64, u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)
    }

    #[test]
    fn input_loses_cache_reads_and_writes_and_reasoning_stays_inside_output() {
        let p = parsed();
        let e = find(&p, "event:evt-1:grok-4.5-build")[0];
        assert_eq!((e.provider, e.model.as_str()), ("grok", "grok-4.5-build"));
        assert_eq!(counts(e), (300, 200, 600, 100, 50));
        // agentTimestampMs (milliseconds) beats the envelope timestamp (seconds)
        assert_eq!(e.timestamp.to_rfc3339(), "2025-06-15T15:06:40.123+00:00");
    }

    #[test]
    fn each_model_of_a_turn_is_its_own_event_dated_by_the_envelope_seconds() {
        let p = parsed();
        let build = find(&p, "event:evt-2:grok-4.5-build")[0];
        let fast = find(&p, "event:evt-2:grok-fast")[0];
        assert_eq!(counts(build), (30, 5, 20, 0, 0));
        assert_eq!(counts(fast), (40, 4, 0, 0, 0));
        assert_eq!(fast.timestamp.to_rfc3339(), "2025-06-15T15:08:20+00:00");
    }

    #[test]
    fn the_session_directory_names_the_project() {
        let p = parsed();
        assert!(!p.events.is_empty() && p.events.iter().all(|e| e.project.as_deref() == Some("/tmp/proj")));
    }

    #[test]
    fn percent_encoded_session_directories_decode_to_absolute_paths_only() {
        assert_eq!(percent_decode("%2FUsers%2Fme%2FHack%20Club").as_deref(), Some("/Users/me/Hack Club"));
        assert_eq!(percent_decode("C%3A%5Cwork").as_deref(), Some("C:\\work"));
        assert_eq!(percent_decode("sessions"), None);
        assert_eq!(percent_decode("%2Fbad%2"), Some("/bad%2".into()));
    }

    #[test]
    fn turn_totals_fall_back_to_the_summary_model_then_unknown_and_cache_is_clamped() {
        let p = parsed();
        let e = find(&p, "event:evt-4:grok-default")[0];
        assert_eq!(counts(e), (0, 3, 50, 0, 0));
        assert_eq!(counts(find(&p, "event:evt-5:unknown")[0]), (11, 1, 0, 0, 0));
    }

    #[test]
    fn an_event_exported_into_two_sessions_shares_one_key() {
        let p = parsed();
        assert_eq!(find(&p, "event:evt-1:grok-4.5-build").len(), 2);
        assert_eq!(p.events.len(), 9);
        // evt-1 twice, and two identical turns without an event id
        assert_eq!(crate::usage::dedupe(p.events).len(), 7);
    }

    #[test]
    fn turns_without_event_id_dedupe_on_content_including_reasoning() {
        let p = parsed();
        let eventless: Vec<_> = p.events.iter().filter(|e| e.dedupe_key.as_deref().is_some_and(|k| k.starts_with("content:"))).collect();
        assert_eq!(eventless.len(), 3);
        assert_eq!(eventless[0].dedupe_key, eventless[1].dedupe_key);
        assert_ne!(eventless[1].dedupe_key, eventless[2].dedupe_key);
        assert_eq!(counts(eventless[2]), (60, 20, 40, 0, 10));
    }

    #[test]
    fn only_updates_jsonl_is_read_and_turns_without_usage_are_ignored() {
        let p = parsed();
        assert!(p.events.iter().all(|e| e.model != "not-a-log"));
        assert!(find(&p, "event:evt-cancelled:grok-default").is_empty());
    }

    #[test]
    fn malformed_lines_and_undated_turns_are_skipped_and_counted() {
        assert_eq!(parsed().skipped, 2);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_use_grok_home_or_the_default_home() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.grok/sessions")]);
        assert_eq!(roots(&Env::fake("/h", &[("GROK_HOME", " /g ")])), vec![PathBuf::from("/g/sessions")]);
        assert_eq!(roots(&Env::fake("/h", &[("GROK_HOME", "  ")])), vec![PathBuf::from("/h/.grok/sessions")]);
    }
}
