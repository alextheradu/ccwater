//! Goose: one row per session in the `sessions` table of `sessions.db`. Goose keeps running
//! totals per session only, with no cache or reasoning split, so one event is one session.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "goose";

// The casts make SQLite do the lenient type coercion ccusage does by hand.
const QUERY: &str = "SELECT CAST(id AS TEXT), CAST(model_config_json AS TEXT), CAST(provider_name AS TEXT), \
    CAST(created_at AS TEXT), CAST(input_tokens AS INTEGER), CAST(output_tokens AS INTEGER), \
    CAST(accumulated_input_tokens AS INTEGER), CAST(accumulated_output_tokens AS INTEGER) \
    FROM sessions WHERE model_config_json IS NOT NULL AND TRIM(model_config_json) != ''";

/// Database files. GOOSE_PATH_ROOT is one directory, never a list: a comma belongs to the path.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let dirs = match env.var("GOOSE_PATH_ROOT") {
        Some(root) => vec![PathBuf::from(root).join("data/sessions")],
        None => env.home_dirs(&[
            ".local/share/goose/sessions",
            "Library/Application Support/goose/sessions",
            ".local/share/Block/goose/sessions",
        ]),
    };
    dirs.into_iter().map(|dir| dir.join("sessions.db")).collect()
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let mut seen = HashSet::new();
    for path in roots {
        // The default locations can be links to one database, and rows carry nothing to tell
        // two copies apart, so each real file is read once.
        let Ok(path) = path.canonicalize() else { continue };
        if path.is_file() && seen.insert(path.clone()) && read_database(&path, &mut parsed).is_none() {
            parsed.skipped += 1;
        }
    }
    parsed
}

/// None when the database cannot be read as a whole; unusable rows are counted one by one.
fn read_database(path: &Path, parsed: &mut Parsed) -> Option<()> {
    let db = common::open_ro(path)?;
    let mut statement = db.prepare(QUERY).ok()?;
    let mut rows = statement.query([]).ok()?;
    while let Some(row) = rows.next().ok()? {
        match event(row) {
            Ok(Some(event)) => parsed.events.push(event),
            Ok(None) => {}
            Err(()) => parsed.skipped += 1,
        }
    }
    Some(())
}

/// Ok(None) = a session that used no tokens, Err = usage we cannot attribute or date.
fn event(row: &rusqlite::Row) -> Result<Option<UsageEvent>, ()> {
    let text = |i: usize| row.get::<_, Option<String>>(i).ok().flatten();
    let count = |i: usize| row.get::<_, Option<i64>>(i).ok().flatten().filter(|n| *n > 0).map(|n| n as u64);
    // The accumulated counters cover the whole session; the plain ones only its last turn.
    let input = count(6).or_else(|| count(4)).unwrap_or(0);
    let output = count(7).or_else(|| count(5)).unwrap_or(0);
    // shortcut: a session with only a total and no input/output split is dropped (ccusage keeps
    // the total as untyped extra tokens); upgrade if UsageEvent gains an untyped counter.
    if input == 0 && output == 0 {
        return Ok(None);
    }
    text(0).ok_or(())?; // ccusage rejects usage without a session id
    let config: serde_json::Value = serde_json::from_str(&text(1).ok_or(())?).map_err(drop)?;
    let model = config["model_name"].as_str().map(str::trim).filter(|m| !m.is_empty()).ok_or(())?;
    let timestamp = text(3).and_then(|raw| timestamp(&raw)).ok_or(())?;
    Ok(Some(UsageEvent {
        input, // Goose does not log cached tokens apart, so this may include them
        output,
        local: text(2).is_some_and(|provider| common::is_local_provider(&provider)),
        ..UsageEvent::new(PROVIDER, model, timestamp)
    }))
}

