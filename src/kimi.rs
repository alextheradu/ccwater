//! Kimi CLI and Kimi Code: `<data dir>/sessions/**/wire.jsonl`.
//! Legacy `StatusUpdate.token_usage` rows and turn-scoped `usage.record` rows.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "kimi";

const DEFAULT_MODEL: &str = "kimi-for-coding";

/// The `sessions` directories. KIMI_DATA_DIR (comma-separated) replaces both defaults.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let data_dirs = env.list("KIMI_DATA_DIR").unwrap_or_else(|| env.home_dirs(&[".kimi", ".kimi-code"]));
    data_dirs.iter().map(|dir| dir.join("sessions")).collect()
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    // Kimi can report one request twice, once without its output. The shared dedupe keeps the
    // first copy; this one must keep the copy with the most output, so it is resolved here.
    let mut kept: HashMap<Key, usize> = HashMap::new();
    for root in roots {
        // Legacy rows do not name their model: it is the one configured for the data directory.
        // shortcut: the data directory is taken to be the parent of `sessions`; ccusage walks up
        // from each wire file, which only differs for five-deep paths without an `agents` level.
        // Upgrade if such a layout turns up.
        let config = root.parent().and_then(|dir| std::fs::read_to_string(dir.join("config.json")).ok());
        let config: Value = config.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        let configured = text(&config, "model").unwrap_or(DEFAULT_MODEL);
        for path in common::files(std::slice::from_ref(root), |p| is_wire_file(root, p)) {
            let session = session_id(&path);
            let (events, skipped) = (&mut parsed.events, &mut parsed.skipped);
            let torn = common::read_lines(&path, |line| {
                if line.trim().is_empty() {
                    return;
                }
                let row = serde_json::from_str::<Value>(line).map_err(drop).and_then(|v| row(&v, configured));
                let (event, message, remainder) = match row {
                    Ok(Some(row)) => row,
                    Ok(None) => return,
                    Err(()) => {
                        *skipped += 1;
                        return;
                    }
                };
                // A copy that lost its output still reports it inside `total`, so the remainder
                // stands in for the output when matching it to the complete copy.
                let output = if event.output == 0 { (remainder, 0) } else { (event.output, remainder) };
                let tokens = [event.input, output.0, event.cache_write, event.cache_read, output.1];
                let key = (session.clone(), message, event.timestamp.timestamp_millis(), event.model.clone(), tokens);
                match kept.get(&key).and_then(|&at| events.get_mut(at)) {
                    Some(earlier) if event.output > earlier.output => *earlier = event,
                    Some(_) => {}
                    None => {
                        kept.insert(key, events.len());
                        events.push(event);
                    }
                }
            });
            parsed.skipped += torn;
        }
    }
    parsed
}

/// Session, message id, timestamp in ms, model, then input, output, cache write, cache read, remainder.
type Key = (String, Option<String>, i64, String, [u64; 5]);

/// `sessions/<group>/<session>/wire.jsonl` (Kimi CLI) or, one `agents/<agent>` level deeper,
/// `sessions/<workspace>/<session>/agents/<agent>/wire.jsonl` (Kimi Code).
fn is_wire_file(sessions: &Path, path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "wire.jsonl")
        && path.strip_prefix(sessions).is_ok_and(|rel| matches!(rel.components().count(), 3 | 5))
}

fn session_id(wire: &Path) -> String {
    let dir = wire.parent();
    let agents = dir.and_then(Path::parent).filter(|d| d.file_name().is_some_and(|name| name == "agents"));
    let session = agents.and_then(Path::parent).or(dir).and_then(Path::file_name);
    session.map_or_else(|| "unknown".into(), |name| name.to_string_lossy().into_owned())
}

