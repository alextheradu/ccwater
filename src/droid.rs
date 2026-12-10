//! Factory Droid: `<sessions dir>/**/*.settings.json`. Each file is a snapshot of one session's
//! cumulative token counters, so a session is one event.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const PROVIDER: &str = "droid";

const SETTINGS_SUFFIX: &str = ".settings.json";

/// Session directories. DROID_SESSIONS_DIR (comma-separated) overrides the default.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let configured = env.list("DROID_SESSIONS_DIR").filter(|dirs| !dirs.is_empty());
    configured.unwrap_or_else(|| env.home_dirs(&[".factory/sessions"]))
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let is_settings = |p: &Path| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(SETTINGS_SUFFIX));
    for path in common::files(roots, is_settings) {
        match parse_settings(&path) {
            Ok(Some(event)) => parsed.events.push(event),
            Ok(None) => {}
            Err(()) => parsed.skipped += 1,
        }
    }
    // A session can be stored twice (an archived copy, say). The counters are cumulative, so
    // only the latest snapshot counts; on a tie, the later path. The shared dedupe keeps the
    // first event per key, hence latest first.
    parsed.events.sort_by_key(|e| e.timestamp);
    parsed.events.reverse();
    let mut seen = HashSet::new();
    parsed.events.retain(|e| seen.insert(e.dedupe_key.clone()));
    parsed
}

/// Ok(None) = no usage in this file, Err = broken file, overflowing counters or no timestamp.
fn parse_settings(path: &Path) -> Result<Option<UsageEvent>, ()> {
    let Some(settings) = read_json(path)? else { return Ok(None) };
    let Some(usage) = settings.get("tokenUsage").filter(|u| u.is_object()) else { return Ok(None) };
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let (input, output, thinking) = (count("inputTokens"), count("outputTokens"), count("thinkingTokens"));
    let (cache_write, cache_read) = (count("cacheCreationTokens"), count("cacheReadTokens"));
    let known = [output, thinking, cache_write, cache_read].iter().try_fold(input, |sum, n| sum.checked_add(*n)).ok_or(())?;
    let total = count("totalTokens");
    if known == 0 && total == 0 {
        return Ok(None);
    }

    let session = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(SETTINGS_SUFFIX)).unwrap_or("unknown");
    let logged = settings.get("model").and_then(Value::as_str).filter(|m| !m.trim().is_empty());
    let model = logged.map(model_name).or_else(|| sidecar_model(path, session).as_deref().map(model_name));
    let model = model.filter(|m| !m.is_empty()).unwrap_or_else(|| default_model(text(&settings, "providerLock")).to_string());
    let locked_at = text(&settings, "providerLockTimestamp").and_then(|t| DateTime::parse_from_rfc3339(t).ok());
    let timestamp = locked_at.map(|t| t.to_utc()).or_else(|| modified(path)).ok_or(())?;

    Ok(Some(UsageEvent {
        // Tokens of the reported total that no counter explains have no known kind.
        // shortcut: they are counted as input (ccusage keeps them in a separate total-only
        // bucket), revisit if UsageEvent gets a counter for unclassified tokens.
        input: input + total.saturating_sub(known),
        // Droid logs thinking beside output, not inside it.
        output: output + thinking,
        cache_read,
        cache_write,
        reasoning: thinking,
        dedupe_key: Some(session.to_string()),
        ..UsageEvent::new(PROVIDER, model, timestamp)
    }))
}

/// Ok(None) = empty file (created, not written yet), Err = unreadable or not JSON.
fn read_json(path: &Path) -> Result<Option<Value>, ()> {
    let bytes = std::fs::read(path).map_err(drop)?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes).map(Some).map_err(drop)
}

fn text<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn modified(path: &Path) -> Option<DateTime<Utc>> {
    let since_epoch = std::fs::metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    common::from_ms(i64::try_from(since_epoch.as_millis()).ok()?)
}

/// The display form ccusage reports: `custom:Claude-Opus-4.5-[Anthropic]-0` -> `claude-opus-4-5-0`.
fn model_name(logged: &str) -> String {
    let mut depth = 0_u32;
    let mut bare = String::new();
    for ch in logged.strip_prefix("custom:").unwrap_or(logged).chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => bare.push(ch.to_ascii_lowercase()),
            _ => {}
        }
    }
    let parts: Vec<&str> = bare.split(|c: char| c == '.' || c == '-' || c.is_whitespace()).filter(|p| !p.is_empty()).collect();
    parts.join("-")
}

