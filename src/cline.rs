//! Cline: extension tasks (`ui_messages.json`) and CLI session transcripts (`*.messages.json`).
//! Only completed, fully attributed requests count; the rules follow ccusage's Cline README.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "cline";

const EXTENSION: &str = "saoudrizwan.claude-dev";
const EDITORS: [&str; 5] = ["Code", "Code - Insiders", "Cursor", "Windsurf", "VSCodium"];

/// Data roots: `~/.cline` plus the extension's storage for every editor. CLINE_DATA_DIR
/// (comma-separated) replaces the whole list.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    if let Some(dirs) = env.list("CLINE_DATA_DIR").filter(|dirs| !dirs.is_empty()) {
        return dirs;
    }
    let mut roots = env.home_dirs(&[".cline"]);
    roots.extend(extension_storage(env, EXTENSION));
    roots
}

/// A VS Code extension's `globalStorage` directory for every VS Code-family editor, in the
/// macOS, Linux and Windows locations whatever the platform (missing ones are skipped when
/// parsing).
pub fn extension_storage(env: &Env, extension: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let storage = |base: &Path, editor: &str| base.join(editor).join("User/globalStorage").join(extension);
    if let Some(home) = &env.home {
        let mac = home.join("Library/Application Support");
        let linux = env.var("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
        roots.extend(EDITORS.iter().flat_map(|editor| [storage(&mac, editor), storage(&linux, editor)]));
    }
    let profile = env.var("USERPROFILE").map(PathBuf::from).or_else(|| env.home.clone());
    let windows = env.var("APPDATA").map(PathBuf::from).or_else(|| profile.map(|p| p.join("AppData/Roaming")));
    if let Some(windows) = windows {
        roots.extend(EDITORS.iter().map(|editor| storage(&windows, editor)));
    }
    roots
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let mut seen = HashSet::new();
    for root in roots {
        let dirs = ["tasks", "data/tasks", "data/sessions", "sessions"].map(|dir| root.join(dir));
        for path in common::files(&dirs, |_| true) {
            let Some(layout) = layout(root, &path) else { continue };
            // Roots can overlap (`~/.cline` and `~/.cline/data`): read each file once.
            if !seen.insert(path.canonicalize().unwrap_or_else(|_| path.clone())) {
                continue;
            }
            match (read_json(&path), layout) {
                (Ok(Some(doc)), Layout::Task) => parse_task(&doc, &mut parsed),
                (Ok(Some(doc)), Layout::Transcript) => parse_transcript(&doc, &mut parsed),
                (Ok(None), _) => {}
                (Err(()), _) => parsed.skipped += 1,
            }
        }
    }
    parsed
}

enum Layout {
    /// `ui_messages.json` of an extension task or of a legacy CLI task (same format).
    Task,
    /// `<session>.messages.json` of a CLI session.
    Transcript,
}

fn layout(root: &Path, path: &Path) -> Option<Layout> {
    let parts: Vec<&str> = path.strip_prefix(root).ok()?.iter().filter_map(|part| part.to_str()).collect();
    match parts.as_slice() {
        ["tasks", _, "ui_messages.json"] | ["data", "tasks", _, "ui_messages.json"] => Some(Layout::Task),
        ["data", "sessions", id, file] | ["sessions", id, file] if *file == format!("{id}.messages.json") => Some(Layout::Transcript),
        _ => None,
    }
}

/// Ok(None) = empty file (created, not written yet), Err = unreadable or not JSON.
fn read_json(path: &Path) -> Result<Option<Value>, ()> {
    let bytes = std::fs::read(path).map_err(drop)?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes).map(Some).map_err(drop)
}

/// Usage is the JSON string in `text` of completed `say: api_req_started` events. The
/// `deleted_api_reqs` and `subagent_usage` events are aggregates of those and are not read.
fn parse_task(doc: &Value, parsed: &mut Parsed) {
    for message in doc.as_array().into_iter().flatten() {
        if text(message, "type") != Some("say") || text(message, "say") != Some("api_req_started") {
            continue;
        }
        if message.get("partial").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let payload = message.get("text").and_then(Value::as_str).and_then(|t| serde_json::from_str::<Value>(t).ok());
        let Some(counts) = payload.as_ref().and_then(|p| counters(p, ["tokensIn", "tokensOut", "cacheReads", "cacheWrites"])) else {
            continue;
        };
        let Some((model, local)) = model_info(message.get("modelInfo"), "modelId", "providerId") else { continue };
        // `tokensIn` already excludes both cache counters.
        record(parsed, model, local, millis(message.get("ts")), counts);
    }
}

