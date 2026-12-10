//! Codebuff: `<channel dir>/projects/**/chat-messages.json`, a JSON array of chat messages.
//! Each assistant message is one event; its usage sits in `metadata`, in one of several shapes.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "codebuff";

const UNKNOWN_MODEL: &str = "codebuff-unknown";

/// `projects` directories of the three release channels (Codebuff's data dirs still carry its
/// old name, Manicode). CODEBUFF_DATA_DIR (comma-separated) overrides them.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let Some(dirs) = env.list("CODEBUFF_DATA_DIR").filter(|dirs| !dirs.is_empty()) else {
        return env.home_dirs(&[".config/manicode/projects", ".config/manicode-dev/projects", ".config/manicode-staging/projects"]);
    };
    let projects = |dir: PathBuf| if dir.file_name().is_some_and(|n| n == "projects") { dir } else { dir.join("projects") };
    dirs.into_iter().map(projects).collect()
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for path in common::files(roots, |p| p.file_name().is_some_and(|n| n == "chat-messages.json")) {
        match read_json(&path) {
            Ok(Some(Value::Array(messages))) => parse_chat(&path, &messages, &mut parsed),
            Ok(None) => {}
            _ => parsed.skipped += 1,
        }
    }
    // A message saved more than once counts once and its last copy wins. The shared dedupe
    // keeps the first event per key, so settle it here.
    let mut seen = HashSet::new();
    parsed.events.reverse();
    parsed.events.retain(|e| seen.insert(e.dedupe_key.clone()));
    parsed.events.reverse();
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

fn parse_chat(path: &Path, messages: &[Value], parsed: &mut Parsed) {
    // <channel>/projects/<project>/chats/<chat id>/chat-messages.json
    let dir = |up: usize| path.ancestors().nth(up).and_then(Path::file_name).and_then(|n| n.to_str()).filter(|n| !n.is_empty());
    let chat_id = dir(1).unwrap_or("unknown");
    let session = format!("{}/{}/{chat_id}", dir(5).unwrap_or("manicode"), dir(3).unwrap_or("unknown"));
    let chat_time = chat_id_time(chat_id);

    for (ordinal, message) in messages.iter().enumerate() {
        let kind = text(message, "variant").or_else(|| text(message, "role"));
        if !matches!(kind, Some("ai" | "agent" | "assistant")) {
            continue;
        }
        let usage = message_usage(message);
        let output = usage.output.unwrap_or(0);
        let known = usage.input.saturating_add(output).saturating_add(usage.cache_write).saturating_add(usage.cache_read);
        let remainder = usage.total.saturating_sub(known);
        if known == 0 && remainder == 0 {
            continue;
        }
        // Never the file's mtime: that is the last save of the whole chat, not when the
        // message was sent.
        let Some(timestamp) = message_time(message).or(chat_time) else {
            parsed.skipped += 1;
            continue;
        };
        let model = usage.model.unwrap_or_else(|| UNKNOWN_MODEL.to_string());
        let key = match text(message, "id") {
            Some(id) => format!("{session}:{id}"),
            None => {
                // A copy that only logged a total must match the complete copy of the same message.
                let (output, remainder) = if usage.output.is_none() { (remainder, 0) } else { (output, remainder) };
                let (millis, input, read, write) = (timestamp.timestamp_millis(), usage.input, usage.cache_read, usage.cache_write);
                format!("{session}:{millis}:{model}:{ordinal}:{input}:{output}:{read}:{write}:{remainder}")
            }
        };
        parsed.events.push(UsageEvent {
            // Tokens of the reported total that no counter explains have no known kind.
            // shortcut: they are counted as input (ccusage keeps them in a separate total-only
            // bucket), revisit if UsageEvent gets a counter for unclassified tokens.
            input: usage.input.saturating_add(remainder),
            output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            dedupe_key: Some(key),
            ..UsageEvent::new(PROVIDER, model, timestamp)
        });
    }
}

#[derive(Default)]
struct Usage {
    model: Option<String>,
    input: u64,
    /// None = no source recorded an output count at all.
    output: Option<u64>,
    cache_write: u64,
    cache_read: u64,
    total: u64,
}

/// Sources in order of trust: `metadata.usage`, `metadata.codebuff.usage`, then the provider
/// usage of the agent run. A later source only fills what the earlier ones left blank.
fn message_usage(message: &Value) -> Usage {
    let mut usage = Usage::default();
    let Some(metadata) = message.get("metadata") else { return usage };
    usage.model = text(metadata, "model").map(str::to_string);
    fill(&mut usage, usage_object(metadata.get("usage")));
    fill(&mut usage, usage_object(metadata.pointer("/codebuff/usage")));
    let history = metadata.pointer("/runState/sessionState/mainAgentState/messageHistory").and_then(Value::as_array);
    for step in history.into_iter().flatten().rev() {
        let Some(options) = step.get("providerOptions").filter(|_| text(step, "role") == Some("assistant")) else { continue };
        let mut step_usage = usage_object(options.get("usage"));
        if let Some(codebuff) = options.get("codebuff") {
            fill(&mut step_usage, usage_object(codebuff.get("usage")));
            step_usage.model = text(codebuff, "model").map(str::to_string).or(step_usage.model);
        }
        fill(&mut usage, step_usage);
    }
    usage
}