/// Settings written before the model was recorded: the transcript beside them names it in a
/// "Model: ..." line near the top.
fn sidecar_model(settings: &Path, session: &str) -> Option<String> {
    let mut model = None;
    let mut index = 0_usize;
    let failed = common::read_lines(&settings.with_file_name(format!("{session}.jsonl")), |line| {
        if index < 500 && model.is_none() {
            let name = line.split_once("Model:").and_then(|(_, tail)| tail.split(['"', '\\', '[']).next());
            model = name.map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
        }
        index += 1;
    });
    model.filter(|_| failed == 0)
}

fn default_model(provider_lock: Option<&str>) -> &'static str {
    match provider_lock.unwrap_or_default().to_ascii_lowercase().replace('-', "_").as_str() {
        "claude" | "anthropic" => "claude-unknown",
        "openai" => "gpt-unknown",
        "google" | "google_ai" | "gemini" | "vertex" | "vertex_ai" | "vertexai" | "google_vertex" | "google_vertex_ai" => "gemini-unknown",
        "xai" | "x_ai" | "grok" => "grok-unknown",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};

    fn parsed() -> Parsed {
        parse(&[fixture("droid/sessions")])
    }

    fn by_model<'a>(p: &'a Parsed, model: &str) -> &'a UsageEvent {
        let found: Vec<_> = p.events.iter().filter(|e| e.model == model).collect();
        assert_eq!(found.len(), 1, "{model}");
        found[0]
    }

    #[test]
    fn maps_the_session_counters_and_folds_thinking_into_output() {
        let p = parsed();
        let e = by_model(&p, "claude-sonnet-4-5-0");
        assert_eq!(e.provider, "droid");
        assert_eq!(e.timestamp.to_rfc3339(), "2026-05-01T01:02:03+00:00");
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write, e.reasoning), (100, 55, 10, 20, 5));
    }

    #[test]
    fn model_falls_back_to_the_sidecar_transcript_then_to_the_provider_lock() {
        let p = parsed();
        let e = by_model(&p, "claude-opus-4-5-thinking");
        assert_eq!((e.input, e.output), (10, 20));
        // total-only counters have no known kind: counted as input
        let e = by_model(&p, "gpt-unknown");
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write), (456, 0, 0, 0));
    }

    #[test]
    fn the_latest_snapshot_wins_for_a_session_stored_twice() {
        let p = parsed();
        let e = by_model(&p, "gpt-5");
        assert_eq!((e.input, e.output), (100, 200));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-05-02T01:02:03+00:00");
    }

    #[test]
    fn counts_broken_and_overflowing_files_but_not_empty_or_usage_free_ones() {
        let p = parsed();
        assert_eq!((p.events.len(), p.skipped), (4, 2));
    }

    #[test]
    fn timestamp_falls_back_to_the_file_modification_time() {
        let dir = scratch("droid-mtime");
        let path = dir.join("s.settings.json");
        std::fs::write(&path, r#"{"model":"gpt-5","providerLockTimestamp":"soon","tokenUsage":{"inputTokens":1}}"#).unwrap();
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_767_312_000);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        let p = parse(&[dir]);
        assert_eq!(p.skipped, 0);
        assert_eq!(p.events[0].timestamp.to_rfc3339(), "2026-01-02T00:00:00+00:00");
    }

    #[test]
    fn normalizes_model_names_like_ccusage() {
        assert_eq!(model_name("custom:Claude-Opus-4.5-Thinking-[Anthropic]-0"), "claude-opus-4-5-thinking-0");
        assert_eq!(model_name("Claude-Sonnet-4-[Anthropic]"), "claude-sonnet-4");
        assert_eq!(model_name("gemini-2.5-pro"), "gemini-2-5-pro");
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_default_to_factory_sessions_and_env_overrides() {
        assert_eq!(roots(&Env::fake("/h", &[])), [PathBuf::from("/h/.factory/sessions")]);
        assert_eq!(roots(&Env::fake("/h", &[("DROID_SESSIONS_DIR", "/a,/b")])), [PathBuf::from("/a"), PathBuf::from("/b")]);
    }
}
