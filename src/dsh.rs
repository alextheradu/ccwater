//! DeepSeek Harness: `<DSH_HOME>/sessions/<project>/<session>/session[.v<N>].jsonl[.zstd]`.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "dsh";

/// The `sessions` directories. DSH_HOME (comma-separated) replaces the default.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let homes = env.list("DSH_HOME").unwrap_or_else(|| env.home_dirs(&[".dsh"]));
    homes.iter().map(|home| home.join("sessions")).collect()
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    // The harness keeps older generations of a migrated log beside the newest one.
    let mut newest: BTreeMap<PathBuf, (u32, PathBuf)> = BTreeMap::new();
    for file in common::files(roots, |p| generation(p).is_some()) {
        let (Some(generation), Some(dir)) = (generation(&file), file.parent()) else { continue };
        if newest.get(dir).is_none_or(|(have, _)| *have < generation) {
            newest.insert(dir.to_path_buf(), (generation, file));
        }
    }

    let mut parsed = Parsed::default();
    // A request can sit in several roots. The shared dedupe keeps the first copy; conflicting
    // copies here are ranked by their tokens, so they are resolved before returning.
    let mut requests: Vec<Request> = Vec::new();
    let mut kept: HashMap<String, usize> = HashMap::new();
    for (dir, (_, file)) in &newest {
        let mut session = Session::default();
        let dir = dir.file_name().map(|name| name.to_string_lossy());
        let torn = common::read_lines(file, |line| session.line(line, dir.as_deref().unwrap_or("unknown")));
        parsed.skipped += torn + session.skipped;
        if session.awaiting_seed_end {
            continue; // seeded from a parent and never got past the copy: all of it is the parent's usage
        }
        parsed.skipped += session.undated;
        for request in session.requests {
            let key = request.event.dedupe_key.clone().unwrap_or_default();
            match kept.get(&key).and_then(|&at| requests.get_mut(at)) {
                Some(earlier) if request.rank() > earlier.rank() => *earlier = request,
                Some(_) => {}
                None => {
                    kept.insert(key, requests.len());
                    requests.push(request);
                }
            }
        }
    }
    parsed.events = requests.into_iter().map(|request| request.event).collect();
    parsed
}

/// `session.jsonl` is generation 0, `session.v<N>.jsonl` generation N; either may end in `.zstd`.
fn generation(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let name = name.strip_suffix(".zstd").unwrap_or(name);
    let stem = name.strip_prefix("session")?.strip_suffix(".jsonl")?;
    if stem.is_empty() {
        return Some(0);
    }
    let digits = stem.strip_prefix(".v")?;
    digits.bytes().all(|b| b.is_ascii_digit()).then(|| digits.parse().ok())?
}

struct Request {
    event: UsageEvent,
    /// Tokens that only appear in `totalTokens`.
    remainder: u64,
}

impl Request {
    /// Which copy of a request to keep: most tokens, then the earlier one.
    fn rank(&self) -> impl Ord + '_ {
        let e = &self.event;
        let total = [e.input, e.output, e.cache_read, e.cache_write].iter().map(|&n| u128::from(n)).sum::<u128>();
        (total, e.output, e.input, e.cache_write, self.remainder, Reverse(e.timestamp), &e.model)
    }
}

#[derive(Default)]
struct Session {
    /// Session id and `createdAt` of the header, once the first record turned out to be one.
    header: Option<(String, Option<DateTime<Utc>>)>,
    rejected: bool,
    awaiting_seed_end: bool,
    /// Provider and model of the latest `request/header` or `request/context` that named a model.
    route: (Option<String>, Option<String>),
    requests: Vec<Request>,
    undated: usize,
    skipped: usize,
}

/// Trimmed string field, None when missing, not a string or blank.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn millis(v: &Value) -> Option<DateTime<Utc>> {
    v.as_i64().filter(|&ms| ms > 0).and_then(common::from_ms)
}

fn reroute(route: &mut (Option<String>, Option<String>), from: &Value) {
    if let Some(model) = text(from, "model") {
        *route = (text(from, "provider").map(String::from), Some(model.to_string()));
    }
}

