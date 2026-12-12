//! Claude Code (and Claude Desktop Cowork): `<config>/projects/**/*.jsonl`, lines with `type == "assistant"`.
//! Accounting rules follow ccusage's Claude adapter (see its `src/README.md`).

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

pub const PROVIDER: &str = "claude-code";

/// Claude Desktop's Cowork sessions: each keeps Claude Code transcripts in its own
/// `.claude/projects`, next to an `audit.jsonl` that repeats them without `requestId`.
const COWORK_MAC: &str = "Library/Application Support/Claude/local-agent-mode-sessions";
const COWORK_WIN: &str = "AppData/Roaming/Claude/local-agent-mode-sessions";

/// `projects` directories to scan, then Cowork's. CLAUDE_CONFIG_DIR (comma-separated) overrides
/// the Claude Code defaults only: Cowork is another app.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let mut roots = match env.list("CLAUDE_CONFIG_DIR") {
        Some(dirs) => dirs.iter().map(|d| d.join("projects")).collect(),
        None => env.home_dirs(&[".claude/projects", ".config/claude/projects"]),
    };
    roots.extend(env.home_dirs(&[COWORK_MAC, COWORK_WIN]));
    roots
}

/// Parse every `*.jsonl` under each root. Missing roots are skipped quietly.
pub fn parse(roots: &[PathBuf]) -> Parsed {
    // audit.jsonl: Cowork's copy of its transcript, without requestId; it would count twice.
    let files = common::files(roots, |p| p.extension().is_some_and(|x| x == "jsonl") && !p.ends_with("audit.jsonl"));
    let per_file = common::par_map(&files, |path| {
        let (mut responses, mut skipped) = (Vec::new(), 0);
        let file_session = path.to_string_lossy().into_owned();
        skipped += common::read_lines(path, |line| match parse_line(line, &file_session) {
            Ok(Some(response)) => responses.push(response),
            Ok(None) => {}
            Err(()) => skipped += 1,
        });
        (responses, skipped)
    });
    let mut skipped = 0;
    let mut responses = Vec::new();
    for (file_responses, file_skipped) in per_file {
        responses.extend(file_responses);
        skipped += file_skipped;
    }

    // Claude Code writes one line per content block and copies responses into resumed and
    // subagent transcripts. Per key keep the main-thread copy, then the fullest one.
    let mut best: HashMap<String, usize> = HashMap::new();
    let mut keep = vec![true; responses.len()];
    for (i, r) in responses.iter().enumerate() {
        let Some(key) = &r.event.dedupe_key else { continue };
        match best.get(key).copied() {
            Some(j) if r.rank() > responses[j].rank() => {
                keep[j] = false;
                best.insert(key.clone(), i);
            }
            Some(_) => keep[i] = false,
            None => {
                best.insert(key.clone(), i);
            }
        }
    }

    // A sidechain file (`/btw`, subagents) can replay a parent message under a new request id,
    // parent cache reads included. Within one session, the parent copy is the real one.
    let mut by_message: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (i, r) in responses.iter().enumerate().filter(|(i, _)| keep[*i]) {
        if let Some(id) = &r.message_id {
            by_message.entry((&r.session, id)).or_default().push(i);
        }
    }
    for copies in by_message.values().filter(|c| c.len() > 1 && c.iter().any(|&i| responses[i].sidechain)) {
        let survivor = copies.iter().copied().find(|&i| !responses[i].sidechain).unwrap_or(copies[0]);
        for &i in copies {
            keep[i] = i == survivor || !responses[i].sidechain;
        }
    }

    // The agent's cwd follows it into subdirectories; the project is where the session started.
    let mut started: HashMap<&str, (DateTime<Utc>, &str)> = HashMap::new();
    for r in &responses {
        if let Some(cwd) = &r.event.project {
            let first = started.entry(&r.session).or_insert((r.event.timestamp, cwd));
            if r.event.timestamp < first.0 {
                *first = (r.event.timestamp, cwd);
            }
        }
    }
    let started: HashMap<String, String> = started.into_iter().map(|(s, (_, cwd))| (s.to_string(), cwd.to_string())).collect();
    let events = responses
        .into_iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .flat_map(|(r, _)| {
            let project = started.get(&r.session).cloned();
            std::iter::once(r.event).chain(r.advisors).map(move |e| UsageEvent { project: project.clone(), ..e })
        })
        .collect();
    Parsed { events, skipped }
}

/// One API response as logged, before copies are reconciled.
struct Response {
    event: UsageEvent,
    /// Advisor-model usage riding on this response; counted only if the response survives.
    advisors: Vec<UsageEvent>,
    sidechain: bool,
    session: String,
    message_id: Option<String>,
}

impl Response {
    fn rank(&self) -> (bool, u64) {
        let e = &self.event;
        (!self.sidechain, e.input + e.output + e.cache_read + e.cache_write)
    }
}

