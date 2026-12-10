//! pi-agent: `<PI_AGENT_DIR>/**/*.jsonl` session files, assistant messages with `usage`.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

pub const PROVIDER: &str = "pi";

/// Session store roots. PI_AGENT_DIR (comma-separated) names stores directly and replaces the default.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    env.list("PI_AGENT_DIR").unwrap_or_else(|| env.home_dirs(&[".pi/agent/sessions"]))
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let mut sessions = Vec::new();
    for root in roots {
        // pi-subagents writes debug transcripts under `subagent-artifacts/` that repeat calls
        // already recorded in the primary session files.
        let primary = |p: &Path| !p.components().any(|c| c.as_os_str() == "subagent-artifacts");
        for path in common::files(std::slice::from_ref(root), |p| p.extension().is_some_and(|x| x == "jsonl") && primary(p)) {
            let (session, skipped) = read_session(path, root);
            sessions.push(session);
            parsed.skipped += skipped;
        }
    }
    let replayed = replayed_prefixes(&sessions);
    for (session, skip) in sessions.into_iter().zip(replayed) {
        parsed.events.extend(session.calls.into_iter().skip(skip).map(|call| call.event));
    }
    parsed
}

struct Session {
    path: PathBuf,
    header: Option<Header>,
    calls: Vec<Call>,
    replay: Replay,
}

struct Header {
    id: Option<String>,
    parent: Parent,
    /// When the session was created, in ms: for a fork, when it was taken.
    timestamp: Option<i64>,
}

enum Parent {
    Absent,
    Malformed,
    /// A file path (pi) or a bare session id (omp).
    Named(PathBuf),
}

struct Call {
    event: UsageEvent,
    signature: Signature,
    /// The `id` of the line in the session's entry tree.
    entry: Option<String>,
}

/// What makes two calls the same call: timestamp in ms, model, then input, output (or, when
/// that is 0, the tokens only the total accounts for), cache write, cache read and the total.
// shortcut: the logged cost is not compared, which is ccusage's `--mode calculate` identity; its
// default mode also keeps a copy whose `usage.cost.total` differs from the parent's (omp `/tan`
// clones zero it). Upgrade if forks whose copies must stay counted show up in real logs.
type Signature = (i64, Option<String>, [u64; 5]);

/// Which of a session's calls a fork taken from it can have copied.
enum Replay {
    /// Every call in file order.
    Linear,
    /// Indices into `calls` along the root-to-leaf branch, plus the file order as a fallback.
    Active(Vec<usize>),
    /// The entry tree is broken: nothing is treated as a copy.
    Invalid,
}

/// Trimmed string field, None when missing, not a string or blank.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn instant(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text).ok().map(|t| t.with_timezone(&Utc))
}

/// One session file and how many of its lines had to be skipped.
fn read_session(path: PathBuf, root: &Path) -> (Session, usize) {
    // The first directory under the store root; ccusage keys its dedupe on it.
    let project = path.parent().and_then(|dir| dir.strip_prefix(root).ok()).and_then(|rel| rel.components().next());
    let project = project.map_or("unknown".into(), |dir| dir.as_os_str().to_string_lossy());
    let stem = path.file_stem().map_or("unknown".into(), |stem| stem.to_string_lossy());
    let scope = format!("{project}/{}", stem.split_once('_').map_or(&*stem, |(_, session)| session));

    let (mut header, mut leading, mut links, mut calls, mut skipped) = (None, true, Vec::new(), Vec::new(), 0);
    let torn = common::read_lines(&path, |line| {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            leading = false;
            skipped += usize::from(!line.trim().is_empty());
            return;
        };
        let kind = text(&v, "type");
        // omp writes a title line before the session header, so the header is not always line 1.
        if leading && kind != Some("title") {
            leading = false;
            if kind == Some("session") {
                let parent = match (v.get("parentSession"), text(&v, "parentSession")) {
                    (None, _) => Parent::Absent,
                    (Some(_), None) => Parent::Malformed,
                    (Some(_), Some(name)) => Parent::Named(PathBuf::from(name)),
                };
                let timestamp = text(&v, "timestamp").and_then(instant).map(|t| t.timestamp_millis());
                header = Some(Header { id: text(&v, "id").map(String::from), parent, timestamp });
            }
        }
        if v.is_object() && !matches!(kind, Some("session" | "title")) {
            links.push((text(&v, "id").map(String::from), text(&v, "parentId").map(String::from)));
        }
        match call(&v, &scope) {
            Ok(found) => calls.extend(found),
            Err(()) => skipped += 1,
        }
    });
    let replay = replay_path(&links, &calls);
    (Session { path, header, calls, replay }, skipped + torn)
}

