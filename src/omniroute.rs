//! OmniRoute (local AI gateway, github.com/diegosouzapw/OmniRoute): one row per proxied request in
//! the `usage_history` table of `<data dir>/storage.sqlite`.
//!
//! Data dir: `DATA_DIR`, else `~/.omniroute`, else `$XDG_CONFIG_HOME/omniroute`
//! (`src/lib/dataPaths.ts`). Columns (`migrations/001_initial_schema.sql`): `provider`, `model`,
//! `tokens_input` (cache read + creation INCLUDED since migration 012, which also fixed old rows),
//! `tokens_output` (reasoning included), `tokens_cache_read`, `tokens_cache_creation`,
//! `tokens_reasoning`, `timestamp` (ISO 8601). OmniRoute dedupes retries itself.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "omniroute";

// shortcut: OmniRoute is a proxy, so a request a logged tool (Claude Code, Codex, ...) sent
// through it is counted by both; nothing in `usage_history` names the client. Upgrade if it
// starts recording one.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let dirs = env.list("DATA_DIR").unwrap_or_else(|| {
        let mut dirs = env.home_dirs(&[".omniroute"]);
        dirs.extend(env.var("XDG_CONFIG_HOME").map(|x| PathBuf::from(x).join("omniroute")));
        dirs
    });
    dirs.into_iter().map(|d| d.join("storage.sqlite")).collect()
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

/// None when the database cannot be read as a whole (or is not OmniRoute's).
fn read_database(path: &Path, parsed: &mut Parsed) -> Option<()> {
    let db = common::open_ro(path)?;
    let mut statement = db
        .prepare(
            "SELECT provider, model, CAST(tokens_input AS INTEGER), CAST(tokens_output AS INTEGER), \
             CAST(tokens_cache_read AS INTEGER), CAST(tokens_cache_creation AS INTEGER), \
             CAST(tokens_reasoning AS INTEGER), CAST(timestamp AS TEXT) FROM usage_history",
        )
        .ok()?;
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

/// Ok(None) = a request that used no tokens, Err = usage we cannot attribute or date.
fn event(row: &rusqlite::Row) -> Result<Option<UsageEvent>, ()> {
    let text = |i: usize| row.get::<_, Option<String>>(i).ok().flatten().filter(|t| !t.trim().is_empty());
    let count = |i: usize| row.get::<_, Option<i64>>(i).ok().flatten().map_or(0, |n| n.max(0) as u64);
    let (all_input, output) = (count(2), count(3));
    if all_input == 0 && output == 0 {
        return Ok(None);
    }
    // Both cache slices sit inside `tokens_input`; neither may exceed what is left of it.
    let cache_read = count(4).min(all_input);
    let cache_write = count(5).min(all_input - cache_read);
    let model = text(1).ok_or(())?;
    let provider = text(0).unwrap_or_default();
    let ts = text(7).and_then(|t| DateTime::parse_from_rfc3339(t.trim()).ok()).ok_or(())?;
    Ok(Some(UsageEvent {
        input: all_input - cache_read - cache_write,
        output,
        cache_read,
        cache_write,
        reasoning: count(6).min(output),
        local: common::is_local_provider(&provider),
        ..UsageEvent::new(PROVIDER, model.trim(), ts.with_timezone(&Utc))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::scratch;

    const SCHEMA: &str = "CREATE TABLE usage_history (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT, model TEXT, \
        connection_id TEXT, api_key_id TEXT, api_key_name TEXT, tokens_input INTEGER DEFAULT 0, \
        tokens_output INTEGER DEFAULT 0, tokens_cache_read INTEGER DEFAULT 0, tokens_cache_creation INTEGER DEFAULT 0, \
        tokens_reasoning INTEGER DEFAULT 0, service_tier TEXT DEFAULT 'standard', status TEXT, success INTEGER DEFAULT 1, \
        latency_ms INTEGER DEFAULT 0, ttft_ms INTEGER DEFAULT 0, error_code TEXT, timestamp TEXT NOT NULL);
        INSERT INTO usage_history (provider, model, tokens_input, tokens_output, tokens_cache_read, tokens_cache_creation, tokens_reasoning, timestamp) VALUES";

    fn db(name: &str, rows: &str) -> PathBuf {
        let path = scratch(name).join("storage.sqlite");
        rusqlite::Connection::open(&path).unwrap().execute_batch(&format!("{SCHEMA} {rows}")).unwrap();
        path
    }

    #[test]
    fn roots_follow_data_dir_and_xdg() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.omniroute/storage.sqlite")]);
        assert_eq!(
            roots(&Env::fake("/h", &[("XDG_CONFIG_HOME", "/x")])),
            vec![PathBuf::from("/h/.omniroute/storage.sqlite"), PathBuf::from("/x/omniroute/storage.sqlite")]
        );
        assert_eq!(roots(&Env::fake("/h", &[("DATA_DIR", "/d")])), vec![PathBuf::from("/d/storage.sqlite")]);
    }

    #[test]
    fn cache_is_taken_out_of_input_and_bad_rows_are_counted() {
        let path = db(
            "omniroute-rows",
            "('claude', 'claude-sonnet-4-5', 1000, 50, 700, 100, 20, '2026-12-01T10:00:00.000Z'),
             ('ollama', 'qwen2.5:7b', 10, 5, 0, 0, 0, '2026-12-01T10:00:01.000Z'),
             ('openai', 'gpt-5.2', 0, 0, 0, 0, 0, '2026-12-01T10:00:02.000Z'),
             ('openai', NULL, 10, 5, 0, 0, 0, '2026-12-01T10:00:03.000Z'),
             ('openai', 'gpt-5.2', 10, 5, 0, 0, 0, 'yesterday'),
             ('openai', 'gpt-5.2', 10, 1, 15, 25, 0, '2026-12-01T10:00:04Z')",
        );
        let p = parse(&[path, PathBuf::from("/nonexistent/storage.sqlite")]);
        assert_eq!((p.events.len(), p.skipped), (3, 2));
        let e = &p.events[0];
        assert_eq!((e.provider, e.model.as_str()), ("omniroute", "claude-sonnet-4-5"));
        assert_eq!((e.input, e.output, e.cache_read, e.cache_write, e.reasoning, e.local), (200, 50, 700, 100, 20, false));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-12-01T10:00:00+00:00");
        assert!(p.events[1].local);
        assert_eq!((p.events[2].input, p.events[2].cache_read, p.events[2].cache_write), (0, 10, 0));
    }

    #[test]
    fn a_database_without_usage_history_is_one_skip() {
        let path = scratch("omniroute-other").join("storage.sqlite");
        rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE t (x)").unwrap();
        assert_eq!(parse(&[path]).skipped, 1);
    }
}
