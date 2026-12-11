//! fx (Vercel Labs): `<FX_HOME or ~/.fx>/sessions/v2/<id>/log.jsonl`.
//!
//! One JSON object per line, `{"v":1,"seq","ts","kind",...,"crc"}`. Every model call a turn makes
//! (retries, failed attempts and compactions included) is saved as
//! `kind == "item"`, `type == "model_call"`, with `data`: `at_ms`, `provider`, `model`,
//! `served_model` (set when a custom connection answered with another model), `generation_id`,
//! `input_tokens` (cache reads and writes INCLUDED), `output_tokens` (reasoning included). Both
//! counts are null on a failed call. A fork copies its parent's turns, items included, so copies
//! share a dedupe key. `set usage` lines hold session totals and are not read.
//! Source: github.com/vercel-labs/fx `src/core/shared/types.zig` (`ModelCallRecord`),
//! `tests/tla/session_manager/system-design.md` (line format).

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "fx";

// shortcut: v1 sessions (`sessions/<id>/events.jsonl`) are not read: they keep only running
// session totals with no per-call model, and fx converts them to v2 when they are opened.
// Upgrade if v1-only sessions turn out to matter.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let home = env.var("FX_HOME").map(PathBuf::from).into_iter().collect::<Vec<_>>();
    let homes = if home.is_empty() { env.home_dirs(&[".fx"]) } else { home };
    homes.into_iter().map(|h| h.join("sessions/v2")).collect()
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for root in roots {
        for path in common::files(std::slice::from_ref(root), |p| is_session_log(root, p)) {
            let (events, skipped) = (&mut parsed.events, &mut parsed.skipped);
            parsed.skipped += common::read_lines(&path, |line| {
                if line.trim().is_empty() {
                    return;
                }
                match serde_json::from_str::<Value>(line).map_err(drop).and_then(|v| event(&v)) {
                    Ok(Some(event)) => events.push(event),
                    Ok(None) => {}
                    Err(()) => *skipped += 1,
                }
            });
        }
    }
    parsed
}

/// `<root>/<id>/log.jsonl`; `.tmp` and `.trash` hold staged or deleted sessions.
fn is_session_log(root: &Path, path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "log.jsonl")
        && path.strip_prefix(root).is_ok_and(|rel| {
            rel.components().count() == 2
                && !rel.components().next().is_some_and(|c| c.as_os_str().to_string_lossy().starts_with('.'))
        })
}

/// Ok(None) = not a model call, or one that reported no tokens.
fn event(line: &Value) -> Result<Option<UsageEvent>, ()> {
    if line["kind"] != "item" || line["type"] != "model_call" {
        return Ok(None);
    }
    let data = &line["data"];
    let count = |key: &str| data[key].as_u64().unwrap_or(0);
    let (all_input, output) = (count("input_tokens"), count("output_tokens"));
    if all_input == 0 && output == 0 {
        return Ok(None);
    }
    let text = |key: &str| data[key].as_str().map(str::trim).filter(|t| !t.is_empty());
    let model = text("served_model").or(text("model")).ok_or(())?;
    let provider = text("provider").ok_or(())?;
    let at_ms = data["at_ms"].as_i64().ok_or(())?;
    let key = text("generation_id").map_or_else(|| format!("{provider}:{model}:{at_ms}:{all_input}:{output}"), String::from);
    Ok(Some(UsageEvent {
        // shortcut: fx saves input with its cache reads and writes folded in and drops the split,
        // so all of it counts as uncached input (an overestimate of energy); upgrade if fx starts
        // saving `cache_read_tokens` on the record.
        input: all_input,
        output,
        local: common::is_local_provider(provider),
        dedupe_key: Some(key),
        ..UsageEvent::new(PROVIDER, model, common::from_ms(at_ms).ok_or(())?)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture;
    use crate::usage::dedupe;

    #[test]
    fn roots_follow_fx_home() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.fx/sessions/v2")]);
        assert_eq!(roots(&Env::fake("/h", &[("FX_HOME", "~/other")])), vec![PathBuf::from("/h/other/sessions/v2")]);
    }

    #[test]
    fn model_calls_are_read_and_fork_copies_share_a_key() {
        let p = parse(&[fixture("fx/sessions/v2")]);
        // bad `at_ms` + torn final line; v1, index.jsonl and .tmp are not read
        assert_eq!(p.skipped, 2);
        assert_eq!(p.events.len(), 5);
        let events = dedupe(p.events);
        assert_eq!(events.len(), 3);
        let opus = events.iter().find(|e| e.model == "anthropic/claude-opus-4.8").unwrap();
        assert_eq!((opus.input, opus.output, opus.cache_read, opus.local), (1240, 56, 0, false));
        assert_eq!(opus.timestamp.timestamp_millis(), 1796900003140);
        assert_eq!(opus.dedupe_key.as_deref(), Some("gen_A"));
        // served_model names the model that answered
        assert!(events.iter().any(|e| e.model == "qwen3-coder" && e.input == 300));
        assert!(events.iter().find(|e| e.model == "qwen2.5:7b").unwrap().local);
    }
}
