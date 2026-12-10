//! Qwen Code (a Gemini CLI fork): `${QWEN_DATA_DIR:-~/.qwen}/projects/<project>/chats/*.jsonl`
//! and `chats/archive/*.jsonl`, lines with `type == "assistant"` and a `usageMetadata` block.
//! Accounting rules ported from ccusage's qwen adapter (MIT).

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "qwen";

/// The `projects` directories. QWEN_DATA_DIR (comma-separated) replaces `~/.qwen`.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    match env.list("QWEN_DATA_DIR") {
        Some(dirs) => dirs.iter().map(|d| d.join("projects")).collect(),
        None => env.home_dirs(&[".qwen/projects"]),
    }
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for root in roots {
        for path in common::files(std::slice::from_ref(root), |p| chat_project(root, p).is_some()) {
            // Records without a session id are named after project and file, which an archived
            // copy shares with the live file it was moved from.
            let project = chat_project(root, &path).unwrap_or_default();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown");
            let session = format!("{project}-{stem}");
            let (mut events, mut skipped) = (Vec::new(), 0);
            skipped += common::read_lines(&path, |line| match parse_line(line, &session) {
                Ok(event) => events.extend(event),
                Err(()) => skipped += 1,
            });
            parsed.events.extend(events);
            parsed.skipped += skipped;
        }
    }
    parsed
}

/// The project name when `path` is `<root>/<project>/chats/<file>.jsonl` or the same under the
/// flat `chats/archive/`, where Qwen Code moves finished sessions without rewriting them.
fn chat_project(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let parts: Vec<&str> = relative.iter().map(|part| part.to_str()).collect::<Option<_>>()?;
    match parts.as_slice() {
        [project, "chats", file] | [project, "chats", "archive", file] if file.ends_with(".jsonl") => Some(project.to_string()),
        _ => None,
    }
}