/// Ok(None) = not an assistant message with usage, Err = one we cannot use.
fn call(v: &Value, scope: &str) -> Result<Option<Call>, ()> {
    let message = &v["message"];
    let usage = &message["usage"];
    // Version 1 lines have no `type` at all.
    if text(v, "type").is_some_and(|kind| kind != "message") || text(message, "role") != Some("assistant") || usage.is_null() {
        return Ok(None);
    }
    if !usage.is_object() {
        return Err(());
    }
    let counters = ["input", "output", "cacheRead", "cacheWrite"].map(|key| usage[key].as_u64().unwrap_or(0));
    let sum = counters.iter().try_fold(0u64, |sum, &n| sum.checked_add(n)).ok_or(())?;
    // Tokens that only `totalTokens` accounts for have no counter to go to, so they are dropped
    // from the event; they still tell a call apart from one that lacks them.
    let remainder = usage["totalTokens"].as_u64().unwrap_or(0).saturating_sub(sum);
    if sum == 0 && remainder == 0 {
        return Ok(None);
    }
    let timestamp = text(v, "timestamp").and_then(instant).ok_or(())?;
    let model = text(message, "model");
    let [input, output, cache_read, cache_write] = counters;
    let tokens = [input, if output == 0 { remainder } else { output }, cache_write, cache_read, sum.saturating_add(remainder)];
    let signature = (timestamp.timestamp_millis(), model.map(String::from), tokens);
    let event = UsageEvent {
        input, // already uncached
        output,
        cache_read,
        cache_write,
        dedupe_key: Some(format!("{scope}:{signature:?}")),
        local: text(message, "provider").is_some_and(common::is_local_provider),
        ..UsageEvent::new(PROVIDER, model.unwrap_or("unknown"), timestamp)
    };
    Ok(Some(Call { event, signature, entry: text(v, "id").map(String::from) }))
}

fn replay_path(links: &[(Option<String>, Option<String>)], calls: &[Call]) -> Replay {
    // Version 1 sessions predate entry links: their file order is the only history.
    if links.iter().all(|(id, parent)| id.is_none() && parent.is_none()) {
        return Replay::Linear;
    }
    let mut parents: HashMap<&str, Option<&str>> = HashMap::new();
    for (id, parent) in links {
        let Some(id) = id.as_deref() else { return Replay::Invalid };
        if parents.insert(id, parent.as_deref()).is_some() {
            return Replay::Invalid;
        }
    }
    if parents.values().flatten().any(|parent| !parents.contains_key(parent)) || has_cycle(&parents) {
        return Replay::Invalid;
    }
    let by_entry: HashMap<&str, usize> = calls.iter().enumerate().filter_map(|(at, call)| Some((call.entry.as_deref()?, at))).collect();
    // pi writes the current leaf last and leaves abandoned siblings earlier in the file.
    let mut entry = links.last().and_then(|(id, _)| id.as_deref());
    let mut active = Vec::new();
    while let Some(id) = entry {
        active.extend(by_entry.get(id));
        entry = parents.get(id).copied().flatten();
    }
    active.reverse();
    Replay::Active(active)
}

fn has_cycle(parents: &HashMap<&str, Option<&str>>) -> bool {
    let mut cleared: HashSet<&str> = HashSet::new();
    for &start in parents.keys() {
        let (mut path, mut entry) = (HashSet::new(), Some(start));
        while let Some(id) = entry.filter(|id| !cleared.contains(id)) {
            if !path.insert(id) {
                return true;
            }
            entry = parents.get(id).copied().flatten();
        }
        cleared.extend(path);
    }
    false
}

/// For each session, how many of its leading calls are copies of its parent's history.
/// Missing, malformed, self-referential or cyclic lineage leaves a session untouched, so usage
/// is never discarded on a guess.
fn replayed_prefixes(sessions: &[Session]) -> Vec<usize> {
    let paths: Vec<PathBuf> = sessions.iter().map(|session| normalize(&session.path)).collect();
    let mut by_path: HashMap<&Path, usize> = HashMap::new();
    for (at, path) in paths.iter().enumerate() {
        by_path.entry(path).or_insert(at);
    }
    // omp names a fork's parent by session id; only an id that a single file carries counts.
    let mut by_id: HashMap<&str, Option<usize>> = HashMap::new();
    for (session, path) in sessions.iter().zip(&paths) {
        let Some(id) = session.header.as_ref().and_then(|header| header.id.as_deref()) else { continue };
        let file = by_path.get(path.as_path()).copied();
        by_id.entry(id).and_modify(|known| *known = if *known == file { file } else { None }).or_insert(file);
    }

    // Per session: its parent and when it forked off, None for a root, Err when the lineage
    // cannot be trusted.
    let lineage = |(child, session): (usize, &Session)| -> Result<Option<(usize, i64)>, ()> {
        let header = session.header.as_ref().ok_or(())?;
        let forked_at = header.timestamp.ok_or(())?;
        let name = match &header.parent {
            Parent::Absent => return Ok(None),
            Parent::Malformed => return Err(()),
            Parent::Named(name) => name,
        };
        let beside = session.path.parent().filter(|_| name.is_relative()).map(|dir| normalize(&dir.join(name)));
        let by_file = by_path.get(normalize(name).as_path()).or_else(|| by_path.get(beside.as_deref()?)).copied();
        let bare_id = name.to_str().filter(|_| name.is_relative() && name.components().count() == 1);
        let parent = by_file.or_else(|| by_id.get(bare_id?).copied().flatten());
        parent.filter(|&parent| parent != child).map(|parent| Some((parent, forked_at))).ok_or(())
    };
    let lineage: Vec<_> = sessions.iter().enumerate().map(lineage).collect();

    let prefix = |child: usize| -> Option<usize> {
        let (parent, forked_at) = lineage.get(child)?.ok()??;
        // Every ancestor up to a root has to be sound, and the chain has to end.
        let (mut seen, mut at) = (HashSet::new(), child);
        while let Some((ancestor, _)) = lineage.get(at)?.ok()? {
            if !seen.insert(at) {
                return None;
            }
            at = ancestor;
        }
        Some(replayed(sessions.get(parent)?, sessions.get(child)?, forked_at))
    };
    (0..sessions.len()).map(|child| prefix(child).unwrap_or(0)).collect()
}