/// Trimmed string field, None when missing, not a string or blank.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// One usage row as (event, message id, tokens that only appear in the reported total).
/// Ok(None) = not a usage row, Err = a usage row we cannot use.
fn row(v: &Value, configured: &str) -> Result<Option<(UsageEvent, Option<String>, u64)>, ()> {
    let counters = |usage: &Value, keys: [&str; 4]| -> Result<[u64; 4], ()> {
        let n = keys.map(|key| usage[key].as_u64().unwrap_or(0));
        n.iter().try_fold(0u64, |sum, &x| sum.checked_add(x)).map(|_| n).ok_or(())
    };
    let (n, total, timestamp, model, message) = match text(v, "type") {
        Some("usage.record") => {
            // Kimi Code also writes cumulative `usageScope: session` records next to the turns.
            let usage = &v["usage"];
            if v["usageScope"].as_str() != Some("turn") || !usage.is_object() {
                return Ok(None);
            }
            let n = counters(usage, ["inputOther", "output", "inputCacheRead", "inputCacheCreation"])?;
            let model = text(v, "model").unwrap_or(DEFAULT_MODEL);
            let model = model.strip_prefix("kimi-code/").unwrap_or(model);
            (n, 0, v["time"].as_i64().and_then(common::from_ms), model, None)
        }
        Some("metadata") => return Ok(None),
        _ => {
            let payload = &v["message"]["payload"];
            let usage = &payload["token_usage"];
            if v["message"]["type"].as_str() != Some("StatusUpdate") || !usage.is_object() {
                return Ok(None);
            }
            let n = counters(usage, ["input_other", "output", "input_cache_read", "input_cache_creation"])?;
            let seconds = v["timestamp"].as_f64().filter(|s| s.is_finite());
            let timestamp = seconds.and_then(|s| common::from_ms((s * 1000.0) as i64));
            (n, usage["total"].as_u64().unwrap_or(0), timestamp, configured, text(payload, "message_id"))
        }
    };
    let [input, output, cache_read, cache_write] = n;
    let remainder = total.saturating_sub(n.iter().sum());
    if n == [0; 4] && remainder == 0 {
        return Ok(None);
    }
    let event = UsageEvent {
        input, // input_other is already the uncached part
        output,
        cache_read,
        cache_write,
        ..UsageEvent::new(PROVIDER, model, timestamp.ok_or(())?)
    };
    Ok(Some((event, message.map(String::from), remainder)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture;

    fn parsed() -> Parsed {
        parse(&[fixture("kimi/data/sessions"), fixture("kimi/bare/sessions")])
    }

    fn counts(p: &Parsed, model: &str) -> Vec<(u64, u64, u64, u64)> {
        let of_model = p.events.iter().filter(|e| e.model == model);
        of_model.map(|e| (e.input, e.output, e.cache_read, e.cache_write)).collect()
    }

    #[test]
    fn legacy_status_updates_take_the_model_from_config_and_keep_disjoint_counters() {
        let p = parsed();
        let e = p.events.iter().find(|e| e.cache_read == 10).unwrap();
        assert_eq!((e.provider, e.model.as_str(), e.reasoning), ("kimi", "kimi-k2", 0));
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write), (100, 50, 10, 20));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-02-13T11:50:27.123+00:00");
    }

    #[test]
    fn duplicate_reports_keep_the_copy_with_the_most_output_in_either_order() {
        // dup-a logs the partial copy first, dup-b logs it last
        assert_eq!(counts(&parsed(), "kimi-k2"), vec![(100, 50, 10, 20), (100, 50, 0, 0), (200, 60, 0, 0)]);
    }

    #[test]
    fn only_turn_scoped_usage_records_count_and_the_model_prefix_is_stripped() {
        let p = parsed();
        // the cumulative `usageScope: session` copy of the same numbers is not a second event
        assert_eq!(counts(&p, "kimi-k2.6"), vec![(200, 20, 2000, 30)]);
        let e = p.events.iter().find(|e| e.model == "kimi-k2.6").unwrap();
        assert_eq!(e.timestamp.to_rfc3339(), "2026-11-17T10:00:00+00:00");
    }

    #[test]
    fn records_without_a_model_and_roots_without_a_config_use_the_default_model() {
        assert_eq!(counts(&parsed(), "kimi-for-coding"), vec![(5, 6, 0, 0), (7, 3, 0, 0)]);
    }

    #[test]
    fn only_wire_files_at_session_or_agent_depth_are_read() {
        let p = parsed();
        assert!(p.events.iter().all(|e| e.input != 999_999));
        assert_eq!(p.events.len(), 6);
    }

    #[test]
    fn malformed_undated_and_overflowing_rows_are_skipped_and_counted() {
        // `{broken`, one undated row per format, and a u64 overflow
        assert_eq!(parsed().skipped, 4);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_cover_both_default_homes_and_the_env_list_replaces_them() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.kimi/sessions"), PathBuf::from("/h/.kimi-code/sessions")]);
        assert_eq!(
            roots(&Env::fake("/h", &[("KIMI_DATA_DIR", "/a, /b")])),
            vec![PathBuf::from("/a/sessions"), PathBuf::from("/b/sessions")]
        );
    }
}
