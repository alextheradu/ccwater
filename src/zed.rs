//! Zed's agent panel: SQLite `threads/threads.db` in Zed's data directory, table `threads`
//! with one row per thread; `data` is the thread as JSON, zstd-compressed when `data_type` is
//! "zstd". Usage is the thread's `cumulative_token_usage` (Zed sums every request into it, with
//! `input_tokens` already uncached for every provider) under the thread's `model`. Format read
//! from Zed's source (`crates/agent/src/db.rs`, `thread.rs`); ccusage has no Zed adapter.

use crate::common::{self, Env};
use crate::opencode::each_row;
use crate::usage::{Parsed, UsageEvent};
use chrono::DateTime;
use serde_json::Value;
use std::path::PathBuf;

pub const PROVIDER: &str = "zed";

/// ZED_DATA_DIR (comma-separated), else Zed's data directory on macOS, Linux and Windows.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    if let Some(dirs) = env.list("ZED_DATA_DIR").filter(|dirs| !dirs.is_empty()) {
        return dirs;
    }
    let mut roots = env.home_dirs(&["Library/Application Support/Zed"]);
    let xdg = env.var("FLATPAK_XDG_DATA_HOME").or(env.var("XDG_DATA_HOME")).map(PathBuf::from);
    roots.extend(xdg.or_else(|| env.home.as_ref().map(|h| h.join(".local/share"))).map(|d| d.join("zed")));
    let local_app_data = env.var("LOCALAPPDATA").map(PathBuf::from).or_else(|| env.home.as_ref().map(|h| h.join("AppData/Local")));
    roots.extend(local_app_data.map(|d| d.join("Zed")));
    roots
}

