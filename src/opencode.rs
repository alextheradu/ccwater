//! OpenCode: SQLite `opencode.db` (the v1 `message` table and the v2 `session_message` table)
//! plus legacy `storage/message/**/*.json` files, one event per assistant message.

use crate::common::{self, Db, Env};
use crate::usage::{Parsed, UsageEvent};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "opencode";

/// OPENCODE_DATA_DIR (comma-separated), else `${XDG_DATA_HOME:-~/.local/share}/opencode`.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    data_dirs(env, "OPENCODE_DATA_DIR").unwrap_or_else(|| {
        let xdg = env.var("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
        let data_home = xdg.or_else(|| env.home.as_ref().map(|h| h.join(".local/share")));
        data_home.map(|d| d.join("opencode")).into_iter().collect()
    })
}

/// A comma-separated directory override with `~` expanded and repeats dropped. None when the
/// variable is unset or names nothing.
pub(crate) fn data_dirs(env: &Env, name: &str) -> Option<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for dir in env.list(name)? {
        let dir = match (dir.strip_prefix("~"), &env.home) {
            (Ok(rest), Some(home)) => home.join(rest),
            _ => dir,
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    (!dirs.is_empty()).then_some(dirs)
}

/// Database rows first, then legacy JSON files the database did not already provide.
pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut c = Collector::default();
    for root in roots {
        if let Some(path) = db_path(root) {
            // Preparing any statement reads the schema, which is where a non-database file fails.
            match common::open_ro(&path).filter(|db| db.prepare("SELECT 1 FROM sqlite_master").is_ok()) {
                Some(db) => c.database(&db),
                None => c.parsed.skipped += 1,
            }
        }
        let is_json = |p: &Path| p.extension().is_some_and(|e| e == "json");
        for file in common::files(&[root.join("storage").join("message")], is_json) {
            // Legacy layout is `<sessionID>/<messageID>.json`: a claimed name is a row we have.
            if file.file_stem().and_then(|s| s.to_str()).is_some_and(|stem| c.claimed.contains(stem)) {
                continue;
            }
            match std::fs::read(&file).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) {
                Some(data) => c.message(None, &data),
                None => c.parsed.skipped += 1,
            }
        }
    }
    // Compactions go last so that a message row with the same id wins.
    for (id, event) in std::mem::take(&mut c.compactions) {
        c.push(&id, event);
    }
    c.parsed
}

/// `opencode.db`, else the first channel database (`opencode-<channel>.db`) by name.
fn db_path(root: &Path) -> Option<PathBuf> {
    let main = root.join("opencode.db");
    if main.is_file() {
        return Some(main);
    }
    let is_channel_db = |name: &str| {
        let channel = name.strip_prefix("opencode-").and_then(|n| n.strip_suffix(".db"));
        channel.is_some_and(|c| c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
    };
    let entries = std::fs::read_dir(root).ok()?.filter_map(Result::ok).map(|e| e.path());
    entries.filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(is_channel_db)).min()
}

#[derive(Default)]
struct Collector {
    parsed: Parsed,
    claimed: HashSet<String>,
    compactions: Vec<(String, UsageEvent)>,
}

impl Collector {
    /// The first event per message id wins, across tables, files and roots. Events without an
    /// id cannot be told apart, so they are all kept.
    fn push(&mut self, id: &str, event: UsageEvent) {
        if id.is_empty() {
            self.parsed.events.push(event);
        } else if self.claimed.insert(id.to_string()) {
            self.parsed.events.push(UsageEvent { dedupe_key: Some(id.to_string()), ..event });
        }
    }

