//! OpenClaw: session transcripts in `<root>/**/*.jsonl` (plus archived `.jsonl.reset.*` and
//! `.jsonl.deleted.*` files) and, since 2026.9, per-agent SQLite stores at
//! `<root>/agents/*/agent/openclaw-agent.sqlite`. One event per assistant message with `usage`.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "openclaw";

/// OPENCLAW_DIR (comma-separated) replaces every default, the tool's earlier names included.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    match env.list("OPENCLAW_DIR").filter(|dirs| !dirs.is_empty()) {
        Some(dirs) => dirs,
        None => env.home_dirs(&[".openclaw", ".clawdbot", ".moltbot", ".moldbot"]),
    }
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut skipped = 0;
    let mut from_sqlite = Vec::new();
    for db in roots.iter().flat_map(|root| agent_databases(root)) {
        skipped += read_database(&db, &mut from_sqlite);
    }
    let mut from_jsonl = Vec::new();
    // shortcut: symlinked directories below a root are not followed (ccusage follows them); upgrade when common::files does.
    for file in common::files(roots, |path| session_id(path).is_some()) {
        let mut session = Session::new(session_id(&file).unwrap_or_default(), false);
        let mut bad = 0;
        let torn = common::read_lines(&file, |line| match session.read(line, None) {
            Ok(Some(entry)) => from_jsonl.push(entry),
            Ok(None) => {}
            Err(()) => bad += 1,
        });
        skipped += bad + torn;
    }

    // Same precedence as ccusage: `openclaw doctor --fix` copies JSONL events into SQLite and
    // leaves the files behind, so a database event stands for every file copy of it, whatever
    // cost that copy carries. Otherwise two records are one request when their content matches.
    let (with_id, bare): (Vec<Entry>, Vec<Entry>) = from_sqlite.into_iter().partition(|e| e.id.is_some());
    let (mut ids, mut contents, mut migrated) = (HashSet::new(), HashSet::new(), HashSet::new());
    let mut events = Vec::new();
    for e in with_id.into_iter().chain(bare) {
        let content = (e.identity.clone(), e.cost);
        let is_new = match &e.id {
            Some(id) => ids.insert((e.identity.0.clone(), id.clone())),
            None => !contents.contains(&content),
        };
        if is_new {
            contents.insert(content);
            migrated.insert(e.identity);
            events.push(e.event);
        }
    }
    for e in from_jsonl {
        if !migrated.contains(&e.identity) && contents.insert((e.identity, e.cost)) {
            events.push(e.event);
        }
    }
    Parsed { events, skipped }
}

/// Session, timestamp (ms), model and the five token counters: what survives a migration.
type Identity = (String, i64, String, [u64; 5]);

struct Entry {
    event: UsageEvent,
    identity: Identity,
    /// Bit pattern of the logged cost, so it can be hashed.
    cost: u64,
    /// Event id; only SQLite rows keep theirs.
    id: Option<String>,
}

/// One transcript being read in order: model changes apply to the messages after them.
struct Session {
    id: String,
    keeps_ids: bool,
    model: Option<String>,
    provider: Option<String>,
}

impl Session {
    fn new(id: String, keeps_ids: bool) -> Self {
        Session { id, keeps_ids, model: None, provider: None }
    }

