//! Helpers every provider module shares: environment, file discovery, line reading, SQLite.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Home directory plus environment variables, injectable so `roots()` is testable.
pub struct Env {
    pub home: Option<PathBuf>,
    vars: HashMap<String, String>,
}

impl Env {
    pub fn real() -> Self {
        // vars_os: `std::env::vars` panics on non-Unicode values.
        let vars = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
        Env::new(dirs::home_dir(), vars)
    }

    #[cfg(test)]
    pub fn fake(home: &str, vars: &[(&str, &str)]) -> Self {
        Env::new(Some(PathBuf::from(home)), vars.iter().map(|(k, v)| (k.to_string(), v.to_string())))
    }

    fn new(home: Option<PathBuf>, vars: impl Iterator<Item = (String, String)>) -> Self {
        // Shells leave `~` unexpanded inside quotes and after `=`; ccusage expands it, so do we.
        let expand = |piece: &str| -> String {
            let piece = piece.trim();
            match (&home, piece.strip_prefix('~')) {
                (Some(h), Some(rest)) if rest.is_empty() || rest.starts_with('/') => {
                    format!("{}{rest}", h.display())
                }
                _ => piece.to_string(),
            }
        };
        let vars = vars.map(|(k, v)| {
            let v = if v.contains('~') { v.split(',').map(expand).collect::<Vec<_>>().join(",") } else { v };
            (k, v)
        });
        Env { vars: vars.collect(), home }
    }

    /// Trimmed value, None when unset or blank.
    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
    }

    /// Comma-separated paths, None when unset or blank.
    pub fn list(&self, name: &str) -> Option<Vec<PathBuf>> {
        let paths: Vec<PathBuf> =
            self.var(name)?.split(',').map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from).collect();
        (!paths.is_empty()).then_some(paths)
    }

    /// `home/<rel>` for each rel. Empty when there is no home directory.
    pub fn home_dirs(&self, rels: &[&str]) -> Vec<PathBuf> {
        self.home.iter().flat_map(|h| rels.iter().map(move |r| h.join(r))).collect()
    }
}

/// Every file under `roots` that `keep` accepts, sorted, each once. Missing roots are skipped.
pub fn files(roots: &[PathBuf], keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = roots
        .iter()
        .flat_map(|root| walkdir::WalkDir::new(root).into_iter().filter_map(Result::ok))
        .filter(|e| e.file_type().is_file() && keep(e.path()))
        .map(walkdir::DirEntry::into_path)
        .collect();
    found.sort();
    found.dedup();
    found
}

/// `f` applied to every path on all cores, results in input order (dedupe is order-sensitive).
/// Big log trees are bound by disk waits, so overlapping reads matters more than CPU.
pub fn par_map<T: Send>(paths: &[PathBuf], f: impl Fn(&Path) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(paths.len());
    let next = AtomicUsize::new(0);
    let mut out: Vec<(usize, T)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = paths.get(i) else { break };
                        mine.push((i, f(path)));
                    }
                    mine
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    });
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, t)| t).collect()
}

/// Call `f` for each line of a text file; `.zst` / `.zstd` files are decompressed on the fly.
/// Returns how many read failures cut the file short (0 or 1): add it to `Parsed::skipped`.
pub fn read_lines(path: &Path, mut f: impl FnMut(&str)) -> usize {
    let Ok(file) = File::open(path) else { return 1 };
    let compressed = path.extension().is_some_and(|e| e == "zst" || e == "zstd");
    let mut reader: Box<dyn BufRead> = match compressed {
        true => match zstd::stream::read::Decoder::new(file) {
            Ok(decoder) => Box::new(BufReader::new(decoder)),
            Err(_) => return 1,
        },
        false => Box::new(BufReader::new(file)),
    };
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => return 0,
            Ok(_) => f(String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r'])),
            Err(_) => return 1, // torn tail: everything before it was already delivered
        }
    }
}

/// A SQLite database that is guaranteed not to be written to in its original location.
pub struct Db {
    conn: Option<rusqlite::Connection>,
    scratch: Option<PathBuf>,
}