fn parse_transcript(doc: &Value, parsed: &mut Parsed) {
    for message in doc.get("messages").and_then(Value::as_array).into_iter().flatten() {
        if text(message, "role") != Some("assistant") {
            continue;
        }
        let metrics = message.get("metrics").unwrap_or(&Value::Null);
        let Some([inclusive, output, cache_read, cache_write]) =
            counters(metrics, ["inputTokens", "outputTokens", "cacheReadTokens", "cacheWriteTokens"])
        else {
            continue;
        };
        // The CLI's `inputTokens` includes cache reads and writes. Counters that do not add up
        // are dropped, not clamped.
        let Some(input) = cache_read.checked_add(cache_write).and_then(|cached| inclusive.checked_sub(cached)) else {
            continue;
        };
        let Some((model, local)) = model_info(message.get("modelInfo"), "id", "provider") else { continue };
        // An invalid `ts` is not replaced by `timestamp`.
        let timestamp = match message.get("ts") {
            Some(ts) => millis(Some(ts)),
            None => text(message, "timestamp").and_then(strict_rfc3339),
        };
        record(parsed, model, local, timestamp, [input, output, cache_read, cache_write]);
    }
}

/// `[input, output, cache_read, cache_write]`: all four must be present as unsigned integers.
fn counters(from: &Value, keys: [&str; 4]) -> Option<[u64; 4]> {
    let int = |key: &str| from.get(key).and_then(Value::as_u64);
    let [input, output, cache_read, cache_write] = keys;
    Some([int(input)?, int(output)?, int(cache_read)?, int(cache_write)?])
}

/// The model id and whether its provider is a local one. None when the id is missing, blank
/// or "unknown": such requests are not attributable.
fn model_info<'a>(info: Option<&'a Value>, id_key: &str, provider_key: &str) -> Option<(&'a str, bool)> {
    let model = text(info?, id_key).filter(|id| !id.eq_ignore_ascii_case("unknown"))?;
    let local = text(info?, provider_key).is_some_and(common::is_local_provider);
    Some((model, local))
}

/// All-zero or overflowing usage is not a record. Usage that is otherwise eligible but has no
/// valid timestamp is counted as skipped.
fn record(parsed: &mut Parsed, model: &str, local: bool, timestamp: Option<DateTime<Utc>>, counts: [u64; 4]) {
    let [input, output, cache_read, cache_write] = counts;
    let total = [output, cache_read, cache_write].iter().try_fold(input, |sum, n| sum.checked_add(*n));
    if matches!(total, None | Some(0)) {
        return;
    }
    match timestamp {
        Some(timestamp) => {
            parsed.events.push(UsageEvent { input, output, cache_read, cache_write, local, ..UsageEvent::new(PROVIDER, model, timestamp) })
        }
        None => parsed.skipped += 1,
    }
}

fn text<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Integer milliseconds only: no strings, no fractions.
fn millis(value: Option<&Value>) -> Option<DateTime<Utc>> {
    common::from_ms(i64::try_from(value?.as_u64()?).ok()?)
}