    fn database(&mut self, db: &Db) {
        // shortcut: the token counters on `session` / `session_v2` are not read, so usage of
        // messages that a revert deleted is lost. ccusage recovers it only in its per-session
        // report, because the counters carry no per-message time; upgrade if ccwater grows a
        // per-session view.
        if let Some(columns) = columns(db, "message") {
            let broken = match has(&columns, &["id", "data"]) {
                true => each_row(db, "SELECT id, data FROM message", |row| self.message_row(row)),
                false => 1,
            };
            self.parsed.skipped += broken;
        }
        if let Some(columns) = columns(db, "session_message") {
            let broken = match has(&columns, &["id", "session_id", "type", "data"]) {
                true => self.session_messages(db, &columns),
                false => 1,
            };
            self.parsed.skipped += broken;
        }
    }

    fn message_row(&mut self, row: &rusqlite::Row) {
        let (Ok(id), Ok(data)) = (row.get::<_, String>(0), row.get::<_, String>(1)) else {
            self.parsed.skipped += 1;
            return;
        };
        match serde_json::from_str::<Value>(&data) {
            Ok(data) => self.message(Some(&id), &data),
            Err(_) => self.parsed.skipped += 1,
        }
    }

    /// A v1 `message` payload: a database row (the row id is its identity) or a legacy file.
    fn message(&mut self, row_id: Option<&str>, data: &Value) {
        let id = row_id.or_else(|| text(data, "id")).unwrap_or_default();
        let Some(provider) = text(data, "providerID") else { return };
        let created = data.get("time").and_then(|t| t.get("created")).and_then(Value::as_i64);
        match event(PROVIDER, data.get("tokens"), text(data, "modelID"), Some(provider), created) {
            Ok(Some(event)) => self.push(id, event),
            Ok(None) => {}
            Err(()) => self.parsed.skipped += 1,
        }
    }

    /// The v2 `session_message` table. Returns 1 when the scan broke off on a SQLite error.
    fn session_messages(&mut self, db: &Db, columns: &HashSet<String>) -> usize {
        let or_null = |name: &'static str| if columns.contains(name) { name } else { "NULL" };
        let sql = format!(
            "SELECT id, session_id, type, data, {}, {} FROM session_message",
            or_null("time_created"),
            or_null("seq")
        );
        let forks = fork_cutoffs(db);
        let mut parts = db.prepare("SELECT data FROM session_part WHERE message_id = ?1 ORDER BY ordinal").ok();
        each_row(db, &sql, |row| {
            let (Ok(id), Ok(session), Ok(kind)) = (row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2)) else {
                self.parsed.skipped += 1;
                return;
            };
            if kind != "assistant" && kind != "compaction" {
                return;
            }
            // A fork copies its parent's rows with new ids but the same `seq`: rows at or below
            // the last copied `seq` are the parent's usage, already counted there.
            let seq = row.get::<_, Option<i64>>(5).ok().flatten();
            if seq.zip(forks.get(&session)).is_some_and(|(seq, cutoff)| seq <= *cutoff) {
                return;
            }
            let Some(data) = row.get::<_, String>(3).ok().and_then(|d| serde_json::from_str::<Value>(&d).ok()) else {
                self.parsed.skipped += 1;
                return;
            };
            // A failed compaction can record usage without a model.
            if kind == "compaction" && text(&data, "status") != Some("completed") {
                return;
            }
            let model = data.get("model");
            let Some(provider) = model.and_then(|m| text(m, "providerID")).or_else(|| text(&data, "providerID")) else {
                return;
            };
            // `claude-agent` runs Claude Code, which writes its own transcript, and ccwater's
            // claude module counts that. The link is in `content[]`, or in the message's parts
            // on newer versions that leave `content` empty.
            // shortcut: a linked row is dropped without confirming that the Claude Code
            // transcript it names exists and holds the session (ccusage checks the Claude
            // source first), so usage is lost when that transcript is gone; upgrade once this
            // module can ask the claude module which sessions it counted.
            if provider == "claude-agent" && (content_links_session(&data) || parts_link_session(&mut parts, &id)) {
                return;
            }
            let model = model.and_then(|m| text(m, "id").or_else(|| text(m, "modelID"))).or_else(|| text(&data, "modelID"));
            let created = data.get("time").and_then(|t| t.get("created")).and_then(Value::as_i64);
            let created = created.or_else(|| row.get::<_, Option<i64>>(4).ok().flatten());
            match event(PROVIDER, data.get("tokens"), model, Some(provider), created) {
                Ok(Some(event)) if kind == "compaction" => self.compactions.push((id, event)),
                Ok(Some(event)) => self.push(&id, event),
                Ok(None) => {}
                Err(()) => self.parsed.skipped += 1,
            }
        })
    }
}

