//! Kilo Code, an OpenCode-family tool: SQLite `kilo.db`, `message` rows whose JSON `data` has
//! `role == "assistant"`. The payload has the shape of OpenCode's v1 message, so the token
//! mapping is the one in `opencode`.

use crate::common::{self, Env};
use crate::opencode::{data_dirs, each_row, event, text};
use crate::usage::{Parsed, UsageEvent};
use serde_json::Value;
use std::path::PathBuf;

pub const PROVIDER: &str = "kilo";

/// KILO_DATA_DIR (comma-separated), else `~/.local/share/kilo`.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    data_dirs(env, "KILO_DATA_DIR").unwrap_or_else(|| env.home_dirs(&[".local/share/kilo"]))
}

/// One event per assistant message. The same message in two data dirs shares a dedupe key, so
/// the shared dedupe keeps the first.
pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for path in roots.iter().map(|root| root.join("kilo.db")).filter(|path| path.is_file()) {
        let Some(db) = common::open_ro(&path) else {
            parsed.skipped += 1;
            continue;
        };
        // A file that is not a database, or one without the message table, fails the scan.
        let broken = each_row(&db, "SELECT id, data FROM message", |row| {
            let (Ok(row_id), Ok(data)) = (row.get::<_, String>(0), row.get::<_, String>(1)) else {
                parsed.skipped += 1;
                return;
            };
            let Ok(data) = serde_json::from_str::<Value>(&data) else {
                parsed.skipped += 1;
                return;
            };
            if data.get("role").and_then(Value::as_str) != Some("assistant") {
                return;
            }
            let created = data.get("time").and_then(|t| t.get("created")).and_then(Value::as_i64);
            match event(PROVIDER, data.get("tokens"), text(&data, "modelID"), text(&data, "providerID"), created) {
                Ok(Some(event)) => {
                    // The id inside the payload survives a copied database; a row id only
                    // identifies the row within its own file.
                    let key = text(&data, "id").map_or_else(|| format!("{}:{row_id}", path.display()), str::to_string);
                    parsed.events.push(UsageEvent { dedupe_key: Some(key), ..event });
                }
                Ok(None) => {}
                Err(()) => parsed.skipped += 1,
            }
        });
        parsed.skipped += broken;
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::scratch;
    use std::path::Path;

    /// A data dir whose `kilo.db` holds the given `(row id, data)` messages.
    fn data_dir(name: &str, rows: &[(&str, &str)]) -> PathBuf {
        let dir = scratch(name);
        let db = rusqlite::Connection::open(dir.join("kilo.db")).unwrap();
        db.execute_batch("CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT)").unwrap();
        for (id, data) in rows {
            db.execute("INSERT INTO message(id, session_id, data) VALUES (?1, 'session-a', ?2)", [id, data]).unwrap();
        }
        dir
    }

    fn counts(e: &UsageEvent) -> (u64, u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)
    }

    #[test]
    fn maps_assistant_messages_and_adds_reasoning_to_output() {
        let msg = r#"{"id":"msg-1","role":"assistant","providerID":"anthropic","modelID":"claude-sonnet-4-20250514","time":{"created":1767312000000},"tokens":{"input":100,"output":50,"reasoning":5,"cache":{"read":10,"write":20}},"cost":0.02,"agent":"build"}"#;
        let p = parse(&[data_dir("kilo-maps", &[("row-1", msg)])]);
        assert_eq!((p.events.len(), p.skipped), (1, 0));
        let e = &p.events[0];
        assert_eq!((e.provider, e.model.as_str(), e.local), ("kilo", "claude-sonnet-4-20250514", false));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-01-02T00:00:00+00:00");
        assert_eq!(counts(e), (100, 55, 10, 20, 5));
        assert_eq!(e.dedupe_key.as_deref(), Some("msg-1"));
    }

    #[test]
    fn records_that_are_not_usage_are_ignored_not_counted() {
        let rows = [
            ("user", r#"{"role":"user","time":{"created":1767312000000},"tokens":{"input":9}}"#),
            ("interrupted", r#"{"role":"assistant","modelID":"gpt-5","time":{"created":1767312000000},"tokens":null}"#),
            ("zero", r#"{"role":"assistant","modelID":"gpt-5","time":{"created":1767312000000},"tokens":{"input":0,"output":0,"cache":{"read":0,"write":0}}}"#),
            ("total-only", r#"{"role":"assistant","modelID":"gpt-5","time":{"created":1767312000000},"tokens":{"total":234}}"#),
            ("no-model", r#"{"role":"assistant","time":{"created":1767312000000},"tokens":{"input":9}}"#),
        ];
        let p = parse(&[data_dir("kilo-ignored", &rows)]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn malformed_rows_and_usage_without_a_creation_time_are_counted() {
        let rows = [
            ("no-time", r#"{"role":"assistant","providerID":"openai","modelID":"gpt-5","tokens":{"input":1,"output":1,"cache":{"read":0,"write":0}}}"#),
            ("bad-time", r#"{"role":"assistant","modelID":"gpt-5","time":{"created":0},"tokens":{"input":1}}"#),
            ("broken", r#"{"role":,"id":"x"}"#),
            ("good", r#"{"role":"assistant","modelID":"gpt-5","time":{"created":1767312000000},"tokens":{"input":100,"output":10,"cache":0}}"#),
        ];
        let p = parse(&[data_dir("kilo-malformed", &rows)]);
        assert_eq!(p.skipped, 3);
        assert_eq!(p.events.iter().map(counts).collect::<Vec<_>>(), [(100, 10, 0, 0, 0)]);
    }

    #[test]
    fn the_embedded_id_dedupes_across_data_dirs_and_the_first_wins() {
        let msg = |input: u64| {
            format!(r#"{{"id":"embedded-msg-1","role":"assistant","providerID":"openai","modelID":"gpt-5","time":{{"created":1767312000000}},"tokens":{{"input":{input},"output":1}}}}"#)
        };
        let dirs = [data_dir("kilo-first", &[("row-1", &msg(10))]), data_dir("kilo-second", &[("row-1", &msg(20))])];
        let events = crate::usage::dedupe(parse(&dirs).events);
        assert_eq!(events.iter().map(|e| e.input).collect::<Vec<_>>(), [10]);
    }

    #[test]
    fn rows_without_an_embedded_id_are_keyed_by_database_and_row() {
        let msg = r#"{"role":"assistant","providerID":"ollama","modelID":"toy","time":{"created":1767312000000},"tokens":{"input":1}}"#;
        let dirs = [data_dir("kilo-rowid-a", &[("row-1", msg)]), data_dir("kilo-rowid-b", &[("row-1", msg)])];
        let p = parse(&dirs);
        assert_eq!(p.events[0].dedupe_key, Some(format!("{}:row-1", dirs[0].join("kilo.db").display())));
        assert_eq!(crate::usage::dedupe(p.events).len(), 2);
    }

    #[test]
    fn local_runtime_providers_are_flagged_local() {
        let msg = r#"{"role":"assistant","providerID":"ollama","modelID":"toy","time":{"created":1767312000000},"tokens":{"input":1}}"#;
        assert!(parse(&[data_dir("kilo-local", &[("row-1", msg)])]).events[0].local);
    }

    #[test]
    fn a_database_without_a_message_table_is_counted_and_others_still_load() {
        let broken = scratch("kilo-wrong-schema");
        rusqlite::Connection::open(broken.join("kilo.db")).unwrap().execute_batch("CREATE TABLE other(id TEXT)").unwrap();
        let junk = scratch("kilo-junk");
        std::fs::write(junk.join("kilo.db"), "this is not sqlite at all, not even close........").unwrap();
        let msg = r#"{"id":"msg-1","role":"assistant","modelID":"gpt-5","time":{"created":1767312000000},"tokens":{"input":100,"output":50}}"#;
        let p = parse(&[broken, junk, data_dir("kilo-healthy", &[("row-1", msg)])]);
        assert_eq!((p.events.len(), p.skipped), (1, 2));
    }

    #[test]
    fn missing_directory_or_database_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here"), scratch("kilo-empty")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_default_to_the_home_data_dir_and_the_env_overrides_them() {
        let at = |vars: &[(&str, &str)]| roots(&Env::fake("/h", vars));
        assert_eq!(at(&[]), [Path::new("/h/.local/share/kilo")]);
        assert_eq!(at(&[("KILO_DATA_DIR", " , ")]), [Path::new("/h/.local/share/kilo")]);
        assert_eq!(at(&[("KILO_DATA_DIR", "~/custom, /b")]), [Path::new("/h/custom"), Path::new("/b")]);
        // Kilo does not follow XDG_DATA_HOME.
        assert_eq!(at(&[("XDG_DATA_HOME", "/xdg")]), [Path::new("/h/.local/share/kilo")]);
    }
}