impl Session {
    fn line(&mut self, line: &str, dir: &str) {
        if self.rejected || line.trim().is_empty() {
            return;
        }
        let v = serde_json::from_str::<Value>(line);
        let Some((session, created)) = &self.header else {
            // The first record has to be the session header: without it the file is not read.
            let Some(v) = v.ok().filter(|v| v["type"].as_str() == Some("session")) else {
                (self.rejected, self.skipped) = (true, self.skipped + 1);
                return;
            };
            // A fork starts as a copy of its parent, up to an inherited `session/end-seed`.
            self.awaiting_seed_end = v["isSeeded"].as_bool().unwrap_or(false);
            self.header = Some((text(&v, "id").unwrap_or(dir).to_string(), millis(&v["createdAt"])));
            return;
        };
        let Ok(v) = v else {
            self.skipped += 1;
            return;
        };
        let data = &v["data"];
        if !data.is_object() {
            return;
        }
        let (usage, (provider, model)) = match v["type"].as_str() {
            Some("request/header") => return reroute(&mut self.route, &data["header"]["config"]),
            Some("request/context") => return reroute(&mut self.route, data),
            Some("session/end-seed") => {
                // A fork of a fork carries several markers: only what follows the last one is its own.
                if data["inherited"].as_bool() == Some(true) {
                    self.requests.clear();
                    (self.undated, self.awaiting_seed_end) = (0, false);
                }
                return;
            }
            Some("assistant/message" | "assistant/attempt") => {
                // Without settled usage the harness meters the last usage chunk of the stream.
                let chunks = data["stream"].as_array().into_iter().flatten().rev();
                let mut chunks = chunks.filter(|r| r["type"].as_str() == Some("chunk")).map(|r| &r["chunk"]);
                let streamed = || chunks.find(|chunk| chunk["type"].as_str() == Some("usage")).map(|chunk| &chunk["usage"]);
                (Some(&data["usage"]).filter(|usage| usage.is_object()).or_else(streamed), self.route.clone())
            }
            Some("compaction/summary") => {
                (Some(&data["usage"]), (text(data, "provider").map(String::from), text(data, "model").map(String::from)))
            }
            _ => return,
        };
        let Some(usage) = usage.filter(|usage| usage.is_object()) else { return };
        let n = |key: &str| usage[key].as_u64();
        // The counters are disjoint: inputTokens already excludes cache reads and writes.
        let (input, cache_read, cache_write) = (n("inputTokens"), n("cacheReadTokens").unwrap_or(0), n("cacheWriteTokens").unwrap_or(0));
        let total = n("totalTokens").unwrap_or(0);
        let prompt = input.unwrap_or(0).saturating_add(cache_read).saturating_add(cache_write);
        // totalTokens is output plus the whole prompt, so a missing output can be recovered
        // when the uncached input was recorded.
        let output = n("outputTokens").unwrap_or_else(|| input.map_or(0, |_| total.saturating_sub(prompt)));
        let remainder = total.saturating_sub(prompt.saturating_add(output));
        if prompt == 0 && output == 0 && remainder == 0 {
            return;
        }
        let Some(timestamp) = millis(&v["time"]).or(*created) else {
            self.undated += 1; // counted as skipped unless a later seed marker discards it
            return;
        };
        let model = model.unwrap_or_else(|| "unknown".into());
        let input = input.unwrap_or(0);
        let dedupe_key = match v["seq"].as_i64() {
            Some(seq) => format!("{session}:{seq}"),
            None => {
                let output = if output == 0 { remainder } else { output };
                format!("{session}:{}:{model}:{input}:{output}:{cache_write}:{cache_read}", timestamp.timestamp_millis())
            }
        };
        let event = UsageEvent {
            input,
            output,
            cache_read,
            cache_write,
            dedupe_key: Some(dedupe_key),
            local: provider.as_deref().is_some_and(common::is_local_provider),
            ..UsageEvent::new(PROVIDER, model, timestamp)
        };
        self.requests.push(Request { event, remainder });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};

    fn parsed() -> Parsed {
        parse(&[fixture("dsh/home/sessions"), fixture("dsh/other/sessions")])
    }