    /// Ok(None) = not a usage record, Err = a usage record we cannot use.
    fn read(&mut self, text: &str, fallback: Option<DateTime<Utc>>) -> Result<Option<Entry>, ()> {
        // Same cheap filter as ccusage: other records are never decoded, so a torn one is no error.
        if !["\"model_change\"", "\"model-snapshot\"", "\"usage\""].iter().any(|marker| text.contains(marker)) {
            return Ok(None);
        }
        let v: Value = serde_json::from_str(text).map_err(drop)?;
        let kind = v["type"].as_str();
        if kind == Some("model_change") || (kind == Some("custom") && v["customType"] == "model-snapshot") {
            let source = if v["data"].is_object() { &v["data"] } else { &v };
            if let Some(model) = text_of(&source["modelId"]).or_else(|| text_of(&source["model"])) {
                self.model = Some(model);
            }
            if let Some(provider) = text_of(&source["provider"]) {
                self.provider = Some(provider);
            }
            return Ok(None);
        }
        let message = &v["message"];
        if kind != Some("message") || message["role"] != "assistant" {
            return Ok(None);
        }
        let usage = match &message["usage"] {
            Value::Null => return Ok(None),
            usage @ Value::Object(_) => usage,
            _ => return Err(()),
        };
        let count = |key: &str| usage[key].as_u64().unwrap_or(0);
        let (input, output, cache_read, cache_write) = (count("input"), count("output"), count("cacheRead"), count("cacheWrite"));
        let counted = [output, cache_read, cache_write].iter().try_fold(input, |sum, n| sum.checked_add(*n)).ok_or(())?;
        // shortcut: `totalTokens` beyond the four counters has no type, so it is dropped (ccusage
        // keeps it as untyped extra tokens); upgrade if UsageEvent gains an untyped counter.
        if counted == 0 {
            return Ok(None);
        }
        let timestamp = timestamp(&message["timestamp"]).or_else(|| timestamp(&v["timestamp"])).or(fallback).ok_or(())?;
        let model = text_of(&message["modelId"])
            .or_else(|| text_of(&message["model"]))
            .or_else(|| self.model.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let provider = text_of(&message["provider"]).or_else(|| self.provider.clone());
        let extra = count("totalTokens").saturating_sub(counted);
        Ok(Some(Entry {
            identity: (self.id.clone(), timestamp.timestamp_millis(), model.clone(), [input, output, cache_write, cache_read, extra]),
            cost: usage["cost"]["total"].as_f64().unwrap_or(0.0).to_bits(),
            id: self.keeps_ids.then(|| text_of(&v["id"])).flatten(),
            event: UsageEvent {
                input, // OpenClaw logs input without the cached part
                output,
                cache_read,
                cache_write,
                local: provider.is_some_and(|p| common::is_local_provider(&p)),
                ..UsageEvent::new(PROVIDER, model, timestamp)
            },
        }))
    }
}

fn text_of(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// Epoch milliseconds (as a number) or an RFC 3339 string.
fn timestamp(v: &Value) -> Option<DateTime<Utc>> {
    if let Some(text) = v.as_str() {
        return DateTime::parse_from_rfc3339(text).ok().map(Into::into);
    }
    let in_range = |f: &f64| f.is_finite() && f.abs() < i64::MAX as f64;
    let ms = v.as_i64().or_else(|| v.as_f64().filter(in_range).map(|f| f as i64))?;
    (ms >= 0).then(|| common::from_ms(ms)).flatten()
}

/// The part of the file name before `.jsonl`, for live and archived session files only.
fn session_id(path: &Path) -> Option<String> {
    let (stem, rest) = path.file_name()?.to_str()?.split_once(".jsonl")?;
    (rest.is_empty() || rest.starts_with(".deleted.") || rest.starts_with(".reset.")).then(|| stem.to_string())
}

/// `<root>/agents/*/agent/openclaw-agent.sqlite`. Like ccusage, nothing on that path may be a symlink.
fn agent_databases(root: &Path) -> Vec<PathBuf> {
    let agents = root.join("agents");
    if !agents.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&agents) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|agent| agent.path().join("agent"))
        .filter(|dir| dir.symlink_metadata().is_ok_and(|m| m.is_dir()))
        .map(|dir| dir.join("openclaw-agent.sqlite"))
        .filter(|db| db.symlink_metadata().is_ok_and(|m| m.is_file()))
        .collect();
    found.sort();
    found
}