/// One OpenCode-family message payload as a usage event. Ok(None) = not a usage record,
/// Err = usage without a valid creation time (epoch milliseconds).
pub(crate) fn event(
    provider: &'static str,
    tokens: Option<&Value>,
    model: Option<&str>,
    provider_id: Option<&str>,
    created_ms: Option<i64>,
) -> Result<Option<UsageEvent>, ()> {
    // `tokens: null` is an interrupted step: nothing was reported, so nothing is counted.
    let Some(tokens) = tokens.filter(|t| t.is_object()) else { return Ok(None) };
    let count = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    let cache = tokens.get("cache");
    let reasoning = count(tokens.get("reasoning"));
    let input = count(tokens.get("input")); // the tool already subtracted cached tokens
    let output = count(tokens.get("output")).saturating_add(reasoning); // logged outside `output`
    let cache_read = count(cache.and_then(|c| c.get("read")));
    let cache_write = count(cache.and_then(|c| c.get("write")));
    // shortcut: tokens that appear only in `tokens.total`, with no input/output split, are not
    // counted because no bucket fits them (ccusage adds them to totalTokens only); upgrade if
    // such records show up in real logs.
    if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
        return Ok(None);
    }
    let Some(model) = model else { return Ok(None) };
    let timestamp = created_ms.filter(|ms| *ms > 0).and_then(common::from_ms).ok_or(())?;
    Ok(Some(UsageEvent {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        local: provider_id.is_some_and(is_local),
        ..UsageEvent::new(provider, model, timestamp)
    }))
}

/// Whether a provider id names a runtime that runs the model on the user's own machine.
fn is_local(provider_id: &str) -> bool {
    // shortcut: matched on the provider id alone, so a local runtime configured under another
    // id counts as datacenter use and a remote server registered as "ollama" counts as local;
    // upgrade by reading the provider's base URL from the tool's config.
    const LOCAL: [&str; 10] =
        ["ollama", "lmstudio", "lm-studio", "llama.cpp", "llamacpp", "llama-cpp", "mlx", "jan", "localai", "local"];
    LOCAL.contains(&provider_id.to_ascii_lowercase().as_str())
}

/// A trimmed, non-empty string field.
pub(crate) fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Run `sql` and hand each row to `f`. Returns 1 when the scan broke off on a SQLite error.
pub(crate) fn each_row(db: &Db, sql: &str, mut f: impl FnMut(&rusqlite::Row)) -> usize {
    let Ok(mut statement) = db.prepare(sql) else { return 1 };
    let Ok(mut rows) = statement.query([]) else { return 1 };
    loop {
        match rows.next() {
            Ok(Some(row)) => f(row),
            Ok(None) => return 0,
            Err(_) => return 1,
        }
    }
}

/// Column names of a table, None when the table does not exist.
fn columns(db: &Db, table: &str) -> Option<HashSet<String>> {
    let statement = db.prepare(&format!("SELECT * FROM {table} LIMIT 0")).ok()?;
    Some(statement.column_names().into_iter().map(str::to_string).collect())
}

fn has(columns: &HashSet<String>, names: &[&str]) -> bool {
    names.iter().all(|name| columns.contains(*name))
}

