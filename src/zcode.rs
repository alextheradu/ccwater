//! ZCode: one row per model call in the `model_usage` table of `<home>/cli/db/db.sqlite`.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "zcode";

/// Database files. ZCODE_HOME may list several homes, comma-separated.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let homes = env.list("ZCODE_HOME").filter(|homes| !homes.is_empty()).unwrap_or_else(|| env.home_dirs(&[".zcode"]));
    homes.into_iter().map(|home| home.join("cli/db/db.sqlite")).collect()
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
    let has = |table: &str, wanted: &[&str]| {
        db.prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0")).is_ok_and(|statement| {
            let columns: Vec<&str> = statement.column_names().collect();
            wanted.iter().all(|w| columns.contains(w))
        })
    };
    // The schema ccusage requires, `session` included although only its directory is read
    // there, so both tools accept the same databases.
    if !has("model_usage", &["id", "session_id", "started_at", "model_id", "status", "input_tokens", "output_tokens"])
        || !has("session", &["id", "directory"])
    {
        return None;
    }
    // Older databases lack the cache counters. The casts make SQLite do the lenient type
    // coercion ccusage does by hand.
    let optional = |column: &str| if has("model_usage", &[column]) { format!("CAST({column} AS INTEGER)") } else { "0".to_string() };
    let query = format!(
        "SELECT CAST(id AS TEXT), CAST(session_id AS TEXT), CAST(model_id AS TEXT), CAST(started_at AS INTEGER), \
         CAST(input_tokens AS INTEGER), CAST(output_tokens AS INTEGER), {}, {} FROM model_usage WHERE status = 'completed'",
        optional("cache_read_input_tokens"),
        optional("cache_creation_input_tokens"),
    );
    let mut statement = db.prepare(&query).ok()?;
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