#[derive(Deserialize)]
struct Kind {
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct AssistantLine {
    timestamp: DateTime<Utc>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    cwd: Option<String>,
    message: Message,
}

/// Older Claude Code versions log subagent responses inside the parent transcript, wrapped
/// in a progress record: `data.message` is then shaped like an assistant line.
#[derive(Deserialize)]
struct ProgressLine {
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    cwd: Option<String>,
    data: ProgressData,
}

#[derive(Deserialize)]
struct ProgressData {
    message: AssistantLine,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: String,
    usage: Usage,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(flatten)]
    tokens: Tokens,
    inference_geo: Option<String>,
    // `type: "message"` iterations repeat the top-level totals; only advisor ones add usage.
    iterations: Option<Vec<Iteration>>,
}

#[derive(Deserialize)]
struct Tokens {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
    output_tokens_details: Option<OutputDetails>,
}

/// How `cache_creation_input_tokens` splits by cache lifetime.
#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct OutputDetails {
    thinking_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct Iteration {
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    #[serde(flatten)]
    tokens: Tokens,
}

impl Tokens {
    fn into_event(self, model: String, timestamp: DateTime<Utc>, key: Option<String>) -> UsageEvent {
        let cache_write = self.cache_creation_input_tokens.unwrap_or(0);
        UsageEvent {
            input: self.input_tokens.unwrap_or(0), // already uncached in Claude Code logs
            output: self.output_tokens.unwrap_or(0),
            cache_read: self.cache_read_input_tokens.unwrap_or(0),
            cache_write,
            cache_write_1h: self.cache_creation.and_then(|c| c.ephemeral_1h_input_tokens).unwrap_or(0).min(cache_write),
            reasoning: self.output_tokens_details.and_then(|d| d.thinking_tokens).unwrap_or(0),
            dedupe_key: key,
            ..UsageEvent::new(PROVIDER, model, timestamp)
        }
    }
}