/// Fork session id -> the highest `seq` it copied from its parent. Forks whose boundary does
/// not resolve are left out, which keeps all of their rows.
fn fork_cutoffs(db: &Db) -> HashMap<String, i64> {
    let mut forks = Vec::new();
    let sql = "SELECT id, fork_session_id, fork_boundary FROM session_v2 \
               WHERE fork_session_id IS NOT NULL AND fork_boundary IS NOT NULL";
    // Older databases have no `session_v2` or no fork columns: then there are no forks.
    each_row(db, sql, |row| {
        if let (Ok(id), Ok(parent), Ok(boundary)) = (row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, String>(2)) {
            forks.push((id, parent, boundary));
        }
    });
    let resolved = forks.into_iter().filter(|(id, parent, _)| !id.is_empty() && !parent.is_empty());
    resolved.filter_map(|(id, parent, boundary)| Some((id, fork_cutoff(db, &parent, &boundary)?))).collect()
}

fn fork_cutoff(db: &Db, parent: &str, boundary: &str) -> Option<i64> {
    let boundary: Value = serde_json::from_str(boundary).ok()?;
    let kind = boundary.get("type")?.as_str()?;
    let message = boundary.get("messageID")?.as_str()?;
    let seq = |r: &rusqlite::Row| r.get::<_, Option<i64>>(0);
    // The boundary names a row of the parent, so it is resolved there.
    let at = "SELECT seq FROM session_message WHERE session_id = ?1 AND id = ?2 LIMIT 1";
    let boundary_seq = db.query_row(at, [parent, message], seq).ok()??;
    match kind {
        "through" => Some(boundary_seq),
        // `seq` can be sparse: the last copied row is the parent's last one before the boundary.
        "before" => {
            let before = "SELECT MAX(seq) FROM session_message WHERE session_id = ?1 AND seq < ?2";
            db.query_row(before, rusqlite::params![parent, boundary_seq], seq).ok()?
        }
        _ => None,
    }
}

/// Whether a message part records the Claude Code session it ran in.
fn links_session(part: &Value) -> bool {
    part.get("native").is_some_and(|native| text(native, "sessionID").is_some())
}

fn content_links_session(data: &Value) -> bool {
    data.get("content").and_then(Value::as_array).is_some_and(|parts| parts.iter().any(links_session))
}