/// Timezone-qualified RFC 3339 with whole seconds or exactly three fractional digits, nothing
/// looser.
fn strict_rfc3339(text: &str) -> Option<DateTime<Utc>> {
    let bytes = text.as_bytes();
    let zone = bytes.get(if bytes.get(19) == Some(&b'.') { 23 } else { 19 }..)?;
    let zoned = zone == b"Z" || (zone.len() == 6 && matches!(zone.first(), Some(b'+' | b'-')));
    if !zoned || bytes.get(10) != Some(&b'T') {
        return None;
    }
    DateTime::parse_from_rfc3339(text).ok().map(|t| t.to_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture;

    fn parsed() -> Parsed {
        parse(&[fixture("cline/root")])
    }

    fn rows(p: &Parsed, model: &str) -> Vec<(u64, u64, u64, u64, String)> {
        let mut found: Vec<_> = p.events.iter().filter(|e| e.model == model).collect();
        found.sort_by_key(|e| e.timestamp);
        found.iter().map(|e| (e.input, e.output, e.cache_read, e.cache_write, e.timestamp.to_rfc3339())).collect()
    }

    #[test]
    fn extension_tokens_in_is_already_uncached_and_cli_input_has_both_caches_subtracted() {
        let p = parsed();
        assert_eq!(
            rows(&p, "claude-sonnet-4-20250514"),
            [
                (100, 25, 10, 20, "2026-09-21T14:13:20+00:00".to_string()), // extension task
                (0, 30, 80, 30, "2026-10-31T23:00:01.250+00:00".to_string()), // CLI, RFC 3339 timestamp
                (65, 15, 25, 10, "2026-11-01T00:01:00+00:00".to_string()),  // CLI, millisecond ts
            ]
        );
        assert!(p.events.iter().all(|e| e.provider == "cline" && e.dedupe_key.is_none() && e.reasoning == 0));
    }

    #[test]
    fn reads_the_legacy_cli_task_layout_and_the_top_level_sessions_layout() {
        let p = parsed();
        assert_eq!(rows(&p, "vendor/legacy-model"), [(8, 4, 0, 0, "2026-11-01T00:03:00+00:00".to_string())]);
        assert_eq!(rows(&p, "llama3.3"), [(8, 2, 3, 4, "1970-01-01T00:00:00+00:00".to_string())]);
    }

    #[test]
    fn local_providers_are_flagged() {
        let p = parsed();
        let local: Vec<_> = p.events.iter().filter(|e| e.local).map(|e| e.model.as_str()).collect();
        assert_eq!(local.len(), 2);
        assert!(local.contains(&"qwen3-coder:30b") && local.contains(&"llama3.3"));
    }

    #[test]
    fn ineligible_records_are_ignored_and_only_untimed_usage_and_broken_files_are_counted() {
        let p = parsed();
        assert_eq!(p.events.len(), 6);
        // task-a: no ts, string ts, fractional ts; damaged file;
        // sess-a: no timestamp, invalid ts with a valid timestamp, six fractional digits, no timezone
        assert_eq!(p.skipped, 8);
    }

    #[test]
    fn a_file_reachable_through_two_roots_is_read_once() {
        let p = parse(&[fixture("cline/root"), fixture("cline/root/data")]);
        assert_eq!((p.events.len(), p.skipped), (6, 8));
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn default_roots_check_every_platform_location_for_every_editor() {
        let got = roots(&Env::fake("/h", &[]));
        let ext = "User/globalStorage/saoudrizwan.claude-dev";
        assert_eq!(got.len(), 16);
        assert_eq!(got[0], PathBuf::from("/h/.cline"));
        assert_eq!(got[1], PathBuf::from(format!("/h/Library/Application Support/Code/{ext}")));
        assert_eq!(got[2], PathBuf::from(format!("/h/.config/Code/{ext}")));
        assert_eq!(got[11], PathBuf::from(format!("/h/AppData/Roaming/Code/{ext}")));
        for editor in ["Code", "Code - Insiders", "Cursor", "Windsurf", "VSCodium"] {
            for base in ["/h/Library/Application Support", "/h/.config", "/h/AppData/Roaming"] {
                assert!(got.contains(&PathBuf::from(format!("{base}/{editor}/{ext}"))), "{base}/{editor}");
            }
        }
    }

    #[test]
    fn xdg_appdata_and_userprofile_move_the_editor_locations() {
        let ext = "User/globalStorage/saoudrizwan.claude-dev";
        let got = roots(&Env::fake("/h", &[("XDG_CONFIG_HOME", "/xdg"), ("APPDATA", "/appdata")]));
        assert!(got.contains(&PathBuf::from(format!("/xdg/Cursor/{ext}"))));
        assert!(got.contains(&PathBuf::from(format!("/appdata/Cursor/{ext}"))));
        assert!(!got.iter().any(|p| p.starts_with("/h/.config") || p.starts_with("/h/AppData")));
        let got = roots(&Env::fake("/h", &[("USERPROFILE", "/profile")]));
        assert!(got.contains(&PathBuf::from(format!("/profile/AppData/Roaming/Windsurf/{ext}"))));
    }

    #[test]
    fn data_dir_env_replaces_discovery() {
        assert_eq!(roots(&Env::fake("/h", &[("CLINE_DATA_DIR", "/a, /b")])), [PathBuf::from("/a"), PathBuf::from("/b")]);
    }
}