/// How many leading calls of `child` match what `parent` held when the fork was taken.
fn replayed(parent: &Session, child: &Session, forked_at: i64) -> usize {
    let matching = |candidate: &mut dyn Iterator<Item = &Call>| {
        let candidate = candidate.take_while(|call| call.signature.0 <= forked_at);
        child.calls.iter().zip(candidate).take_while(|(own, theirs)| own.signature == theirs.signature).count()
    };
    match (&child.replay, &parent.replay) {
        (Replay::Invalid, _) | (_, Replay::Invalid) => 0,
        (_, Replay::Linear) => matching(&mut parent.calls.iter()),
        // pi forks copy only the active branch, omp forks the whole file with its abandoned
        // branches. Both must match in order from the start, so the longer match is the copy.
        (_, Replay::Active(branch)) => {
            matching(&mut branch.iter().filter_map(|&at| parent.calls.get(at))).max(matching(&mut parent.calls.iter()))
        }
    }
}

/// Lexically absolute path, so the same file is found however a log spells it.
fn normalize(path: &Path) -> PathBuf {
    let mut normalized = if path.is_absolute() { PathBuf::new() } else { std::env::current_dir().unwrap_or_default() };
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};
    use serde_json::json;

    fn parsed() -> Parsed {
        parse(&[fixture("pi/sessions")])
    }

    /// Input tokens of the events of one `<project>/<session>`, in log order.
    fn inputs(p: &Parsed, session: &str) -> Vec<u64> {
        let prefix = format!("{session}:");
        let own = p.events.iter().filter(|e| e.dedupe_key.as_deref().is_some_and(|k| k.starts_with(&prefix)));
        own.map(|e| e.input).collect()
    }

    #[test]
    fn assistant_usage_maps_straight_onto_the_disjoint_counters() {
        let p = parsed();
        let e = p.events.iter().find(|e| e.input == 100).unwrap();
        assert_eq!((e.provider, e.model.as_str(), e.local), ("pi", "gpt-5", false));
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write, e.reasoning), (100, 10, 20, 3, 0));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-02T10:00:00+00:00");
    }

    #[test]
    fn only_assistant_messages_with_usage_count() {
        let p = parsed();
        // not the toolResult, the custom entry, the all-zero usage or the subagent debug transcript
        assert_eq!(inputs(&p, "project-a/root"), vec![100, 200, 300]);
        assert!(p.events.iter().all(|e| e.input != 999_999));
        assert_eq!(p.events.len(), 18);
    }

    #[test]
    fn untyped_legacy_lines_count_and_tokens_only_in_the_total_are_dropped() {
        let p = parsed();
        assert_eq!(inputs(&p, "unknown/legacy"), vec![1, 1, 10]);
        let local = p.events.iter().find(|e| e.model == "llama-local").unwrap();
        assert!(local.local);
        let unnamed = p.events.iter().find(|e| e.input == 10).unwrap();
        assert_eq!((unnamed.model.as_str(), unnamed.output), ("unknown", 0));
        assert_eq!(unnamed.timestamp.to_rfc3339(), "2026-03-31T22:00:01+00:00");
    }

    #[test]
    fn a_line_repeated_inside_a_session_shares_its_dedupe_key() {
        assert_eq!(crate::usage::dedupe(parsed().events).len(), 17);
    }

    #[test]
    fn a_fork_drops_the_prefix_it_replays_from_its_parent_file() {
        let p = parsed();
        // parentSession is a path relative to the fork
        assert_eq!(inputs(&p, "project-a/child"), vec![50]);
    }

    #[test]
    fn the_parent_candidate_is_its_active_branch_or_its_whole_file_whichever_matches_longer() {
        let p = parsed();
        assert_eq!(inputs(&p, "project-b/omp-parent"), vec![1000, 111, 2000]);
        // pi copies the root-to-leaf branch, omp the whole file with the abandoned sibling
        assert_eq!(inputs(&p, "project-b/pi-fork"), vec![7]);
        assert_eq!(inputs(&p, "project-b/omp-fork"), vec![9]);
    }

    #[test]
    fn only_a_leading_match_no_later_than_the_fork_time_is_a_replay() {
        let p = parsed();
        assert_eq!(inputs(&p, "project-b/late"), vec![4, 1000]);
        // the parent wrote its second call after the fork was taken
        assert_eq!(inputs(&p, "project-c/ts-fork"), vec![70]);
        assert_eq!(inputs(&p, "project-c/ts-root"), vec![60, 70]);
    }

    #[test]
    fn a_fork_whose_parent_is_not_in_the_store_keeps_everything() {
        assert_eq!(inputs(&parsed(), "project-c/orphan"), vec![5]);
    }

    #[test]
    fn malformed_lines_and_undated_usage_are_skipped_and_counted() {
        assert_eq!(parsed().skipped, 2);
    }

    fn header(id: &str, parent: Option<Value>) -> String {
        let mut header = json!({"type": "session", "id": id, "timestamp": "2026-05-01T00:00:00.000Z"});
        if let Some(parent) = parent {
            header["parentSession"] = parent;
        }
        header.to_string()
    }

    fn call(id: &str, parent: Option<&str>, input: u64) -> String {
        let usage = json!({"input": input, "output": 1});
        json!({"type": "message", "id": id, "parentId": parent, "timestamp": "2026-04-30T00:00:00.000Z",
               "message": {"role": "assistant", "model": "gpt-5", "usage": usage}})
        .to_string()
    }

    fn store(name: &str, files: &[(&str, Vec<String>)]) -> PathBuf {
        let root = scratch(name);
        for (rel, lines) in files {
            std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
            std::fs::write(root.join(rel), lines.join("\n")).unwrap();
        }
        root
    }

    #[test]
    fn an_absolute_parent_path_resolves_too() {
        let root = scratch("pi-abs");
        let parent = root.join("p/parent.jsonl").to_string_lossy().into_owned();
        let root = store("pi-abs", &[
            ("p/parent.jsonl", vec![header("parent", None), call("a", None, 10)]),
            ("p/kid.jsonl", vec![header("kid", Some(json!(parent))), call("a", None, 10), call("b", Some("a"), 20)]),
        ]);
        let p = parse(&[root]);
        assert_eq!(inputs(&p, "p/kid"), vec![20]);
        assert_eq!(inputs(&p, "p/parent"), vec![10]);
    }

    #[test]
    fn broken_lineage_never_discards_usage() {
        let copy = || call("a", None, 10);
        let root = store("pi-fail-open", &[
            // a cycle of two sessions
            ("cycle/one.jsonl", vec![header("one", Some(json!("two"))), copy()]),
            ("cycle/two.jsonl", vec![header("two", Some(json!("one"))), copy()]),
            // a session that names itself
            ("self/me.jsonl", vec![header("me", Some(json!("me"))), copy()]),
            // parentSession that is not a path
            ("odd/base.jsonl", vec![header("base", None), copy()]),
            ("odd/kid.jsonl", vec![header("odd-kid", Some(json!(42))), copy()]),
            // two files claim the parent's session id
            ("twins/t1.jsonl", vec![header("twin", None), copy()]),
            ("twins/t2.jsonl", vec![header("twin", None), copy()]),
            ("twins/kid.jsonl", vec![header("twin-kid", Some(json!("twin"))), copy()]),
            // the fork's own entry tree is broken (an id used twice)
            ("tree/kid.jsonl", vec![header("tree-kid", Some(json!("base"))), copy(), copy()]),
            // the parent's entry tree is broken (an entry points at a parent that is not there)
            ("tree/gap.jsonl", vec![header("gap", None), call("a", Some("ghost"), 10)]),
            ("tree/gap-kid.jsonl", vec![header("gap-kid", Some(json!("gap"))), call("a", Some("ghost"), 10)]),
        ]);
        let p = parse(&[root]);
        assert_eq!(p.events.len(), 12);
        assert_eq!(p.skipped, 0);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_are_the_default_store_or_every_store_in_the_env_list() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.pi/agent/sessions")]);
        assert_eq!(roots(&Env::fake("/h", &[("PI_AGENT_DIR", "/a, /b")])), vec![PathBuf::from("/a"), PathBuf::from("/b")]);
    }
}
