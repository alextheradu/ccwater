//! Hermes: one row per session in the `sessions` table of `<home>/state.db`.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "hermes";

// The casts make SQLite do the lenient type coercion ccusage does by hand.
const QUERY: &str = "SELECT CAST(id AS TEXT), CAST(model AS TEXT), CAST(billing_provider AS TEXT), CAST(started_at AS REAL), \
    CAST(input_tokens AS INTEGER), CAST(output_tokens AS INTEGER), CAST(cache_read_tokens AS INTEGER), \
    CAST(cache_write_tokens AS INTEGER), CAST(reasoning_tokens AS INTEGER) \
    FROM sessions WHERE model IS NOT NULL AND TRIM(model) != ''";

/// Database files. HERMES_HOME may list several homes, comma-separated.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let homes = env.list("HERMES_HOME").filter(|homes| !homes.is_empty()).unwrap_or_else(|| env.home_dirs(&[".hermes"]));
    homes.into_iter().map(|home| home.join("state.db")).collect()
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for path in roots {
        if path.is_file() && read_database(path, &mut parsed).is_none() {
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
    let count = |i: usize| row.get::<_, Option<i64>>(i).ok().flatten().map_or(0, |n| n.max(0) as u64);
    let (input, output, cache_read, cache_write) = (count(4), count(5), count(6), count(7));
    // shortcut: ccusage also keeps sessions that carry only a cost or only a reasoning count;
    // they hold no tokens to convert, so they are dropped. Upgrade if such rows ever matter.
    if [input, output, cache_read, cache_write] == [0; 4] {
        return Ok(None);
    }
    let id = text(0).filter(|id| !id.is_empty()).ok_or(())?;
    let model = text(1).map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).ok_or(())?;
    // `started_at` is epoch seconds with a fraction.
    let started_at = row.get::<_, Option<f64>>(3).ok().flatten().filter(|secs| *secs > 0.0).ok_or(())?;
    let timestamp = common::from_ms((started_at * 1000.0) as i64).ok_or(())?;
    Ok(Some(UsageEvent {
        input, // logged without the cached part
        output,
        cache_read,
        cache_write,
        // Hermes takes this from the provider's output details: it is already inside `output`.
        reasoning: count(8).min(output),
        // The same session can sit in several homes; the first one wins, as in ccusage.
        dedupe_key: Some(id),
        local: text(2).is_some_and(|provider| common::is_local_provider(&provider)),
        ..UsageEvent::new(PROVIDER, model, timestamp)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::scratch;

    const SCHEMA: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, model TEXT, started_at REAL NOT NULL, \
        message_count INTEGER DEFAULT 0, input_tokens INTEGER DEFAULT 0, output_tokens INTEGER DEFAULT 0, \
        cache_read_tokens INTEGER DEFAULT 0, cache_write_tokens INTEGER DEFAULT 0, reasoning_tokens INTEGER DEFAULT 0, \
        billing_provider TEXT, estimated_cost_usd REAL, actual_cost_usd REAL)";
    const INSERT: &str = "INSERT INTO sessions (id, source, model, started_at, input_tokens, output_tokens, cache_read_tokens, \
        cache_write_tokens, reasoning_tokens, billing_provider, actual_cost_usd) VALUES";

    /// A state.db in a fresh directory, filled by `inserts` (SQL).
    fn db(name: &str, inserts: &str) -> PathBuf {
        let path = scratch(name).join("state.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(inserts).unwrap();
        path
    }

    #[test]
    fn a_session_row_maps_one_to_one_with_reasoning_inside_output() {
        let path = db(
            "hermes-row",
            &format!("{INSERT} ('s1', 'cli', ' claude-sonnet-4 ', 1750000000.25, 1200, 300, 50, 20, 10, 'anthropic', 0.34)"),
        );
        let p = parse(&[path]);
        assert_eq!((p.events.len(), p.skipped), (1, 0));
        let e = &p.events[0];
        assert_eq!((e.provider, e.model.as_str()), ("hermes", "claude-sonnet-4"));
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write, e.reasoning), (1200, 300, 50, 20, 10));
        assert_eq!(e.timestamp.to_rfc3339(), "2025-06-15T15:06:40.250+00:00");
        assert_eq!(e.dedupe_key.as_deref(), Some("s1"));
        assert!(!e.local);
    }

    #[test]
    fn local_providers_are_marked() {
        let path = db("hermes-local", &format!("{INSERT} ('s1', 'cli', 'qwen3', 1750000000, 5, 5, 0, 0, 0, 'ollama', NULL)"));
        assert!(parse(&[path]).events[0].local);
    }

    #[test]
    fn rows_with_usage_but_no_identity_or_time_are_counted_and_empty_ones_ignored() {
        let path = db(
            "hermes-rejects",
            &format!(
                "{INSERT} ('before', 'cli', 'gpt-5', 1750000000, 100, 50, 0, 0, 0, NULL, NULL),
                 ('', 'cli', 'gpt-5', 1750000001, 100, 50, 0, 0, 0, NULL, NULL),
                 ('bad-time', 'cli', 'gpt-5', 'not a number', 100, 50, 0, 0, 0, NULL, NULL),
                 ('negative-time', 'cli', 'gpt-5', -5, 100, 50, 0, 0, 0, NULL, NULL),
                 (NULL, 'cli', 'gpt-5', 'not a number', 0, 0, 0, 0, 0, NULL, NULL),
                 ('cost-only', 'cli', 'gpt-5', 1750000003, 0, 0, 0, 0, 0, NULL, 0.5),
                 ('no-model', 'cli', '  ', 1750000004, 100, 50, 0, 0, 0, NULL, NULL),
                 (' ', 'cli', 'gpt-5', 1750000005, -7, 50, 0, 0, 0, NULL, NULL)"
            ),
        );
        let p = parse(&[path]);
        let ids: Vec<_> = p.events.iter().filter_map(|e| e.dedupe_key.as_deref()).collect();
        assert_eq!(ids, ["before", " "]);
        assert_eq!((p.events[1].input, p.events[1].output), (0, 50)); // negative counters clamp to zero
        assert_eq!(p.skipped, 3);
    }

    #[test]
    fn the_same_session_in_two_homes_shares_a_dedupe_key() {
        let row = format!("{INSERT} ('s1', 'cli', 'gpt-5', 1750000000, 100, 50, 0, 0, 0, NULL, NULL)");
        let p = parse(&[db("hermes-home-a", &row), db("hermes-home-b", &row)]);
        assert_eq!(p.events.len(), 2);
        assert_eq!(crate::usage::dedupe(p.events).len(), 1);
    }

    #[test]
    fn foreign_and_broken_databases_are_counted_without_hiding_the_healthy_one() {
        let good = db("hermes-good", &format!("{INSERT} ('s1', 'cli', 'gpt-5', 1750000000, 100, 50, 0, 0, 0, NULL, NULL)"));
        let foreign = scratch("hermes-foreign").join("state.db");
        rusqlite::Connection::open(&foreign).unwrap().execute_batch("CREATE TABLE unrelated (id TEXT)").unwrap();
        let junk = scratch("hermes-junk").join("state.db");
        std::fs::write(&junk, "this is not a SQLite database, not even close............").unwrap();
        let p = parse(&[junk, foreign, good]);
        assert_eq!((p.events.len(), p.skipped), (1, 2));
    }

    #[test]
    fn missing_database_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here/state.db")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_default_to_the_home_directory_and_follow_hermes_home() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.hermes/state.db")]);
        assert_eq!(roots(&Env::fake("/h", &[("HERMES_HOME", " , ")])), vec![PathBuf::from("/h/.hermes/state.db")]);
        assert_eq!(
            roots(&Env::fake("/h", &[("HERMES_HOME", "/a, /b")])),
            vec![PathBuf::from("/a/state.db"), PathBuf::from("/b/state.db")]
        );
    }
}