fn usage_object(value: Option<&Value>) -> Usage {
    let Some(record) = value.filter(|v| v.is_object()) else { return Usage::default() };
    let pick = |from: &Value, keys: &[&str]| keys.iter().find_map(|key| from.get(*key)?.as_u64().filter(|n| *n > 0)).unwrap_or(0);
    let nested = |key: &str, inner: &str| record.get(key).map_or(0, |details| pick(details, &[inner]));
    // OpenAI-style usage: these cached tokens are a subset of the prompt tokens, so they leave
    // `input`. ccusage does not subtract them.
    let cached = nested("promptTokensDetails", "cachedTokens").max(nested("prompt_tokens_details", "cached_tokens"));
    let outputs = ["outputTokens", "output_tokens", "completionTokens", "completion_tokens"];
    Usage {
        model: text(record, "model").map(str::to_string),
        input: pick(record, &["inputTokens", "input_tokens", "promptTokens", "prompt_tokens"]).saturating_sub(cached),
        output: outputs.iter().map(|key| record.get(*key).and_then(Value::as_u64)).fold(None, prefer_output),
        cache_write: pick(
            record,
            &[
                "cacheCreationInputTokens",
                "cache_creation_input_tokens",
                "cacheCreationTokens",
                "cache_creation_tokens",
                "cachedTokensCreated",
                "cached_tokens_created",
            ],
        ),
        cache_read: pick(record, &["cacheReadInputTokens", "cache_read_input_tokens"]).max(cached),
        total: pick(record, &["totalTokens", "total_tokens", "total"]),
    }
}

fn fill(target: &mut Usage, fallback: Usage) {
    let counters = [
        (&mut target.input, fallback.input),
        (&mut target.cache_write, fallback.cache_write),
        (&mut target.cache_read, fallback.cache_read),
        (&mut target.total, fallback.total),
    ];
    for (slot, value) in counters {
        if *slot == 0 {
            *slot = value;
        }
    }
    target.output = prefer_output(target.output, fallback.output);
    if target.model.is_none() {
        target.model = fallback.model;
    }
}

/// The first positive count wins; a recorded zero still beats "not recorded".
fn prefer_output(primary: Option<u64>, fallback: Option<u64>) -> Option<u64> {
    primary.filter(|n| *n > 0).or(fallback).or(primary)
}

fn text<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn message_time(message: &Value) -> Option<DateTime<Utc>> {
    let sources = [message.get("timestamp"), message.get("createdAt"), message.pointer("/metadata/timestamp")];
    sources.into_iter().find_map(time)
}

fn time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    match value? {
        Value::String(s) => DateTime::parse_from_rfc3339(s).ok().map(|t| t.to_utc()),
        // Epoch seconds or milliseconds, told apart by magnitude.
        Value::Number(n) => match n.as_i64()? {
            raw if raw <= 0 => None,
            raw if raw < 10_000_000_000 => common::from_secs(raw),
            raw => common::from_ms(raw),
        },
        _ => None,
    }
}

/// Chat directories are named after their start time with the colons replaced:
/// `2026-01-02T03-04-05.000Z`.
fn chat_id_time(chat_id: &str) -> Option<DateTime<Utc>> {
    let (date, time) = chat_id.split_once('T')?;
    DateTime::parse_from_rfc3339(&format!("{date}T{}", time.replacen('-', ":", 2))).ok().map(|t| t.to_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture;

    fn parsed() -> Parsed {
        parse(&[fixture("codebuff/manicode/projects")])
    }

    fn by_model<'a>(p: &'a Parsed, model: &str) -> Vec<&'a UsageEvent> {
        let mut found: Vec<_> = p.events.iter().filter(|e| e.model == model).collect();
        found.sort_by_key(|e| e.timestamp);
        found
    }

    #[test]
    fn a_message_saved_twice_counts_once_and_the_last_copy_wins() {
        let p = parsed();
        let found = by_model(&p, "claude-sonnet-4-20250514");
        assert_eq!(found.len(), 1);
        let e = found[0];
        assert_eq!(e.provider, "codebuff");
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-02T03:04:06+00:00");
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write), (100, 50, 10, 20));
    }

    #[test]
    fn run_state_usage_is_the_fallback_and_cached_prompt_tokens_leave_input() {
        let p = parsed();
        let e = by_model(&p, "openai/gpt-5")[0];
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write), (90, 50, 10, 0));
        // no message timestamp: the chat directory name supplies it
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-02T03:04:05+00:00");
    }

    #[test]
    fn total_only_usage_is_counted_as_input_under_the_placeholder_model() {
        let p = parsed();
        let e = by_model(&p, "codebuff-unknown")[0];
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write), (789, 0, 0, 0));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-02T03:05:00+00:00"); // createdAt in seconds
    }

    #[test]
    fn first_positive_output_wins_and_blank_counters_are_filled_from_later_sources() {
        let p = parsed();
        let found = by_model(&p, "sample");
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].input, found[0].output, found[0].cache_read), (100, 50, 7));
        assert_eq!(found[0].timestamp.to_rfc3339(), "2026-01-02T03:06:00+00:00"); // timestamp in ms
        // inputTokens 3 plus the 7 tokens of the reported total that no counter explains
        assert_eq!((found[1].input, found[1].output), (10, 0));
        assert_eq!(found[1].timestamp.to_rfc3339(), "2026-02-01T00:00:00+00:00");
    }

    #[test]
    fn untimed_records_and_broken_files_are_counted_never_dated_by_mtime() {
        let p = parsed();
        assert_eq!(p.events.len(), 5);
        // two records in chat-b without a usable timestamp, one broken file
        assert_eq!(p.skipped, 3);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_cover_the_three_channels_and_env_overrides() {
        assert_eq!(
            roots(&Env::fake("/h", &[])),
            ["manicode", "manicode-dev", "manicode-staging"].map(|c| PathBuf::from(format!("/h/.config/{c}/projects")))
        );
        assert_eq!(
            roots(&Env::fake("/h", &[("CODEBUFF_DATA_DIR", "/a, /b/projects")])),
            [PathBuf::from("/a/projects"), PathBuf::from("/b/projects")]
        );
    }
}