/// Append the usage events of one agent store; returns how many rows (or the whole store) were unusable.
fn read_database(path: &Path, out: &mut Vec<Entry>) -> usize {
    // The casts make SQLite do the lenient type coercion ccusage does by hand.
    const QUERY: &str = "SELECT CAST(session_id AS TEXT), CAST(event_json AS TEXT), CAST(created_at AS INTEGER) \
        FROM transcript_events ORDER BY session_id, seq";
    let Some(db) = common::open_ro(path) else { return 1 };
    let Ok(mut statement) = db.prepare(QUERY) else { return 1 };
    let Ok(mut rows) = statement.query([]) else { return 1 };
    let mut skipped = 0;
    let mut session: Option<Session> = None;
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => return skipped,
            Err(_) => return skipped + 1,
        };
        let (Ok(Some(id)), Ok(Some(json))) = (row.get::<_, Option<String>>(0), row.get::<_, Option<String>>(1)) else {
            skipped += 1;
            continue;
        };
        let created_at = row.get::<_, Option<i64>>(2).ok().flatten().filter(|ms| *ms >= 0).and_then(common::from_ms);
        // Model changes do not carry over from one session to the next.
        let session = match &mut session {
            Some(session) if session.id == id => session,
            slot => slot.insert(Session::new(id, true)),
        };
        match session.read(&json, created_at) {
            Ok(Some(entry)) => out.push(entry),
            Ok(None) => {}
            Err(()) => skipped += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};
    use crate::usage::UsageEvent;
    use std::path::Path;

    const SCHEMA: &str = "CREATE TABLE transcript_events (session_id TEXT NOT NULL, seq INTEGER NOT NULL, \
        event_json TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, seq))";
    const CREATED_AT: &str = "2026-01-30T06:18:55.279+00:00";

    /// One agent database under `root`; rows are (session, event_json), stored in order.
    fn agent_db(root: &Path, agent: &str, rows: &[(&str, &str)]) {
        let dir = root.join("agents").join(agent).join("agent");
        std::fs::create_dir_all(&dir).unwrap();
        let db = rusqlite::Connection::open(dir.join("openclaw-agent.sqlite")).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        for (seq, (session, json)) in rows.iter().enumerate() {
            db.execute("INSERT INTO transcript_events VALUES (?1, ?2, ?3, 1769753935279)", rusqlite::params![session, seq as i64, json])
                .unwrap();
        }
    }

    fn session_file(root: &Path, name: &str, lines: &[String]) {
        let dir = root.join("agents/main/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), lines.join("\n")).unwrap();
    }

    fn assistant(id: Option<&str>, cost: f64) -> String {
        let id = id.map(|id| format!(r#""id":"{id}","#)).unwrap_or_default();
        format!(
            r#"{{{id}"type":"message","message":{{"role":"assistant","model":"gpt-5.2","usage":{{"input":10,"output":20,"cost":{{"total":{cost}}}}},"timestamp":1769753935279}}}}"#
        )
    }

    fn of<'a>(p: &'a Parsed, model: &str) -> Vec<&'a UsageEvent> {
        p.events.iter().filter(|e| e.model == model).collect()
    }

    fn tokens(e: &UsageEvent) -> (u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write)
    }

    #[test]
    fn model_change_names_the_model_and_a_repeated_line_counts_once() {
        let p = parse(&[fixture("openclaw")]);
        let events = of(&p, "gpt-5.2");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].provider, "openclaw");
        assert_eq!(tokens(events[0]), (1660, 55, 108_928, 12));
        assert_eq!(events[0].timestamp.to_rfc3339(), CREATED_AT);
        assert!(!events[0].local);
    }

    #[test]
    fn model_snapshot_switches_model_and_marks_local_providers() {
        let p = parse(&[fixture("openclaw")]);
        let events = of(&p, "qwen3:8b");
        assert_eq!(events.len(), 1);
        assert_eq!(tokens(events[0]), (10, 2, 0, 0));
        assert!(events[0].local);
        // the message's own timestamp is unusable, so the envelope's is used
        assert_eq!(events[0].timestamp.to_rfc3339(), "2026-01-31T00:00:00+00:00");
    }

    #[test]
    fn the_message_names_its_own_model_and_provider_when_it_has_them() {
        let p = parse(&[fixture("openclaw")]);
        let events = of(&p, "claude-opus-5");
        assert_eq!(events.len(), 1);
        assert_eq!(tokens(events[0]), (7, 3, 0, 0));
        assert!(!events[0].local);
    }

    #[test]
    fn lines_that_differ_only_in_cost_are_separate_requests() {
        assert_eq!(of(&parse(&[fixture("openclaw")]), "glm-5").len(), 2);
    }

    #[test]
    fn archived_session_files_are_read_and_other_files_are_not() {
        let p = parse(&[fixture("openclaw")]);
        assert_eq!(tokens(of(&p, "archived-reset")[0]), (1, 2, 0, 0));
        assert_eq!(tokens(of(&p, "archived-deleted")[0]), (3, 4, 0, 0));
        assert!(of(&p, "never-counted").is_empty());
        assert_eq!(p.events.len(), 7);
    }

    #[test]
    fn undatable_and_malformed_usage_is_counted_and_other_records_are_ignored() {
        // no timestamp, `usage` that is not an object, a line torn inside `usage`
        assert_eq!(parse(&[fixture("openclaw")]).skipped, 3);
    }

    #[test]
    fn events_need_no_shared_dedupe() {
        assert!(parse(&[fixture("openclaw")]).events.iter().all(|e| e.dedupe_key.is_none()));
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn default_roots_cover_the_earlier_names_of_the_tool() {
        let expected: Vec<PathBuf> = ["/h/.openclaw", "/h/.clawdbot", "/h/.moltbot", "/h/.moldbot"].iter().map(PathBuf::from).collect();
        assert_eq!(roots(&Env::fake("/h", &[])), expected);
        assert_eq!(roots(&Env::fake("/h", &[("OPENCLAW_DIR", " , ")])), expected);
    }

    #[test]
    fn openclaw_dir_replaces_every_default_root() {
        assert_eq!(roots(&Env::fake("/h", &[("OPENCLAW_DIR", "/a, /b")])), vec![PathBuf::from("/a"), PathBuf::from("/b")]);
    }

    #[test]
    fn sqlite_events_track_the_model_per_session_and_fall_back_to_created_at() {
        let root = scratch("openclaw-sqlite");
        agent_db(
            &root,
            "main",
            &[
                ("s1", r#"{"id":"e1","type":"model_change","modelId":"deepseek-v4-flash","provider":"deepseek"}"#),
                ("s1", r#"{"id":"e2","type":"message","message":{"role":"assistant","usage":{"input":100,"output":50,"cacheRead":7,"cacheWrite":3}}}"#),
                ("s2", r#"{"id":"e3","type":"message","message":{"role":"assistant","usage":{"input":30,"output":40},"timestamp":"2026-02-02T00:00:00Z"}}"#),
            ],
        );
        let p = parse(&[root]);
        assert_eq!(p.skipped, 0);
        let s1 = of(&p, "deepseek-v4-flash");
        assert_eq!((s1.len(), tokens(s1[0])), (1, (100, 50, 7, 3)));
        assert_eq!(s1[0].timestamp.to_rfc3339(), CREATED_AT);
        let s2 = of(&p, "unknown");
        assert_eq!((s2.len(), tokens(s2[0])), (1, (30, 40, 0, 0)));
        assert_eq!(s2[0].timestamp.to_rfc3339(), "2026-02-02T00:00:00+00:00");
    }

    #[test]
    fn sqlite_wins_over_every_migrated_jsonl_copy() {
        let root = scratch("openclaw-migrated");
        session_file(&root, "session.jsonl", &[assistant(None, 0.5), assistant(None, 0.49)]);
        agent_db(&root, "main", &[("session", &assistant(Some("evt"), 0.51))]);
        assert_eq!(parse(std::slice::from_ref(&root)).events.len(), 1);
        // a session the database does not hold is still read from its file
        session_file(&root, "other.jsonl", &[assistant(None, 0.5)]);
        assert_eq!(parse(&[root]).events.len(), 2);
    }

    #[test]
    fn sqlite_events_with_equal_content_stay_apart_only_when_both_have_ids() {
        let (a, b, bare) = (assistant(Some("e1"), 0.51), assistant(Some("e2"), 0.51), assistant(None, 0.51));
        for (name, rows, expected) in [
            ("ids", [("s", a.as_str()), ("s", b.as_str())], 2),
            ("same-id", [("s", a.as_str()), ("s", a.as_str())], 1),
            ("id-then-bare", [("s", a.as_str()), ("s", bare.as_str())], 1),
            ("bare-then-id", [("s", bare.as_str()), ("s", a.as_str())], 1),
        ] {
            let root = scratch(&format!("openclaw-{name}"));
            agent_db(&root, "main", &rows);
            assert_eq!(parse(&[root]).events.len(), expected, "{name}");
        }
    }

    #[test]
    fn broken_rows_and_foreign_databases_are_counted_without_hiding_the_rest() {
        let root = scratch("openclaw-broken");
        agent_db(&root, "main", &[("s", r#"{"type":"message","message":{"usage":"#), ("s", &assistant(Some("ok"), 0.1))]);
        let foreign = root.join("agents/foreign/agent");
        let junk = root.join("agents/junk/agent");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::create_dir_all(&junk).unwrap();
        rusqlite::Connection::open(foreign.join("openclaw-agent.sqlite")).unwrap().execute_batch("CREATE TABLE unrelated (id TEXT)").unwrap();
        std::fs::write(junk.join("openclaw-agent.sqlite"), "this is not a SQLite database, not even close............").unwrap();
        session_file(&root, "file.jsonl", &[assistant(None, 0.2)]);
        let p = parse(&[root]);
        assert_eq!((p.events.len(), p.skipped), (2, 3));
    }
}