impl Deref for Db {
    type Target = rusqlite::Connection;
    fn deref(&self) -> &rusqlite::Connection {
        self.conn.as_ref().expect("connection lives until drop")
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        drop(self.conn.take());
        if let Some(dir) = self.scratch.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Open read-only without touching the tool's directory. None when missing or unreadable.
pub fn open_ro(path: &Path) -> Option<Db> {
    use rusqlite::{Connection, OpenFlags};
    if !path.is_file() {
        return None;
    }
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    let (conn, scratch) = if std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0) {
        // Reading a WAL database in place would create or update its `-shm` file, so read a
        // private copy instead.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("ccwater-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).ok()?;
        let copy = dir.join("copy.db");
        let copied = std::fs::copy(path, &copy).and_then(|_| std::fs::copy(&wal, dir.join("copy.db-wal")));
        let conn = copied.ok().and_then(|_| Connection::open(&copy).ok());
        if conn.is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        (conn?, Some(dir))
    } else {
        // immutable=1: no locks, no journal or `-shm` files, nothing written next to the database.
        let escaped = path.to_str()?.replace('%', "%25").replace('?', "%3f").replace('#', "%23");
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        (Connection::open_with_flags(format!("file:{escaped}?immutable=1"), flags).ok()?, None)
    };
    let db = Db { conn: Some(conn), scratch };
    db.execute_batch("PRAGMA query_only = 1;").ok()?;
    Some(db)
}

/// Whether a provider id names a runtime that runs the model on the user's own machine.
// shortcut: matched on the provider id alone, so a local runtime configured under another id
// counts as datacenter use and a remote server registered as "ollama" counts as local; upgrade by
// reading the provider's base URL from the tool's config.
pub fn is_local_provider(provider: &str) -> bool {
    const LOCAL: [&str; 10] =
        ["ollama", "lmstudio", "lm-studio", "llama.cpp", "llamacpp", "llama-cpp", "mlx", "jan", "localai", "local"];
    LOCAL.contains(&provider.trim().to_ascii_lowercase().as_str())
}

pub fn from_ms(ms: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms)
}

pub fn from_secs(secs: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(secs, 0)
}

#[cfg(test)]
pub mod testing {
    use std::path::PathBuf;