/// Ok(None) = a line we do not care about, Err = malformed.
fn parse_line(line: &str, file_session: &str) -> Result<Option<Response>, ()> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    // Two passes: other line types reuse field names with other shapes.
    let kind: Kind = serde_json::from_str(line).map_err(drop)?;
    let assistant: AssistantLine = match kind.kind.as_deref() {
        Some("assistant") => serde_json::from_str(line).map_err(drop)?,
        // Most progress records are tool output, not usage: not matching is not an error.
        Some("progress") => match serde_json::from_str::<ProgressLine>(line) {
            Ok(p) => AssistantLine { session_id: p.data.message.session_id.or(p.session_id), cwd: p.data.message.cwd.or(p.cwd), ..p.data.message },
            Err(_) => return Ok(None),
        },
        _ => return Ok(None),
    };
    let AssistantLine { timestamp, request_id, session_id, is_sidechain, cwd, message } = assistant;
    let project = cwd.filter(|c| !c.trim().is_empty());
    if message.model == "<synthetic>" {
        return Ok(None); // client-side error placeholder, no API call behind it
    }
    let session = session_id.unwrap_or_else(|| file_session.to_string());
    let key = message.id.as_ref().map(|id| match &request_id {
        Some(req) => format!("{id}:{req}"),
        // shortcut: gateways without request ids are matched on session and timestamp only;
        // port ccusage's parentUuid response-chain matching if such logs overcount.
        None => format!("{id}:{session}:{}", timestamp.timestamp_millis()),
    });
    let advisors = message
        .usage
        .iterations
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .filter(|(_, it)| it.kind.as_deref() == Some("advisor_message"))
        .filter_map(|(n, it)| {
            let model = it.model.filter(|m| !m.is_empty())?;
            let advisor_key = key.as_ref().map(|k| format!("{k}:advisor:{n}"));
            Some(UsageEvent { project: project.clone(), ..it.tokens.into_event(model, timestamp, advisor_key) })
        })
        .collect();
    let region = message.usage.inference_geo.filter(|g| !g.is_empty() && !g.eq_ignore_ascii_case("global"));
    Ok(Some(Response {
        event: UsageEvent { region, project, ..message.usage.tokens.into_event(message.model, timestamp, key) },
        advisors,
        sidechain: is_sidechain.unwrap_or(false),
        session,
        message_id: message.id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::fixture as fixture_path;

    fn fixture() -> Parsed {
        parse(&[fixture_path("claude/projects")])
    }

    fn find<'a>(p: &'a Parsed, key: &str) -> Vec<&'a UsageEvent> {
        p.events.iter().filter(|e| e.dedupe_key.as_deref() == Some(key)).collect()
    }

    fn counters(e: &UsageEvent) -> (u64, u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)
    }

    #[test]
    fn maps_top_level_usage_and_ignores_message_iterations() {
        let p = fixture();
        let e = find(&p, "msg_1:req_1")[0];
        assert_eq!(e.provider, "claude-code");
        assert_eq!(e.model, "claude-opus-5-5");
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-02T03:04:05+00:00");
        assert_eq!(counters(e), (10, 100, 1000, 200, 30));
    }

    #[test]
    fn null_thinking_details_mean_zero_reasoning() {
        let p = fixture();
        assert_eq!(counters(find(&p, "msg_2:req_2")[0]), (5, 50, 0, 0, 0));
    }

    #[test]
    fn inference_geo_becomes_the_region_unless_it_is_global() {
        let p = fixture();
        assert_eq!(find(&p, "msg_2:req_2")[0].region.as_deref(), Some("us"));
        assert_eq!(find(&p, "msg_1:req_1")[0].region, None);
    }

    #[test]
    fn the_sessions_first_cwd_becomes_the_project_of_every_response_in_it() {
        let p = fixture();
        assert_eq!(find(&p, "msg_1:req_1")[0].project.as_deref(), Some("/Users/me/proj"));
        // msg_2 was made later from a subdirectory of the same session
        assert_eq!(find(&p, "msg_2:req_2")[0].project.as_deref(), Some("/Users/me/proj"));
        // sessions that never log a cwd have no project
        assert!(p.events.iter().any(|e| e.project.is_none()));
    }

    #[test]
    fn walks_nested_subagent_files() {
        assert_eq!(find(&fixture(), "msg_3:req_3").len(), 1);
    }

    #[test]
    fn a_response_repeated_within_and_across_files_counts_once() {
        // twice in sess-a.jsonl, once replayed in the subagent file
        assert_eq!(find(&fixture(), "msg_1:req_1").len(), 1);
    }

    #[test]
    fn the_copy_with_the_larger_token_total_survives() {
        let p = fixture();
        assert_eq!(counters(find(&p, "msg_big:req_big")[0]), (4, 90, 0, 0, 0));
    }

    #[test]
    fn advisor_iterations_are_separate_usage_under_their_own_model() {
        let p = fixture();
        assert_eq!(counters(find(&p, "msg_adv:req_adv")[0]), (1, 2, 0, 0, 0));
        let advisor = find(&p, "msg_adv:req_adv:advisor:1");
        assert_eq!(advisor.len(), 1);
        assert_eq!(advisor[0].model, "claude-fable-5-2");
        assert_eq!(counters(advisor[0]), (70, 7, 700, 0, 0));
        // the advisor iteration with a null model is not usable
        assert_eq!(p.events.iter().filter(|e| e.dedupe_key.as_deref().is_some_and(|k| k.contains(":advisor:"))).count(), 1);
    }

    #[test]
    fn sidechain_replay_of_a_parent_message_is_dropped_but_own_sidechain_usage_counts() {
        let p = fixture();
        assert_eq!(find(&p, "msg_p:req_p").len(), 1);
        assert_eq!(find(&p, "msg_p:req_replay").len(), 0);
        assert_eq!(find(&p, "msg_s:req_s").len(), 1);
    }

    #[test]
    fn without_request_id_same_timestamp_collapses_and_distinct_timestamps_stay() {
        let p = fixture();
        let gateway: Vec<_> = p.events.iter().filter(|e| e.model == "gateway-model").collect();
        assert_eq!(gateway.iter().map(|e| e.input).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn agent_progress_wrappers_carry_usage_and_other_progress_lines_are_ignored() {
        let p = fixture();
        let e = find(&p, "msg_prog:req_prog");
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].model.as_str(), counters(e[0])), ("claude-haiku-5-5", (7, 2, 0, 0, 0)));
    }

    #[test]
    fn synthetic_and_non_assistant_lines_are_ignored_not_counted() {
        let p = fixture();
        assert!(p.events.iter().all(|e| e.model != "<synthetic>"));
        assert_eq!(p.events.len(), 13);
    }

    #[test]
    fn one_hour_cache_writes_are_kept_apart_inside_cache_write() {
        let p = fixture();
        let e = find(&p, "msg_1h:req_1h")[0];
        assert_eq!((e.cache_write, e.cache_write_1h), (500, 400));
        // no breakdown (or a null one): every write is a 5-minute write
        assert_eq!((find(&p, "msg_nobreak:req_nobreak")[0].cache_write_1h, find(&p, "msg_1:req_1")[0].cache_write_1h), (0, 0));
    }

    #[test]
    fn malformed_lines_are_skipped_and_counted() {
        // `{not json` and the assistant line with no usage
        assert_eq!(fixture().skipped, 2);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn default_roots_cover_both_config_locations() {
        assert_eq!(
            roots(&Env::fake("/home/me", &[])),
            [".claude/projects", ".config/claude/projects", COWORK_MAC, COWORK_WIN]
                .map(|r| PathBuf::from("/home/me").join(r))
                .to_vec()
        );
    }

    #[test]
    fn cowork_transcripts_count_once_and_audit_copies_are_skipped() {
        let p = parse(&[fixture_path("claude/cowork")]);
        assert_eq!((p.events.len(), p.skipped), (1, 0));
        assert_eq!((p.events[0].model.as_str(), p.events[0].output), ("claude-sonnet-5", 50));
    }

    #[test]
    fn config_dir_env_overrides_defaults() {
        assert_eq!(
            roots(&Env::fake("/home/me", &[("CLAUDE_CONFIG_DIR", "/a, /b")])),
            vec![
                PathBuf::from("/a/projects"),
                PathBuf::from("/b/projects"),
                PathBuf::from("/home/me").join(COWORK_MAC),
                PathBuf::from("/home/me").join(COWORK_WIN),
            ]
        );
    }
}