/// Epoch seconds or milliseconds, RFC 3339, or SQLite's `YYYY-MM-DD HH:MM:SS` (UTC), date alone included.
fn timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if let Ok(n) = raw.parse::<i64>() {
        // Same boundary as ccusage: anything below 10^10 is seconds.
        return if n <= 0 { None } else if n < 10_000_000_000 { common::from_secs(n) } else { common::from_ms(n) };
    }
    let naive = |format: &str| NaiveDateTime::parse_from_str(raw, format).ok();
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(Into::into)
        .or_else(|| naive("%Y-%m-%d %H:%M:%S").or_else(|| naive("%Y-%m-%dT%H:%M:%S")).map(|t| t.and_utc()))
        .or_else(|| NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0).map(|t| t.and_utc()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::scratch;
    use crate::usage::UsageEvent;
    use std::path::Path;

    const SCHEMA: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, model_config_json TEXT, provider_name TEXT, \
        created_at TEXT, total_tokens INTEGER, input_tokens INTEGER, output_tokens INTEGER, \
        accumulated_total_tokens INTEGER, accumulated_input_tokens INTEGER, accumulated_output_tokens INTEGER)";
    const GPT: &str = r#"{"model_name":"gpt-5"}"#;

    /// A sessions.db in a fresh directory, filled by `inserts` (SQL).
    fn db(name: &str, inserts: &str) -> PathBuf {
        let path = scratch(name).join("sessions.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(inserts).unwrap();
        path
    }

    fn of<'a>(p: &'a Parsed, model: &str) -> &'a UsageEvent {
        p.events.iter().find(|e| e.model == model).unwrap()
    }

    #[test]
    fn accumulated_counters_win_over_the_last_turn_counters() {
        let path = db(
            "goose-accumulated",
            r#"INSERT INTO sessions VALUES ('a', '{"model_name":" claude-sonnet-4 "}', 'anthropic', '2026-05-01 01:02:03', 15, 10, 5, 180, 100, 50);
               INSERT INTO sessions VALUES ('b', '{"model_name":"gpt-5"}', NULL, '2026-05-01 01:02:03', 15, 10, 5, NULL, 0, NULL);"#,
        );
        let p = parse(&[path]);
        assert_eq!((p.events.len(), p.skipped), (2, 0));
        let a = of(&p, "claude-sonnet-4");
        assert_eq!(a.provider, "goose");
        assert_eq!((a.input, a.output, a.cache_read, a.cache_write, a.reasoning), (100, 50, 0, 0, 0));
        assert_eq!(a.timestamp.to_rfc3339(), "2026-05-01T01:02:03+00:00");
        assert!(a.dedupe_key.is_none() && !a.local);
        let b = of(&p, "gpt-5");
        assert_eq!((b.input, b.output), (10, 5));
    }

    #[test]
    fn created_at_is_read_in_every_form_goose_has_written() {
        let path = db(
            "goose-times",
            r#"INSERT INTO sessions VALUES ('a', '{"model_name":"secs"}', NULL, '1767312000', 2, 1, 1, 2, 1, 1);
               INSERT INTO sessions VALUES ('b', '{"model_name":"millis"}', NULL, 1767312000123, 2, 1, 1, 2, 1, 1);
               INSERT INTO sessions VALUES ('c', '{"model_name":"rfc"}', NULL, '2026-01-02T00:00:00.500+02:00', 2, 1, 1, 2, 1, 1);
               INSERT INTO sessions VALUES ('d', '{"model_name":"t"}', NULL, '2026-01-02T03:04:05', 2, 1, 1, 2, 1, 1);
               INSERT INTO sessions VALUES ('e', '{"model_name":"day"}', NULL, ' 2026-01-02 ', 2, 1, 1, 2, 1, 1);"#,
        );
        let p = parse(&[path]);
        assert_eq!(p.skipped, 0);
        let at = |model: &str| of(&p, model).timestamp.to_rfc3339();
        assert_eq!(at("secs"), "2026-01-02T00:00:00+00:00");
        assert_eq!(at("millis"), "2026-01-02T00:00:00.123+00:00");
        assert_eq!(at("rfc"), "2026-01-01T22:00:00.500+00:00");
        assert_eq!(at("t"), "2026-01-02T03:04:05+00:00");
        assert_eq!(at("day"), "2026-01-02T00:00:00+00:00");
    }

    #[test]
    fn local_providers_are_marked() {
        let path = db("goose-local", r#"INSERT INTO sessions VALUES ('a', '{"model_name":"qwen3"}', 'Ollama', '2026-05-01 01:02:03', 2, 1, 1, 2, 1, 1);"#);
        assert!(of(&parse(&[path]), "qwen3").local);
    }

    #[test]
    fn sessions_with_usage_but_no_model_or_time_are_counted_and_idle_ones_ignored() {
        let path = db(
            "goose-rejects",
            &format!(
                "INSERT INTO sessions VALUES ('healthy', '{GPT}', 'openai', '2026-05-01 01:02:03', 10, 10, 0, 10, 10, 0);
                 INSERT INTO sessions VALUES ('bad-time', '{GPT}', 'openai', 'not a date', 10, 10, 0, 10, 10, 0);
                 INSERT INTO sessions VALUES ('no-model', '{{}}', 'openai', '2026-05-01 01:02:03', 10, 10, 0, 10, 10, 0);
                 INSERT INTO sessions VALUES ('bad-config', 'nope', 'openai', '2026-05-01 01:02:03', 10, 10, 0, 10, 10, 0);
                 INSERT INTO sessions VALUES ('idle', '{{}}', 'openai', 'not a date', 0, 0, 0, 0, 0, 0);
                 INSERT INTO sessions VALUES ('negative', '{{}}', 'openai', 'not a date', -5, -5, -5, -5, -5, -5);
                 INSERT INTO sessions VALUES ('unconfigured', NULL, 'openai', 'not a date', 10, 10, 0, 10, 10, 0);"
            ),
        );
        let p = parse(&[path]);
        assert_eq!((p.events.len(), p.skipped), (1, 3));
    }

    #[test]
    fn foreign_and_broken_databases_are_counted_without_hiding_the_healthy_one() {
        let good = db("goose-good", &format!("INSERT INTO sessions VALUES ('a', '{GPT}', NULL, '2026-05-01 01:02:03', 2, 1, 1, 2, 1, 1);"));
        let foreign = scratch("goose-foreign").join("sessions.db");
        rusqlite::Connection::open(&foreign).unwrap().execute_batch("CREATE TABLE sessions (id TEXT)").unwrap();
        let junk = scratch("goose-junk").join("sessions.db");
        std::fs::write(&junk, "this is not a SQLite database, not even close............").unwrap();
        let p = parse(&[junk, foreign, good, PathBuf::from("/definitely/not/here/sessions.db")]);
        assert_eq!((p.events.len(), p.skipped), (1, 2));
    }

    #[cfg(unix)]
    #[test]
    fn a_database_reached_by_two_paths_is_read_once() {
        let path = db("goose-shared", &format!("INSERT INTO sessions VALUES ('a', '{GPT}', NULL, '2026-05-01 01:02:03', 2, 1, 1, 2, 1, 1);"));
        let alias = scratch("goose-alias").join("sessions.db");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert_eq!(parse(&[path, alias]).events.len(), 1);
    }

    #[test]
    fn missing_database_is_skipped_quietly() {
        let p = parse(&[Path::new("/definitely/not/here/sessions.db").to_path_buf()]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn default_roots_cover_every_place_goose_has_kept_its_database() {
        assert_eq!(
            roots(&Env::fake("/h", &[])),
            vec![
                PathBuf::from("/h/.local/share/goose/sessions/sessions.db"),
                PathBuf::from("/h/Library/Application Support/goose/sessions/sessions.db"),
                PathBuf::from("/h/.local/share/Block/goose/sessions/sessions.db"),
            ]
        );
    }

    #[test]
    fn goose_path_root_is_one_root_even_with_commas() {
        assert_eq!(roots(&Env::fake("/h", &[("GOOSE_PATH_ROOT", " /a,b ")])), vec![PathBuf::from("/a,b/data/sessions/sessions.db")]);
    }
}