    fn find<'a>(p: &'a Parsed, key: &str) -> &'a UsageEvent {
        p.events.iter().find(|e| e.dedupe_key.as_deref() == Some(key)).unwrap()
    }

    fn counts(e: &UsageEvent) -> (u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write)
    }

    #[test]
    fn generations_come_from_the_file_name() {
        let generation = |name: &str| generation(Path::new(name));
        assert_eq!(generation("a/session.jsonl"), Some(0));
        assert_eq!(generation("a/session.v4.jsonl"), Some(4));
        assert_eq!(generation("a/session.v12.jsonl.zstd"), Some(12));
        for other in ["a/session.lock", "a/session.v.jsonl", "a/session.vx.jsonl", "a/session.v+1.jsonl", "a/other.jsonl"] {
            assert_eq!(generation(other), None, "{other}");
        }
    }

    #[test]
    fn only_the_newest_generation_of_a_session_directory_is_read() {
        let p = parsed();
        assert!(p.events.iter().all(|e| e.model != "old-generation" && e.model != "not-a-session-log"));
        assert_eq!(p.events.len(), 9);
    }

    #[test]
    fn settled_usage_wins_over_the_stream_and_the_last_usage_chunk_is_the_fallback() {
        let p = parsed();
        let attempt = find(&p, "sid-parent:4");
        assert_eq!((attempt.model.as_str(), counts(attempt)), ("deepseek-v4-pro", (50, 3, 0, 0)));
        assert_eq!(attempt.timestamp.to_rfc3339(), "2026-07-25T21:30:46+00:00");
        assert!(!attempt.local);
    }

    #[test]
    fn requests_use_the_latest_route_that_names_a_model() {
        let p = parsed();
        // totalTokens 700 minus the 550 prompt tokens recovers the missing output
        let local = find(&p, "sid-parent:6");
        assert_eq!((local.model.as_str(), counts(local), local.local), ("qwen-local", (400, 150, 100, 50), true));
        // a later request/context without a model changed nothing
        assert_eq!(find(&p, "sid-parent:12").model, "qwen-local");
        assert_eq!(counts(find(&p, "sid-parent:12")), (2, 2, 0, 0));
    }

    #[test]
    fn compaction_summaries_carry_their_own_model() {
        let p = parsed();
        let e = find(&p, "sid-parent:8");
        assert_eq!((e.model.as_str(), counts(e), e.local), ("deepseek-flash", (19000, 800, 0, 0), false));
    }

    #[test]
    fn a_request_without_time_is_dated_by_the_session_header() {
        assert_eq!(find(&parsed(), "sid-parent:9").timestamp.timestamp_millis(), 1_785_015_039_278);
    }

    #[test]
    fn a_fork_counts_only_what_follows_its_inherited_seed_marker() {
        let p = parsed();
        let own: Vec<_> = p.events.iter().filter(|e| e.dedupe_key.as_deref().is_some_and(|k| k.starts_with("sid-fork:"))).collect();
        assert_eq!(own.len(), 1);
        assert_eq!((own[0].model.as_str(), counts(own[0])), ("claude-sonnet-4-5", (3000, 500, 0, 2000)));
    }

    #[test]
    fn a_seeded_log_without_the_marker_is_all_parent_usage() {
        assert!(parsed().events.iter().all(|e| e.input != 999_999));
    }

    #[test]
    fn copies_of_a_request_keep_the_one_with_the_most_tokens() {
        let p = parsed();
        // the other root logs seq 3 with more output and seq 4 with fewer tokens
        assert_eq!(counts(find(&p, "sid-parent:3")), (1200, 350, 8000, 0));
        assert_eq!(p.events.iter().filter(|e| e.dedupe_key.as_deref() == Some("sid-parent:3")).count(), 1);
        assert_eq!(counts(find(&p, "sid-parent:4")), (50, 3, 0, 0));
        // without seq, identical requests of a session are one request
        assert_eq!(p.events.iter().filter(|e| e.input == 9).count(), 1);
    }

    #[test]
    fn the_session_id_falls_back_to_the_directory_and_the_model_to_unknown() {
        let p = parsed();
        let e = find(&p, "undated:2");
        assert_eq!((e.model.as_str(), counts(e)), ("unknown", (3, 3, 0, 0)));
    }

    #[test]
    fn malformed_lines_headless_logs_and_undated_requests_are_counted() {
        // the broken line in the parent, the log without a session header, the request with no time
        assert_eq!(parsed().skipped, 3);
    }

    #[test]
    fn zstd_logs_are_read_frame_by_frame_and_a_torn_tail_is_counted() {
        let root = scratch("dsh-zstd");
        let dir = root.join("p/s1");
        std::fs::create_dir_all(&dir).unwrap();
        let frame = |text: &str| zstd::stream::encode_all(text.as_bytes(), 3).unwrap();
        let mut bytes = frame("{\"type\":\"session\",\"id\":\"sid-z\",\"createdAt\":1785015039278}\n");
        bytes.extend(frame(concat!(
            "{\"type\":\"request/header\",\"seq\":1,\"data\":{\"header\":{\"config\":{\"provider\":\"deepseek-official\",\"model\":\"deepseek-v4-pro\"}}}}\n",
            "{\"type\":\"assistant/message\",\"seq\":2,\"time\":1785015045000,\"data\":{\"usage\":{\"inputTokens\":11,\"outputTokens\":4}}}\n",
        )));
        let torn = frame("{\"type\":\"assistant/message\",\"seq\":3,\"time\":1785015046000,\"data\":{\"usage\":{\"inputTokens\":9999}}}\n");
        bytes.extend(&torn[..torn.len() / 2]);
        std::fs::write(dir.join("session.v4.jsonl.zstd"), bytes).unwrap();
        let p = parse(&[root]);
        assert_eq!(p.events.len(), 1);
        assert_eq!((p.events[0].model.as_str(), counts(&p.events[0])), ("deepseek-v4-pro", (11, 4, 0, 0)));
        assert_eq!(p.skipped, 1);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_use_the_default_home_or_every_listed_dsh_home() {
        assert_eq!(roots(&Env::fake("/h", &[])), vec![PathBuf::from("/h/.dsh/sessions")]);
        assert_eq!(roots(&Env::fake("/h", &[("DSH_HOME", "/a, ,/b")])), vec![PathBuf::from("/a/sessions"), PathBuf::from("/b/sessions")]);
    }
}