/// Ok(None) = a call that used no tokens, Err = usage we cannot attribute or date.
fn event(row: &rusqlite::Row) -> Result<Option<UsageEvent>, ()> {
    let text = |i: usize| row.get::<_, Option<String>>(i).ok().flatten().filter(|t| !t.trim().is_empty());
    let count = |i: usize| row.get::<_, Option<i64>>(i).ok().flatten().map_or(0, |n| n.max(0) as u64);
    // `input_tokens` includes both cache slices, and neither slice may exceed what is left of it.
    let (all_input, output) = (count(4), count(5));
    let cache_read = count(6).min(all_input);
    let cache_write = count(7).min(all_input - cache_read);
    // shortcut: a row with only `computed_total_tokens` is dropped (ccusage keeps the total as
    // untyped extra tokens); upgrade if UsageEvent gains an untyped counter.
    if all_input == 0 && output == 0 {
        return Ok(None);
    }
    let (Some(id), Some(_session), Some(model)) = (text(0), text(1), text(2)) else { return Err(()) };
    let started_at = row.get::<_, Option<i64>>(3).ok().flatten().filter(|ms| *ms > 0).ok_or(())?;
    Ok(Some(UsageEvent {
        input: all_input.saturating_sub(cache_read).saturating_sub(cache_write),
        output,
        cache_read,
        cache_write,
        // The same call can sit in several homes; the first one wins, as in ccusage.
        dedupe_key: Some(id),
        ..UsageEvent::new(PROVIDER, model.trim(), common::from_ms(started_at).ok_or(())?)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::scratch;
    use crate::usage::UsageEvent;

    const CURRENT: &str = "CREATE TABLE model_usage (id TEXT PRIMARY KEY, session_id TEXT, started_at INTEGER, model_id TEXT, \
        provider_id TEXT, status TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_creation_input_tokens INTEGER, \
        cache_read_input_tokens INTEGER, computed_total_tokens INTEGER); \
        CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, version TEXT);";
    const LEGACY: &str = "CREATE TABLE model_usage (id TEXT PRIMARY KEY, session_id TEXT, started_at INTEGER, model_id TEXT, \
        status TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_input_tokens INTEGER, computed_total_tokens INTEGER); \
        CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT);";
    const INSERT: &str = "INSERT INTO model_usage (id, session_id, started_at, model_id, status, input_tokens, output_tokens, \
        cache_creation_input_tokens, cache_read_input_tokens) VALUES";

    /// A db.sqlite in a fresh directory, built from `sql`.
    fn db(name: &str, sql: &str) -> PathBuf {
        let path = scratch(name).join("db.sqlite");
        rusqlite::Connection::open(&path).unwrap().execute_batch(sql).unwrap();
        path
    }

    fn tokens(e: &UsageEvent) -> (u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write)
    }

    #[test]
    fn both_cache_slices_are_taken_out_of_input_and_only_completed_rows_count() {
        let path = db(
            "zcode-row",
            &format!(
                "{CURRENT} {INSERT} ('u1', 's1', 1786909042666, ' GLM-5.3 ', 'completed', 100, 10, 15, 25),
                 ('u2', 's1', 1786909042667, 'GLM-5.3', 'failed', 100, 10, 15, 25),
                 ('u3', 's1', 1786909042668, 'GLM-5.3', 'running', 100, 10, 15, 25)"
            ),
        );
        let p = parse(&[path]);
        assert_eq!((p.events.len(), p.skipped), (1, 0));
        let e = &p.events[0];
        assert_eq!((e.provider, e.model.as_str()), ("zcode", "GLM-5.3"));
        assert_eq!(tokens(e), (60, 10, 25, 15));
        assert_eq!(e.timestamp.to_rfc3339(), "2026-08-16T19:37:22.666+00:00");
        assert_eq!(e.dedupe_key.as_deref(), Some("u1"));
    }

    #[test]
    fn cache_slices_never_exceed_input_and_negative_counters_are_zero() {
        let path = db(
            "zcode-bounds",
            &format!(
                "{CURRENT} {INSERT} ('over', 's1', 1786909042666, 'm', 'completed', 10, 1, 15, 25),
                 ('split', 's1', 1786909042666, 'm', 'completed', 30, 1, 15, 25),
                 ('negative', 's1', 1786909042666, 'm', 'completed', 30, 1, -15, -25)"
            ),
        );
        let p = parse(&[path]);
        let of = |id: &str| tokens(p.events.iter().find(|e| e.dedupe_key.as_deref() == Some(id)).unwrap());
        assert_eq!(of("over"), (0, 1, 10, 0));
        assert_eq!(of("split"), (0, 1, 25, 5));
        assert_eq!(of("negative"), (30, 1, 0, 0));
    }

    #[test]
    fn legacy_schema_without_optional_columns_is_accepted() {
        let path = db(
            "zcode-legacy",
            &format!(
                "{LEGACY} INSERT INTO model_usage VALUES ('u1', 's1', 1786909042666, 'glm-5', 'completed', 100, 10, 25, 110)"
            ),
        );
        let p = parse(&[path]);
        assert_eq!((p.events.len(), p.skipped), (1, 0));
        assert_eq!(tokens(&p.events[0]), (75, 10, 25, 0));
    }

    #[test]
    fn rows_with_usage_but_no_identity_or_time_are_counted_and_empty_ones_ignored() {
        let path = db(
            "zcode-rejects",
            &format!(
                "{CURRENT} {INSERT} ('healthy', 's1', 1786909042666, 'm', 'completed', 100, 10, 15, 25),
                 ('', 's1', 1786909042667, 'm', 'completed', 100, 10, 15, 25),
                 ('blank-session', ' ', 1786909042668, 'm', 'completed', 100, 10, 15, 25),
                 ('blank-model', 's1', 1786909042669, '', 'completed', 100, 10, 15, 25),
                 ('null-model', 's1', 1786909042670, NULL, 'completed', 100, 10, NULL, NULL),
                 ('bad-timestamp', 's1', 0, 'm', 'completed', 100, 10, 15, 25),
                 ('null-timestamp', 's1', NULL, 'm', 'completed', 100, 10, 15, 25),
                 ('zero-token', 's1', 0, '', 'completed', 0, 0, 0, 0),
                 ('zero-null', NULL, NULL, NULL, 'completed', NULL, NULL, NULL, NULL)"
            ),
        );
        let p = parse(&[path]);
        assert_eq!((p.events.len(), p.skipped), (1, 6));
    }

    #[test]
    fn the_same_usage_id_in_two_homes_shares_a_dedupe_key() {
        let sql = format!("{CURRENT} {INSERT} ('u1', 's1', 1786909042666, 'm', 'completed', 100, 10, 15, 25)");
        let p = parse(&[db("zcode-home-a", &sql), db("zcode-home-b", &sql)]);
        assert_eq!(p.events.len(), 2);
        assert_eq!(crate::usage::dedupe(p.events).len(), 1);
    }

    #[test]
    fn foreign_incomplete_and_broken_databases_are_counted_without_hiding_the_healthy_one() {
        let good = db("zcode-good", &format!("{CURRENT} {INSERT} ('u1', 's1', 1786909042666, 'm', 'completed', 100, 10, 15, 25)"));
        let foreign = db("zcode-foreign", "CREATE TABLE unrelated (id TEXT)");
        let no_status = db(
            "zcode-incomplete",
            "CREATE TABLE model_usage (id TEXT, session_id TEXT, started_at INTEGER, model_id TEXT, input_tokens INTEGER, output_tokens INTEGER); \
             CREATE TABLE session (id TEXT, directory TEXT);",
        );
        let no_session = db("zcode-no-session", &CURRENT.replace("CREATE TABLE session", "CREATE TABLE other"));
        let junk = scratch("zcode-junk").join("db.sqlite");
        std::fs::write(&junk, "this is not a SQLite database, not even close............").unwrap();
        let p = parse(&[junk, foreign, no_status, no_session, good]);
        assert_eq!((p.events.len(), p.skipped), (1, 4));
    }

    #[test]
    fn missing_database_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here/db.sqlite")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_default_to_the_home_directory_and_follow_zcode_home() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.zcode/cli/db/db.sqlite")]);
        assert_eq!(roots(&Env::fake("/h", &[("ZCODE_HOME", " , ")])), vec![PathBuf::from("/h/.zcode/cli/db/db.sqlite")]);
        assert_eq!(
            roots(&Env::fake("/h", &[("ZCODE_HOME", "/a, /b")])),
            vec![PathBuf::from("/a/cli/db/db.sqlite"), PathBuf::from("/b/cli/db/db.sqlite")]
        );
    }
}