/// Ok(None) = not a usage record, Err = a usage record we cannot read or date.
fn parse_line(line: &str, fallback_session: &str) -> Result<Option<UsageEvent>, ()> {
    // Same cheap filter as ccusage: other lines are never decoded, so damage in them is not counted.
    if !line.contains("\"usageMetadata\"") {
        return Ok(None);
    }
    let record: Value = serde_json::from_str(line).map_err(drop)?;
    let name = |key: &str| record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if name("type") != Some("assistant") {
        return Ok(None);
    }
    let usage = match record.get("usageMetadata") {
        Some(Value::Object(usage)) => usage,
        None | Some(Value::Null) => return Ok(None),
        Some(_) => return Err(()),
    };
    let count = |key: &str| usage.get(key).and_then(Value::as_u64);
    let prompt = count("promptTokenCount");
    let total = count("totalTokenCount").unwrap_or(0);
    let thoughts = count("thoughtsTokenCount").unwrap_or(0);
    // A candidate count that is present but unreadable is zero, not absent.
    let candidates = usage.get("candidatesTokenCount").map(|v| v.as_u64().unwrap_or(0));

    // cachedContentTokenCount is part of promptTokenCount.
    let cache_read = count("cachedContentTokenCount").unwrap_or(0).min(prompt.unwrap_or(0));
    let input = prompt.unwrap_or(0) - cache_read;
    let room = total.saturating_sub(prompt.unwrap_or(0));
    let visible = match (candidates, prompt) {
        (Some(candidates), _) if room > 0 => candidates.min(room),
        (Some(candidates), _) => candidates,
        // Qwen Code's own ledger: total minus prompt is output, thinking included.
        (None, Some(_)) => room,
        (None, None) => 0,
    };
    // OpenAI-compatible providers put thoughts inside candidates, Gemini-style ones beside them.
    // What the total leaves over after prompt and candidates is the most that can be beside.
    let left_over = room.saturating_sub(visible);
    let thoughts_only = candidates.is_none() && total == 0;
    let separate_thoughts = if thoughts_only { thoughts } else { thoughts.min(left_over) };
    let output = visible.saturating_add(separate_thoughts);
    // Tokens only the total accounts for (left_over beyond the thoughts) are neither input nor
    // output; ccusage does not price them either.
    if input == 0 && output == 0 && cache_read == 0 {
        return Ok(None);
    }

    let logged_time = name("timestamp").ok_or(())?;
    let timestamp = DateTime::parse_from_rfc3339(logged_time).map_err(drop)?.with_timezone(&Utc);
    let model = name("model").unwrap_or("unknown");
    // ccusage's identity for a record that exists in both the live and the archived file. The
    // last two slots are its "replay counts", which let a partial record match its full copy.
    let replay = match (thoughts_only || candidates.is_some(), visible) {
        (true, _) => (visible, if thoughts_only { separate_thoughts } else { left_over }),
        (false, 0) => (left_over, 0),
        (false, _) => (visible, left_over),
    };
    let session = name("sessionId").unwrap_or(fallback_session);
    let key = serde_json::json!([session, logged_time, model, input, replay.0, cache_read, replay.1]);
    Ok(Some(UsageEvent {
        input,
        output,
        cache_read,
        reasoning: thoughts.min(output),
        dedupe_key: Some(key.to_string()),
        ..UsageEvent::new(PROVIDER, model, timestamp)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture;
    use crate::usage::UsageEvent;

    fn parsed() -> Parsed {
        parse(&[fixture("qwen/projects")])
    }

    fn counts(e: &UsageEvent) -> (u64, u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)
    }

    /// Counters of the live-chat event logged at 09:00:<sec>.
    fn at(sec: u32) -> (u64, u64, u64, u64, u64) {
        let p = parsed();
        let ts = format!("2026-04-01T09:00:{sec:02}+00:00");
        let found: Vec<_> = p.events.iter().filter(|e| e.timestamp.to_rfc3339() == ts).collect();
        assert!(!found.is_empty(), "no event at {ts}");
        counts(found[found.len() - 1])
    }

    #[test]
    fn cached_tokens_are_inside_the_prompt_and_thoughts_inside_candidates_are_not_added() {
        // total 1200 = prompt 1000 + candidates 200: no room left for separate thinking
        assert_eq!(at(1), (600, 200, 400, 0, 50));
    }

    #[test]
    fn thoughts_recorded_outside_candidates_are_added_to_output() {
        // total 1250 leaves exactly the 50 thinking tokens over
        assert_eq!(at(2), (600, 250, 400, 0, 50));
        // and only as much of them as the total has room for
        assert_eq!(at(9), (1000, 220, 0, 0, 50));
    }

    #[test]
    fn without_candidates_output_is_total_minus_prompt() {
        assert_eq!(at(3), (1000, 500, 0, 0, 60));
    }

    #[test]
    fn thoughts_alone_count_as_output() {
        assert_eq!(at(4), (100, 20, 0, 0, 20));
    }

    #[test]
    fn missing_model_is_unknown_and_missing_session_is_named_after_project_and_file() {
        let p = parsed();
        let e = p.events.iter().find(|e| e.model == "unknown").unwrap();
        assert_eq!(counts(e), (10, 5, 0, 0, 0));
        assert!(e.dedupe_key.as_deref().unwrap().starts_with(r#"["proj-a-live","#));
    }

    #[test]
    fn cached_count_is_capped_by_the_prompt() {
        let p = parsed();
        let e = p.events.iter().find(|e| e.model == "qwen3-max").unwrap();
        assert_eq!((e.provider, counts(e)), ("qwen", (0, 7, 70, 0, 0)));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-03-31T09:00:00+00:00");
    }

    #[test]
    fn a_record_in_both_live_and_archive_shares_a_dedupe_key() {
        let p = parsed();
        let key = r#"["s1","2026-04-01T09:00:01.000Z","qwen3-coder-plus",600,200,400,0]"#;
        assert_eq!(p.events.iter().filter(|e| e.dedupe_key.as_deref() == Some(key)).count(), 2);
        assert_eq!(p.events.len(), 8);
        assert_eq!(crate::usage::dedupe(p.events).len(), 7);
    }

    #[test]
    fn only_chats_and_their_flat_archive_are_read() {
        assert!(parsed().events.iter().all(|e| e.model != "should-not-appear"));
    }

    #[test]
    fn undated_and_broken_usage_lines_are_counted_other_lines_are_not() {
        // the usage line without a timestamp and the truncated usage line; `{oops`, the empty
        // usageMetadata, the total-only record and the system line are not usage
        assert_eq!(parsed().skipped, 2);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_are_the_projects_directories() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.qwen/projects")]);
        assert_eq!(roots(&Env::fake("/h", &[("QWEN_DATA_DIR", "/a, /b")])), vec![PathBuf::from("/a/projects"), PathBuf::from("/b/projects")]);
    }
}