// shortcut: a thread's usage is dated at its last update, so a thread that spans days counts on
// its last one; Zed keeps no per-request times. Upgrade if Zed starts storing them.
pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for path in roots.iter().map(|root| root.join("threads/threads.db")).filter(|path| path.is_file()) {
        let Some(db) = common::open_ro(&path) else {
            parsed.skipped += 1;
            continue;
        };
        // `folder_paths` arrived in a later schema migration.
        let folders = if db.prepare("SELECT folder_paths FROM threads LIMIT 0").is_ok() { "folder_paths" } else { "NULL" };
        let sql = format!("SELECT updated_at, data_type, data, {folders} FROM threads");
        let broken = each_row(&db, &sql, |row| {
            let (Ok(updated), Ok(data_type), Ok(data), Ok(folders)) =
                (row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, Vec<u8>>(2), row.get::<_, Option<String>>(3))
            else {
                parsed.skipped += 1;
                return;
            };
            let json = match data_type.as_str() {
                "zstd" => zstd::decode_all(data.as_slice()).ok(),
                _ => Some(data),
            };
            let thread = json.and_then(|j| serde_json::from_slice::<Value>(&j).ok());
            let at = DateTime::parse_from_rfc3339(updated.trim()).ok().map(|t| t.to_utc());
            let (Some(thread), Some(at)) = (thread, at) else {
                parsed.skipped += 1;
                return;
            };
            let usage = &thread["cumulative_token_usage"];
            let count = |key: &str| usage[key].as_u64().unwrap_or(0);
            let event = UsageEvent {
                input: count("input_tokens"),
                output: count("output_tokens"),
                cache_read: count("cache_read_input_tokens"),
                cache_write: count("cache_creation_input_tokens"),
                local: thread["model"]["provider"].as_str().is_some_and(common::is_local_provider),
                project: folders.as_deref().and_then(|f| f.lines().next()).map(str::trim).filter(|f| !f.is_empty()).map(str::to_string),
                ..UsageEvent::new(PROVIDER, thread["model"]["model"].as_str().filter(|m| !m.trim().is_empty()).unwrap_or("unknown"), at)
            };
            if event.input + event.output + event.cache_read + event.cache_write > 0 {
                parsed.events.push(event);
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
    use serde_json::json;

    /// A Zed data dir whose threads.db holds `(id, data_type, data, folder_paths)` rows.
    fn data_dir(name: &str, with_folders: bool, rows: &[(&str, &str, Vec<u8>, Option<&str>)]) -> PathBuf {
        let dir = scratch(name);
        std::fs::create_dir_all(dir.join("threads")).unwrap();
        let db = rusqlite::Connection::open(dir.join("threads/threads.db")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, summary TEXT NOT NULL, updated_at TEXT NOT NULL, data_type TEXT NOT NULL, data BLOB NOT NULL)").unwrap();
        if with_folders {
            db.execute_batch("ALTER TABLE threads ADD COLUMN folder_paths TEXT").unwrap();
        }
        for (id, data_type, data, folders) in rows {
            db.execute(
                "INSERT INTO threads (id, summary, updated_at, data_type, data) VALUES (?1, 's', '2026-04-01T12:00:00+00:00', ?2, ?3)",
                rusqlite::params![id, data_type, data],
            )
            .unwrap();
            if let Some(folders) = folders {
                db.execute("UPDATE threads SET folder_paths = ?1 WHERE id = ?2", [folders, id]).unwrap();
            }
        }
        dir
    }

    fn thread(model: Option<(&str, &str)>, usage: serde_json::Value) -> Vec<u8> {
        let model = model.map(|(provider, model)| json!({"provider": provider, "model": model}));
        json!({"title": "t", "messages": [], "updated_at": "2026-04-01T12:00:00Z", "model": model, "cumulative_token_usage": usage})
            .to_string()
            .into_bytes()
    }

    fn zstd(bytes: Vec<u8>) -> Vec<u8> {
        zstd::encode_all(bytes.as_slice(), 3).unwrap()
    }

    #[test]
    fn one_event_per_thread_from_its_cumulative_usage_model_and_first_folder() {
        let usage = json!({"input_tokens": 100, "output_tokens": 50, "cache_creation_input_tokens": 20, "cache_read_input_tokens": 1000});
        let dir = data_dir(
            "zed-threads",
            true,
            &[
                ("a", "zstd", zstd(thread(Some(("anthropic", "claude-sonnet-4-5")), usage)), Some("/work/zed\n/work/other")),
                ("b", "json", thread(Some(("ollama", "qwen3:8b")), json!({"input_tokens": 10, "output_tokens": 5})), None),
                ("c", "zstd", zstd(thread(None, json!({"output_tokens": 7}))), None),
                ("d", "zstd", zstd(thread(Some(("openai", "gpt-5")), json!({}))), None),
            ],
        );
        let p = parse(&[dir]);
        let mut got: Vec<_> = p.events.iter().map(|e| (e.model.as_str(), e.input, e.output, e.cache_read, e.cache_write, e.local, e.project.as_deref())).collect();
        got.sort();
        assert_eq!(
            got,
            [
                ("claude-sonnet-4-5", 100, 50, 1000, 20, false, Some("/work/zed")),
                ("qwen3:8b", 10, 5, 0, 0, true, None),
                ("unknown", 0, 7, 0, 0, false, None),
            ]
        );
        assert!(p.events.iter().all(|e| e.provider == "zed" && e.timestamp.to_rfc3339() == "2026-04-01T12:00:00+00:00"));
        assert_eq!(p.skipped, 0);
    }

    #[test]
    fn databases_without_folder_columns_and_broken_rows_are_handled() {
        let dir = data_dir(
            "zed-old",
            false,
            &[("a", "json", thread(Some(("zed.dev", "claude-opus-4")), json!({"output_tokens": 3})), None), ("b", "zstd", b"not zstd".to_vec(), None)],
        );
        let p = parse(&[dir]);
        assert_eq!((p.events.len(), p.skipped), (1, 1));
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_cover_every_platform_and_the_env_overrides_them() {
        let got = roots(&Env::fake("/h", &[]));
        for want in ["/h/Library/Application Support/Zed", "/h/.local/share/zed", "/h/AppData/Local/Zed"] {
            assert!(got.contains(&PathBuf::from(want)), "{want}");
        }
        assert!(roots(&Env::fake("/h", &[("XDG_DATA_HOME", "/x")])).contains(&PathBuf::from("/x/zed")));
        assert_eq!(roots(&Env::fake("/h", &[("ZED_DATA_DIR", "/z")])), [PathBuf::from("/z")]);
    }
}
