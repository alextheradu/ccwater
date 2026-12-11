//! Continue (VS Code / JetBrains extension and `cn` CLI): SQLite `dev_data/devdata.sqlite`
//! under the Continue home, table `tokens_generated(model, provider, tokens_generated,
//! tokens_prompt, timestamp)`, one row per LLM call (chat, edit and autocomplete). Format read
//! from Continue's source (`core/data/devdataSqlite.ts`, `core/llm/index.ts`); ccusage has no
//! Continue adapter.

use crate::common::{self, Env};
use crate::opencode::each_row;
use crate::usage::{Parsed, UsageEvent};
use chrono::NaiveDateTime;
use std::path::PathBuf;

pub const PROVIDER: &str = "continue";

/// CONTINUE_GLOBAL_DIR (Continue's own override, a single directory), else `~/.continue`.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    match env.var("CONTINUE_GLOBAL_DIR") {
        Some(dir) => vec![PathBuf::from(dir)],
        None => env.home_dirs(&[".continue"]),
    }
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    for path in roots.iter().map(|root| root.join("dev_data/devdata.sqlite")).filter(|path| path.is_file()) {
        let Some(db) = common::open_ro(&path) else {
            parsed.skipped += 1;
            continue;
        };
        let sql = "SELECT model, provider, tokens_generated, tokens_prompt, CAST(timestamp AS TEXT) FROM tokens_generated";
        let broken = each_row(&db, sql, |row| {
            let (Ok(model), Ok(provider), Ok(output), Ok(prompt), Ok(at)) =
                (row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, i64>(2), row.get::<_, i64>(3), row.get::<_, String>(4))
            else {
                parsed.skipped += 1;
                return;
            };
            let (output, prompt) = (output.max(0) as u64, prompt.max(0) as u64);
            if output + prompt == 0 {
                return;
            }
            // SQLite's CURRENT_TIMESTAMP: UTC, "YYYY-MM-DD HH:MM:SS".
            let Ok(at) = NaiveDateTime::parse_from_str(at.trim(), "%Y-%m-%d %H:%M:%S%.f") else {
                parsed.skipped += 1;
                return;
            };
            parsed.events.push(UsageEvent {
                // shortcut: Continue counts the whole prompt with its own tokenizer and logs no
                // cache split, so cached context counts as uncached input (energy runs high);
                // upgrade if Continue starts logging the provider's usage object.
                input: prompt,
                output,
                local: common::is_local_provider(&provider),
                ..UsageEvent::new(PROVIDER, model, at.and_utc())
            });
        });
        parsed.skipped += broken;
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::scratch;

    /// A Continue home whose devdata.sqlite holds the given rows.
    fn home(name: &str, rows: &[(&str, &str, i64, i64, &str)]) -> PathBuf {
        let dir = scratch(name);
        std::fs::create_dir_all(dir.join("dev_data")).unwrap();
        let db = rusqlite::Connection::open(dir.join("dev_data/devdata.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE tokens_generated (id INTEGER PRIMARY KEY AUTOINCREMENT, model TEXT NOT NULL, provider TEXT NOT NULL,
             tokens_generated INTEGER NOT NULL, tokens_prompt INTEGER NOT NULL DEFAULT 0, timestamp DATETIME DEFAULT CURRENT_TIMESTAMP)",
        )
        .unwrap();
        for (model, provider, generated, prompt, ts) in rows {
            db.execute(
                "INSERT INTO tokens_generated (model, provider, tokens_generated, tokens_prompt, timestamp) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![model, provider, generated, prompt, ts],
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn each_row_is_one_call_with_the_prompt_as_uncached_input_and_local_providers_flagged() {
        let p = parse(&[home(
            "continue-rows",
            &[
                ("claude-sonnet-4-5", "anthropic", 40, 1200, "2026-03-01 10:00:00"),
                ("qwen2.5-coder:1.5b", "ollama", 8, 300, "2026-03-01 10:00:05"),
                ("gpt-5", "openai", 0, 0, "2026-03-01 10:01:00"),
            ],
        )]);
        let mut got: Vec<_> = p.events.iter().map(|e| (e.model.as_str(), e.input, e.output, e.cache_read, e.local, e.timestamp.to_rfc3339())).collect();
        got.sort_by(|a, b| a.5.cmp(&b.5));
        assert_eq!(
            got,
            [
                ("claude-sonnet-4-5", 1200, 40, 0, false, "2026-03-01T10:00:00+00:00".to_string()),
                ("qwen2.5-coder:1.5b", 300, 8, 0, true, "2026-03-01T10:00:05+00:00".to_string()),
            ]
        );
        assert!(p.events.iter().all(|e| e.provider == "continue"));
        assert_eq!(p.skipped, 0);
    }

    #[test]
    fn undated_rows_are_counted_as_skipped() {
        let p = parse(&[home("continue-bad", &[("m", "openai", 1, 1, "yesterday")])]);
        assert_eq!((p.events.len(), p.skipped), (0, 1));
    }

    #[test]
    fn missing_home_or_database_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here"), scratch("continue-empty")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_follow_the_continue_global_dir() {
        assert_eq!(roots(&Env::fake("/h", &[])), [PathBuf::from("/h/.continue")]);
        assert_eq!(roots(&Env::fake("/h", &[("CONTINUE_GLOBAL_DIR", "/c")])), [PathBuf::from("/c")]);
    }
}