fn parts_link_session(parts: &mut Option<rusqlite::Statement>, message_id: &str) -> bool {
    let Some(Ok(mut rows)) = parts.as_mut().map(|statement| statement.query([message_id])) else { return false };
    while let Ok(Some(row)) = rows.next() {
        let part = row.get::<_, String>(0).ok().and_then(|d| serde_json::from_str::<Value>(&d).ok());
        if part.is_some_and(|part| links_session(&part)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};
    use std::path::Path;

    const V1: &str = "CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);";
    const V2: &str = "CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
        CREATE TABLE session_v2(id TEXT PRIMARY KEY, fork_session_id TEXT, fork_boundary TEXT);
        CREATE TABLE session_part(message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY (message_id, ordinal));";

    fn db(dir: &Path, name: &str, sql: &str) {
        rusqlite::Connection::open(dir.join(name)).unwrap().execute_batch(sql).unwrap();
    }

    fn v1(id: &str, data: &str) -> String {
        format!("INSERT INTO message(id, session_id, time_created, data) VALUES ('{id}', 's', 1767312000000, '{data}');")
    }

    fn v2(id: &str, session: &str, kind: &str, seq: i64, data: &str) -> String {
        format!("INSERT INTO session_message(id, session_id, type, seq, time_created, data) VALUES ('{id}', '{session}', '{kind}', {seq}, 1767312000000, '{data}');")
    }

    /// A v1 payload with `input` tokens and nothing else.
    fn v1_usage(input: u64) -> String {
        format!(r#"{{"modelID":"m","providerID":"openai","time":{{"created":1767312000000}},"tokens":{{"input":{input}}}}}"#)
    }

    /// A v2 payload with `input` tokens and nothing else.
    fn usage(provider: &str, input: u64, extra: &str) -> String {
        format!(r#"{{"model":{{"id":"m","providerID":"{provider}"}},"tokens":{{"input":{input}}}{extra}}}"#)
    }

    fn keys(p: &Parsed) -> Vec<&str> {
        let mut keys: Vec<_> = p.events.iter().filter_map(|e| e.dedupe_key.as_deref()).collect();
        keys.sort();
        keys
    }

    fn find<'a>(p: &'a Parsed, key: &str) -> &'a UsageEvent {
        p.events.iter().find(|e| e.dedupe_key.as_deref() == Some(key)).unwrap()
    }

    fn counts(e: &UsageEvent) -> (u64, u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)
    }

    #[test]
    fn legacy_json_maps_tokens_and_adds_reasoning_to_output() {
        let p = parse(&[fixture("opencode")]);
        let e = find(&p, "msg_cloud");
        assert_eq!((e.provider, e.model.as_str(), e.local), ("opencode", "claude-sonnet-4-5", false));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-02T00:00:00+00:00");
        assert_eq!(counts(e), (10, 25, 100, 7, 5));
    }

    #[test]
    fn local_runtime_providers_are_flagged_local() {
        let p = parse(&[fixture("opencode")]);
        assert!(find(&p, "msg_local").local);
        assert!(is_local("LMStudio") && is_local("llama.cpp"));
        assert!(!is_local("ollama-cloud") && !is_local("anthropic"));
    }

    #[test]
    fn null_tokens_zero_tokens_and_user_messages_are_ignored_not_counted() {
        let p = parse(&[fixture("opencode")]);
        assert_eq!(keys(&p), ["msg_cloud", "msg_local", "msg_odd_cache"]);
        assert_eq!(counts(find(&p, "msg_odd_cache")), (100, 10, 0, 0, 0));
    }

    #[test]
    fn broken_json_and_usage_without_a_creation_time_are_counted() {
        assert_eq!(parse(&[fixture("opencode")]).skipped, 2);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_default_to_the_xdg_data_dir() {
        let at = |vars: &[(&str, &str)]| roots(&Env::fake("/h", vars));
        assert_eq!(at(&[]), [PathBuf::from("/h/.local/share/opencode")]);
        assert_eq!(at(&[("XDG_DATA_HOME", "/xdg")]), [PathBuf::from("/xdg/opencode")]);
        assert_eq!(at(&[("XDG_DATA_HOME", "relative")]), [PathBuf::from("/h/.local/share/opencode")]);
    }

    #[test]
    fn data_dir_env_overrides_defaults_expands_tilde_and_drops_repeats() {
        let at = |v: &str| roots(&Env::fake("/h", &[("OPENCODE_DATA_DIR", v), ("XDG_DATA_HOME", "/xdg")]));
        assert_eq!(at(" /a, ~/b, /a "), [PathBuf::from("/a"), PathBuf::from("/h/b")]);
        assert_eq!(at(" , "), [PathBuf::from("/xdg/opencode")]);
    }

    #[test]
    fn v1_message_rows_use_the_row_id_and_payload_time() {
        let dir = scratch("opencode-v1");
        let good = r#"{"role":"assistant","modelID":"gpt-5","providerID":"openai","time":{"created":1767312000123},"tokens":{"input":8,"output":2,"reasoning":1,"cache":{"read":50,"write":0}}}"#;
        let interrupted = r#"{"role":"assistant","modelID":"gpt-5","providerID":"openai","time":{"created":1767312000123},"tokens":null}"#;
        let no_time = r#"{"role":"assistant","modelID":"gpt-5","providerID":"openai","tokens":{"input":8}}"#;
        let sql = [v1("row_1", good), v1("row_2", interrupted), v1("row_3", "{oops"), v1("row_4", no_time)].concat();
        db(&dir, "opencode.db", &format!("{V1}{sql} INSERT INTO message(id, data) VALUES ('row_5', NULL);"));
        let p = parse(&[dir]);
        assert_eq!(keys(&p), ["row_1"]);
        let e = find(&p, "row_1");
        assert_eq!(counts(e), (8, 3, 50, 0, 1));
        assert_eq!(e.timestamp.timestamp_millis(), 1_767_312_000_123);
        assert_eq!(p.skipped, 3); // broken JSON, no creation time, NULL data
    }

    #[test]
    fn legacy_json_is_deduplicated_behind_database_rows() {
        let dir = scratch("opencode-dedupe");
        let msg = |id: &str, input: u64| {
            format!(r#"{{"id":"{id}","modelID":"gpt-5","providerID":"openai","time":{{"created":1767312000000}},"tokens":{{"input":{input}}}}}"#)
        };
        db(&dir, "opencode.db", &format!("{V1}{}{}", v1("msg_1", &msg("ignored", 1)), v1("msg_2", &msg("ignored", 2))));
        let json = dir.join("storage/message/s");
        std::fs::create_dir_all(&json).unwrap();
        std::fs::write(json.join("msg_1.json"), msg("other", 10)).unwrap(); // file name already claimed
        std::fs::write(json.join("renamed.json"), msg("msg_2", 20)).unwrap(); // embedded id already claimed
        std::fs::write(json.join("msg_3.json"), msg("msg_3", 30)).unwrap();
        let p = parse(&[dir]);
        assert_eq!(keys(&p), ["msg_1", "msg_2", "msg_3"]);
        assert_eq!(p.events.iter().map(|e| e.input).sum::<u64>(), 1 + 2 + 30);
    }

    #[test]
    fn v2_rows_read_the_model_object_and_fall_back_to_the_time_column() {
        let dir = scratch("opencode-v2");
        let a = r#"{"model":{"id":"gpt-5","providerID":"openai"},"time":{"created":1767312999000},"tokens":{"input":7,"output":3,"reasoning":2,"cache":{"read":40,"write":4}}}"#;
        let b = r#"{"modelID":"toy","providerID":"lmstudio","tokens":{"input":1,"output":1}}"#;
        let sql = [
            v2("a", "s", "assistant", 1, a),
            v2("b", "s", "assistant", 2, b),
            v2("c", "s", "user", 3, &usage("openai", 500, "")),
            v2("d", "s", "compaction", 4, &usage("openai", 60, r#","status":"completed""#)),
            v2("e", "s", "compaction", 5, &usage("openai", 70, r#","status":"failed""#)),
            v2("f", "s", "assistant", 6, r#"{"model":{"id":"gpt-5","providerID":"openai"},"tokens":null}"#),
            v2("g", "s", "assistant", 7, "[oops"),
        ];
        db(&dir, "opencode.db", &format!("{V2}{}", sql.concat()));
        let p = parse(&[dir]);
        assert_eq!(keys(&p), ["a", "b", "d"]);
        let a = find(&p, "a");
        assert_eq!((a.model.as_str(), counts(a)), ("gpt-5", (7, 5, 40, 4, 2)));
        assert_eq!(a.timestamp.timestamp_millis(), 1_767_312_999_000);
        let b = find(&p, "b");
        assert_eq!((b.model.as_str(), b.local, b.timestamp.timestamp_millis()), ("toy", true, 1_767_312_000_000));
        assert_eq!(p.skipped, 1);
    }

    #[test]
    fn a_message_row_wins_over_a_compaction_with_the_same_id() {
        let dir = scratch("opencode-compaction");
        let sql = v2("x", "s", "compaction", 1, &usage("openai", 60, r#","status":"completed""#));
        db(&dir, "opencode.db", &format!("{V1}{V2}{sql}{}", v1("x", &v1_usage(5))));
        let p = parse(&[dir]);
        assert_eq!(p.events.iter().map(|e| e.input).collect::<Vec<_>>(), [5]);
    }

    #[test]
    fn fork_rows_at_or_below_the_boundary_are_inherited_history() {
        let dir = scratch("opencode-fork");
        let row = |id: &str, session: &str, seq: i64, input: u64| v2(id, session, "assistant", seq, &usage("openai", input, ""));
        let sql = [
            row("p1", "parent", 1, 1),
            row("p3", "parent", 3, 2),
            row("p5", "parent", 5, 4),
            // "through" p3: copies of seq 1 and 3 are inherited, seq 4 is the fork's own.
            row("t1", "through", 1, 1),
            row("t3", "through", 3, 2),
            row("t4", "through", 4, 8),
            // "before" p5: the last parent row before it is seq 3.
            row("b3", "before", 3, 2),
            row("b4", "before", 4, 16),
            // A boundary that does not resolve keeps every row.
            row("u1", "unresolved", 1, 32),
        ];
        let forks = r#"INSERT INTO session_v2 VALUES
            ('through', 'parent', '{"type":"through","messageID":"p3"}'),
            ('before', 'parent', '{"type":"before","messageID":"p5"}'),
            ('unresolved', 'parent', '{"type":"through","messageID":"gone"}');"#;
        db(&dir, "opencode.db", &format!("{V2}{}{forks}", sql.concat()));
        let p = parse(&[dir]);
        assert_eq!(keys(&p), ["b4", "p1", "p3", "p5", "t4", "u1"]);
        assert_eq!(p.skipped, 0);
    }

    #[test]
    fn claude_agent_rows_linked_to_a_claude_code_session_are_left_to_claude() {
        let dir = scratch("opencode-claude-agent");
        let linked = usage("claude-agent", 100, r#","content":[{"type":"text"},{"type":"tool","native":{"sessionID":"cc-1","messageID":"m"}}]"#);
        let sql = [
            v2("in_content", "s", "assistant", 1, &linked),
            v2("in_parts", "s", "assistant", 2, &usage("claude-agent", 200, r#","content":[]"#)),
            v2("unlinked", "s", "assistant", 3, &usage("claude-agent", 4, "")),
            v2("blank_link", "s", "assistant", 4, &usage("claude-agent", 8, "")),
            v2("other_provider", "s", "assistant", 5, &usage("openai", 16, r#","content":[{"native":{"sessionID":"x"}}]"#)),
        ];
        let parts = r#"INSERT INTO session_part VALUES
            ('in_parts', 's', 0, 'text', '{"type":"text"}'),
            ('in_parts', 's', 1, 'tool', '{"type":"tool","native":{"sessionID":"cc-2"}}'),
            ('blank_link', 's', 0, 'text', '{"type":"text","native":{"sessionID":" "}}');"#;
        db(&dir, "opencode.db", &format!("{V2}{}{parts}", sql.concat()));
        let p = parse(&[dir]);
        assert_eq!(keys(&p), ["blank_link", "other_provider", "unlinked"]);
        assert_eq!(p.skipped, 0);
    }

    #[test]
    fn a_channel_database_is_read_only_when_opencode_db_is_absent() {
        let dir = scratch("opencode-channel");
        let row = |id: &str| format!("{V1}{}", v1(id, &v1_usage(1)));
        db(&dir, "opencode-dev.db", &row("dev"));
        db(&dir, "opencode-zzz.db", &row("zzz"));
        db(&dir, "opencode-bad name.db", &row("bad"));
        assert_eq!(keys(&parse(&[dir.clone()])), ["dev"]);
        db(&dir, "opencode.db", &row("main"));
        assert_eq!(keys(&parse(&[dir])), ["main"]);
    }

    #[test]
    fn an_unreadable_database_is_counted_and_legacy_json_still_loads() {
        let dir = scratch("opencode-junk");
        std::fs::write(dir.join("opencode.db"), "this is not sqlite at all, not even close........").unwrap();
        let json = dir.join("storage/message/s");
        std::fs::create_dir_all(&json).unwrap();
        std::fs::copy(fixture("opencode/storage/message/ses_a/msg_cloud.json"), json.join("msg_cloud.json")).unwrap();
        let p = parse(&[dir]);
        assert_eq!((keys(&p), p.skipped), (vec!["msg_cloud"], 1));
    }
}