    /// Fresh empty directory under the system temp dir, unique per test name.
    pub fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccwater-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub fn fixture(rel: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn collect(path: &Path) -> (Vec<String>, usize) {
        let mut lines = Vec::new();
        let bad = read_lines(path, |l| lines.push(l.to_string()));
        (lines, bad)
    }

    fn listing(dir: &Path) -> Vec<(String, u64)> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.metadata().unwrap().len()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn par_map_keeps_input_order() {
        let paths: Vec<PathBuf> = (0..500).map(|i| PathBuf::from(i.to_string())).collect();
        let out = par_map(&paths, |p| p.to_str().unwrap().parse::<usize>().unwrap());
        assert_eq!(out, (0..500).collect::<Vec<_>>());
        assert!(par_map(&[], |_| 0).is_empty());
    }

    #[test]
    fn env_var_is_trimmed_and_blank_means_unset() {
        let env = Env::fake("/h", &[("A", " x "), ("B", "  ")]);
        assert_eq!(env.var("A"), Some("x"));
        assert_eq!(env.var("B"), None);
        assert_eq!(env.var("C"), None);
    }

    #[test]
    fn env_list_splits_on_commas() {
        let env = Env::fake("/h", &[("A", "/a, /b,,")]);
        assert_eq!(env.list("A"), Some(vec![PathBuf::from("/a"), PathBuf::from("/b")]));
        assert_eq!(env.list("NOPE"), None);
        assert_eq!(Env::fake("/h", &[("A", " , ")]).list("A"), None);
    }

    #[test]
    fn a_leading_tilde_in_any_list_entry_means_home() {
        let env = Env::fake("/h", &[("A", "~/x, ~ ,/abs, a~b"), ("B", "~/y")]);
        let want = ["/h/x", "/h", "/abs", "a~b"].map(PathBuf::from).to_vec();
        assert_eq!(env.list("A"), Some(want));
        assert_eq!(env.var("B"), Some("/h/y"));
    }

    #[test]
    fn home_dirs_join_onto_home() {
        assert_eq!(Env::fake("/h", &[]).home_dirs(&[".x", "y/z"]), vec![PathBuf::from("/h/.x"), PathBuf::from("/h/y/z")]);
    }

    #[test]
    fn files_walks_recursively_filters_sorts_and_skips_missing_roots() {
        let dir = testing::scratch("files");
        std::fs::create_dir_all(dir.join("b/c")).unwrap();
        for f in ["b/c/2.jsonl", "a.jsonl", "skip.txt"] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        let found = files(&[dir.clone(), dir.join("missing"), dir.clone()], |p| p.extension().is_some_and(|e| e == "jsonl"));
        assert_eq!(found, vec![dir.join("a.jsonl"), dir.join("b/c/2.jsonl")]);
    }

    #[test]
    fn read_lines_reads_plain_text_and_tolerates_bad_utf8() {
        let dir = testing::scratch("plain");
        let path = dir.join("x.jsonl");
        std::fs::write(&path, b"one\ntw\xffo\nthree").unwrap();
        let (lines, bad) = collect(&path);
        assert_eq!((lines.len(), bad), (3, 0));
        assert_eq!((lines[0].as_str(), lines[2].as_str()), ("one", "three"));
    }

    #[test]
    fn read_lines_decompresses_zstd_by_extension() {
        let dir = testing::scratch("zst");
        for ext in ["zst", "zstd"] {
            let path = dir.join(format!("x.jsonl.{ext}"));
            let mut enc = zstd::stream::write::Encoder::new(std::fs::File::create(&path).unwrap(), 3).unwrap();
            enc.write_all(b"alpha\nbeta\n").unwrap();
            enc.finish().unwrap();
            assert_eq!(collect(&path), (vec!["alpha".to_string(), "beta".to_string()], 0));
        }
    }

    #[test]
    fn read_lines_keeps_lines_before_a_torn_zstd_tail_and_counts_it() {
        let dir = testing::scratch("torn");
        let path = dir.join("x.jsonl.zst");
        let mut bytes = zstd::stream::encode_all(&b"alpha\nbeta\n"[..], 3).unwrap();
        let second = zstd::stream::encode_all(&b"gamma\n"[..], 3).unwrap();
        bytes.extend_from_slice(&second[..second.len() - 3]);
        std::fs::write(&path, bytes).unwrap();
        let (lines, bad) = collect(&path);
        assert_eq!(&lines[..2], ["alpha", "beta"]);
        assert_eq!(bad, 1);
    }

    #[test]
    fn read_lines_on_a_missing_file_counts_one_failure() {
        assert_eq!(collect(Path::new("/definitely/not/here.jsonl")), (vec![], 1));
    }

    #[test]
    fn open_ro_reads_rows_without_changing_the_directory() {
        let dir = testing::scratch("ro");
        let path = dir.join("t.db");
        let w = rusqlite::Connection::open(&path).unwrap();
        w.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (7);").unwrap();
        drop(w);
        let before = listing(&dir);
        let db = open_ro(&path).unwrap();
        let x: i64 = db.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, 7);
        assert!(db.execute("INSERT INTO t VALUES (8)", []).is_err());
        drop(db);
        assert_eq!(listing(&dir), before);
    }

    #[test]
    fn open_ro_sees_rows_still_in_the_wal_without_changing_the_directory() {
        let dir = testing::scratch("wal");
        let path = dir.join("t.db");
        let w = rusqlite::Connection::open(&path).unwrap();
        w.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE t(x); INSERT INTO t VALUES (7);").unwrap();
        assert!(std::fs::metadata(dir.join("t.db-wal")).unwrap().len() > 0);
        let before = listing(&dir);
        let db = open_ro(&path).unwrap();
        let x: i64 = db.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, 7);
        drop(db);
        assert_eq!(listing(&dir), before);
        drop(w);
    }

    #[test]
    fn open_ro_returns_none_for_missing_or_non_database_files() {
        let dir = testing::scratch("nodb");
        assert!(open_ro(&dir.join("missing.db")).is_none());
        std::fs::write(dir.join("junk.db"), "this is not sqlite at all, not even close........").unwrap();
        let junk = open_ro(&dir.join("junk.db"));
        assert!(junk.is_none_or(|db| db.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0)).is_err()));
    }

    #[test]
    fn local_providers_are_matched_exactly_ignoring_case() {
        assert!(is_local_provider("LMStudio") && is_local_provider(" llama.cpp ") && is_local_provider("ollama"));
        assert!(!is_local_provider("ollama-cloud") && !is_local_provider("anthropic"));
    }

    #[test]
    fn epoch_helpers_convert_and_reject_out_of_range() {
        assert_eq!(from_ms(1_700_000_000_123).unwrap().to_rfc3339(), "2023-11-14T22:13:20.123+00:00");
        assert_eq!(from_secs(1_700_000_000).unwrap().to_rfc3339(), "2023-11-14T22:13:20+00:00");
        assert!(from_ms(i64::MAX).is_none());
    }
}
