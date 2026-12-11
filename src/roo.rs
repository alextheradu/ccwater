//! Roo Code (VS Code extension `rooveterinaryinc.roo-cline`, a Cline fork):
//! `globalStorage/.../tasks/<id>/ui_messages.json`. Usage is the JSON in `text` of completed
//! `say: api_req_started` messages: `tokensIn`, `tokensOut`, `cacheReads`, `cacheWrites`.
//! Unlike Cline, no per-request model is logged: each request takes the last `<model>` tag of
//! the environment details in `api_conversation_history.json` user messages before it.
//! `history_item.json` names the task's workspace. Format read from Roo Code's source
//! (`src/core/task/Task.ts`, `src/shared/cost.ts`); ccusage has no Roo adapter.

use crate::cline;
use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "roo-code";

/// ROO_CODE_DATA_DIR (comma-separated) replaces the extension's storage in every editor.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    match env.list("ROO_CODE_DATA_DIR").filter(|dirs| !dirs.is_empty()) {
        Some(dirs) => dirs,
        None => cline::extension_storage(env, "rooveterinaryinc.roo-cline"),
    }
}

/// Roo Code 3.30 (PR #8954, merged 2025-10-31) made `tokensIn` include cache reads and writes
/// for Anthropic-protocol providers too; before it, theirs was the uncached count.
// shortcut: decided by request date, not Roo version (not logged); someone who updated Roo late
// has a few weeks of Anthropic requests with their cache subtracted twice (input floors at 0).
const TOTAL_INPUT_SINCE_MS: i64 = 1_761_955_200_000; // 2025-11-01T00:00:00Z

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let tasks: Vec<PathBuf> = roots.iter().map(|root| root.join("tasks")).collect();
    for path in common::files(&tasks, |p| p.file_name().is_some_and(|n| n == "ui_messages.json")) {
        let dir = path.parent().unwrap_or(Path::new(""));
        match read_json(&path) {
            Ok(Some(messages)) => parse_task(&messages, &models(dir), &workspace(dir), &mut parsed),
            Ok(None) => {}
            Err(()) => parsed.skipped += 1,
        }
    }
    parsed
}

fn parse_task(messages: &Value, models: &[(i64, String)], project: &Option<String>, parsed: &mut Parsed) {
    for message in messages.as_array().into_iter().flatten() {
        let is = |key: &str, want: &str| message.get(key).and_then(Value::as_str) == Some(want);
        if !is("type", "say") || !is("say", "api_req_started") || message.get("partial").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let info = message.get("text").and_then(Value::as_str).and_then(|t| serde_json::from_str::<Value>(t).ok());
        let Some(info) = info else { continue };
        let count = |key: &str| info.get(key).and_then(Value::as_u64);
        // The placeholder written before the response arrives has no token counts yet.
        let (Some(tokens_in), Some(output)) = (count("tokensIn"), count("tokensOut")) else { continue };
        let (cache_read, cache_write) = (count("cacheReads").unwrap_or(0), count("cacheWrites").unwrap_or(0));
        if tokens_in + output + cache_read + cache_write == 0 {
            continue;
        }
        let Some((ms, timestamp)) = message.get("ts").and_then(Value::as_i64).and_then(|ms| Some((ms, common::from_ms(ms)?))) else {
            parsed.skipped += 1;
            continue;
        };
        let anthropic = info.get("apiProtocol").and_then(Value::as_str) == Some("anthropic");
        let uncached = match info.get("apiProtocol") {
            // Before apiProtocol was logged, Roo logged tokensIn the way Cline does: uncached.
            None => tokens_in,
            Some(_) if anthropic && ms < TOTAL_INPUT_SINCE_MS => tokens_in,
            Some(_) => tokens_in.saturating_sub(cache_read + cache_write),
        };
        parsed.events.push(UsageEvent {
            input: uncached,
            output,
            cache_read,
            cache_write,
            project: project.clone(),
            ..UsageEvent::new(PROVIDER, model_at(models, ms), timestamp)
        });
    }
}

/// The model in force at `ms`: the last one named at or before it, else the first one named,
/// else "unknown".
fn model_at(models: &[(i64, String)], ms: i64) -> &str {
    models.iter().rev().find(|(at, _)| *at <= ms).or(models.first()).map_or("unknown", |(_, m)| m)
}

/// `<model>` tags in the environment details of user messages, with their message's time.
fn models(task: &Path) -> Vec<(i64, String)> {
    let Ok(Some(history)) = read_json(&task.join("api_conversation_history.json")) else { return Vec::new() };
    let mut found = Vec::new();
    for message in history.as_array().into_iter().flatten() {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(ts) = message.get("ts").and_then(Value::as_i64) else { continue };
        let content = message.get("content");
        let texts = content.and_then(Value::as_str).into_iter().chain(
            content.and_then(Value::as_array).into_iter().flatten().filter_map(|block| block.get("text")?.as_str()),
        );
        if let Some(model) = texts.filter_map(model_tag).next_back() {
            found.push((ts, model.to_string()));
        }
    }
    found.sort_by_key(|(ts, _)| *ts);
    found
}

fn model_tag(text: &str) -> Option<&str> {
    let start = text.rfind("<model>")? + "<model>".len();
    let len = text[start..].find("</model>")?;
    Some(text[start..start + len].trim()).filter(|m| !m.is_empty())
}

fn workspace(task: &Path) -> Option<String> {
    let item = read_json(&task.join("history_item.json")).ok()??;
    item.get("workspace")?.as_str().map(str::trim).filter(|w| !w.is_empty()).map(str::to_string)
}

/// Ok(None) = missing or empty file, Err = unreadable or not JSON.
fn read_json(path: &Path) -> Result<Option<Value>, ()> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes).map(Some).map_err(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture;

    fn parsed() -> Parsed {
        parse(&[fixture("roo/root")])
    }

    fn rows(p: &Parsed) -> Vec<(String, u64, u64, u64, u64, Option<String>)> {
        let mut events: Vec<_> = p.events.iter().collect();
        events.sort_by_key(|e| e.timestamp);
        events.iter().map(|e| (e.model.clone(), e.input, e.output, e.cache_read, e.cache_write, e.project.clone())).collect()
    }

    #[test]
    fn input_is_uncached_by_protocol_and_date_and_model_comes_from_the_environment_details() {
        let row = |m: &str, i, o, r, w, p: Option<&str>| (m.to_string(), i, o, r, w, p.map(str::to_string));
        assert_eq!(
            rows(&parsed()),
            [
                // before Roo 3.30 (Nov 2025) Anthropic-protocol tokensIn was already uncached
                row("unknown", 7, 3, 5000, 10, None),
                // since then tokensIn includes both caches, for either protocol
                row("claude-sonnet-4-5", 100, 50, 1000, 200, Some("/work/roo")),
                row("gpt-5", 200, 20, 300, 0, Some("/work/roo")),
            ]
        );
        assert!(parsed().events.iter().all(|e| e.provider == "roo-code" && !e.local));
    }

    #[test]
    fn partial_and_placeholder_requests_are_ignored_and_undated_usage_and_broken_files_are_counted() {
        assert_eq!(parsed().skipped, 2);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_are_the_extension_storage_unless_the_env_overrides_them() {
        let got = roots(&Env::fake("/h", &[]));
        assert!(got.contains(&PathBuf::from("/h/Library/Application Support/Code/User/globalStorage/rooveterinaryinc.roo-cline")));
        assert_eq!(roots(&Env::fake("/h", &[("ROO_CODE_DATA_DIR", "/a")])), [PathBuf::from("/a")]);
    }
}
