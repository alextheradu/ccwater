//! Codex: rollouts under `$CODEX_HOME/{sessions,archived_sessions}`, `.jsonl` or `.jsonl.zst`.
//!
//! The accounting rules are ported from ccusage's Codex adapter (MIT). One request is one
//! `event_msg` / `token_count` line. Automatic compactions are `token_usage_record` lines
//! whose response a `compacted` line names. A forked or spawned session starts with a copy of
//! its parent's history, which must not count twice.

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "codex";

/// ccusage's name for usage logged before any model was (early Codex sessions).
const FALLBACK_MODEL: &str = "gpt-5";

/// `sessions` and `archived_sessions` of every Codex home. CODEX_HOME (comma-separated)
/// overrides `~/.codex`.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    let homes = env.list("CODEX_HOME").filter(|homes| !homes.is_empty());
    let homes = homes.unwrap_or_else(|| env.home_dirs(&[".codex"]));
    homes.iter().flat_map(|home| [home.join("sessions"), home.join("archived_sessions")]).collect()
}

/// Read every rollout once, drop what forks replay, then settle copies across files.
// shortcut: saved `codex exec --json` output (top-level `usage` lines, and the `prompt_tokens`
// style aliases they use) is not read, only rollouts; upgrade if users keep such files in a
// Codex home.
pub fn parse(roots: &[PathBuf]) -> Parsed {
    let mut parsed = Parsed::default();
    let read = |path: &Path| {
        let mut skipped = 0;
        (Rollout::read(path, &mut skipped), skipped)
    };
    let rollouts: Vec<Rollout> = common::par_map(&rollout_files(roots), read)
        .into_iter()
        .map(|(rollout, skipped)| {
            parsed.skipped += skipped;
            rollout
        })
        .collect();
    let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, rollout) in rollouts.iter().enumerate() {
        if let Some(id) = &rollout.id {
            by_id.entry(id).or_default().push(index);
        }
    }

    // Requests carry no id of their own, so a copy in another file (an archived rollout, a
    // fork whose replay kept the original timestamps) is recognised by its signature and by
    // its position among identical requests in its own file.
    let mut requests: Vec<(UsageEvent, Option<(String, u32)>)> = Vec::new();
    let mut copies: HashMap<String, Copies> = HashMap::new();
    for (index, rollout) in rollouts.iter().enumerate() {
        let parent = rollout.parent.as_deref().and_then(|id| by_id.get(id)?.iter().find(|&&other| other != index));
        let parent = parent.and_then(|&other| rollouts.get(other)); // a missing parent filters nothing
        let mut in_rollout: HashMap<String, (u32, u32)> = HashMap::new();
        for event in rollout.own_events(parent) {
            let mut out = UsageEvent { project: rollout.cwd.clone(), ..event.usage_event(rollout.local) };
            if let Some(id) = &event.response_id {
                out.dedupe_key = Some(format!("response:{id}"));
                requests.push((out, None));
                continue;
            }
            let signature = event.signature();
            let (total, recordless) = in_rollout.entry(signature.clone()).or_default();
            let seen = copies.entry(signature.clone()).or_default();
            *total += 1;
            seen.in_rollout = seen.in_rollout.max(*total);
            if let Some(id) = &event.record_id {
                seen.records.insert(id);
                out.dedupe_key = Some(format!("record:{id}|{signature}"));
                requests.push((out, None));
            } else {
                *recordless += 1;
                seen.recordless = seen.recordless.max(*recordless);
                out.dedupe_key = Some(format!("request:{}|{signature}", *recordless - 1));
                requests.push((out, Some((signature, *recordless - 1))));
            }
        }
    }
    // A request that one file names by usage record and another holds without records is one
    // request. Requests beyond what the distinct records can account for are kept.
    // shortcut: ccusage also counts a fork's request separately from an ancestor's when both
    // have the same millisecond, model and counts; here they collapse into one. Upgrade (port
    // its fork-depth settlement) if such twins show up in real logs.
    requests.retain(|(_, recordless)| {
        let Some((signature, ordinal)) = recordless else { return true };
        let Some(seen) = copies.get(signature) else { return true };
        let named = u32::try_from(seen.records.len()).unwrap_or(u32::MAX);
        *ordinal >= seen.recordless.saturating_sub(seen.in_rollout.saturating_sub(named))
    });
    parsed.events = requests.into_iter().map(|(event, _)| event).collect();
    parsed
}

/// What is known about one request signature across all rollouts.
#[derive(Default)]
struct Copies<'a> {
    /// Distinct usage records that name a request with this signature.
    records: HashSet<&'a str>,
    /// Most requests without a record that any one rollout holds.
    recordless: u32,
    /// Most requests, with or without a record, that any one rollout holds.
    in_rollout: u32,
}

/// Rollout files in reading order. The same rollout can exist twice in one home: plain and
/// compressed (Codex restores the plain file before deleting the compressed one, so plain
/// wins), or at the same relative path in both directories (the active `sessions` copy wins).
fn rollout_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for root in roots {
        let named = |name: &str| root.file_name().is_some_and(|n| n == name);
        let home = root.parent().filter(|_| named("sessions") || named("archived_sessions"));
        // Like ccusage, read a home that has neither directory as a directory of rollouts.
        let dir = match home {
            Some(home) if named("sessions") && !root.is_dir() && !home.join("archived_sessions").is_dir() => home,
            _ => root.as_path(),
        };
        let name = |path: &Path| path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        // Sorted, so `x.jsonl` comes before `x.jsonl.zst`.
        // shortcut: `common::files` does not follow symlinks below a root and ccusage does;
        // upgrade there if someone links session directories into a Codex home.
        for path in common::files(&[dir.to_path_buf()], |p| name(p).ends_with(".jsonl") || name(p).ends_with(".jsonl.zst")) {
            let relative = path.strip_prefix(dir).unwrap_or(&path);
            let plain = if name(&path).ends_with(".zst") { relative.with_extension("") } else { relative.to_path_buf() };
            if seen.insert((home.unwrap_or(root).to_path_buf(), plain)) {
                found.push(path);
            }
        }
    }
    found
}

/// A field that reads as absent when it has an unexpected shape, as in ccusage. Only fields
/// named in these structs are ever built, so large payloads are skipped without allocation.
#[derive(Default)]
struct Lossy<T>(Option<T>);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Lossy<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Lossy(serde_json::from_value(Value::deserialize(deserializer)?).ok()))
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Line {
    #[serde(rename = "type")]
    kind: Lossy<String>,
    timestamp: Lossy<Value>,
    payload: Option<Payload>,
}

/// The union of the payload fields this module reads, across line types.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Payload {
    #[serde(rename = "type")]
    kind: Lossy<String>,
    model: Lossy<String>,
    model_name: Lossy<String>,
    metadata: Lossy<Value>,
    // token_count
    info: Lossy<Info>,
    // token_usage_record, compacted, thread_settings_applied
    response_id: Lossy<String>,
    compaction_response_id: Lossy<String>,
    thread_id: Lossy<String>,
    usage: Lossy<Value>,
    thread_token_usage: Lossy<Value>,
    // session_meta
    id: Lossy<String>,
    forked_from_id: Lossy<String>,
    history_base: Lossy<Value>,
    source: Lossy<Value>,
    model_provider: Lossy<String>,
    cwd: Lossy<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Info {
    last_token_usage: Lossy<Value>,
    total_token_usage: Lossy<Value>,
    model: Lossy<String>,
    model_name: Lossy<String>,
    metadata: Lossy<Value>,
}

fn text(field: &Lossy<String>) -> Option<&str> {
    field.0.as_deref().map(str::trim).filter(|text| !text.is_empty())
}

fn logged_model(model: &Lossy<String>, name: &Lossy<String>, metadata: &Lossy<Value>) -> Option<String> {
    let metadata = || metadata.0.as_ref()?.get("model")?.as_str().map(str::trim).filter(|m| !m.is_empty());
    text(model).or(text(name)).or_else(metadata).map(str::to_string)
}

/// RFC 3339 text, or seconds or milliseconds since the epoch.
fn instant(value: Option<&Value>) -> Option<DateTime<Utc>> {
    match value? {
        Value::String(text) => DateTime::parse_from_rfc3339(text.trim()).ok().map(|at| at.to_utc()),
        Value::Number(number) => {
            let number = i64::try_from(number.as_u64()?).ok()?;
            if number > 10_000_000_000 { common::from_ms(number) } else { common::from_secs(number) }
        }
        _ => None,
    }
}

/// Token counts as Codex logs them: `cached` and `cache_write` are parts of `input`,
/// `reasoning` is part of `output`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Usage {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    total: u64,
}

impl Usage {
    /// Ok(None) when absent or not an object, Err when a count is itself an object or array.
    fn decode(field: &Lossy<Value>) -> Result<Option<Usage>, ()> {
        let Some(map) = field.0.as_ref().and_then(Value::as_object) else { return Ok(None) };
        let count = |name: &str| match map.get(name) {
            Some(Value::Object(_) | Value::Array(_)) => Err(()),
            Some(Value::String(text)) => Ok(text.trim().parse().ok()),
            other => Ok(other.and_then(Value::as_u64)),
        };
        let (input, output) = (count("input_tokens")?.unwrap_or(0), count("output_tokens")?.unwrap_or(0));
        let usage = Usage {
            input,
            cached: count("cached_input_tokens")?.unwrap_or(0),
            cache_write: count("cache_write_input_tokens")?.unwrap_or(0),
            output,
            reasoning: count("reasoning_output_tokens")?.unwrap_or(0),
            // Old logs omit the total or leave it at zero.
            total: count("total_tokens")?.filter(|total| *total > 0).unwrap_or(input.saturating_add(output)),
        };
        Ok(Some(usage.normalized()))
    }

    fn normalized(mut self) -> Usage {
        self.cached = self.cached.min(self.input);
        self.cache_write = self.cache_write.min(self.input - self.cached);
        self
    }

    fn minus(self, earlier: Option<Usage>) -> Usage {
        let earlier = earlier.unwrap_or_default();
        Usage {
            input: self.input.saturating_sub(earlier.input),
            cached: self.cached.saturating_sub(earlier.cached),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
            output: self.output.saturating_sub(earlier.output),
            reasoning: self.reasoning.saturating_sub(earlier.reasoning),
            total: self.total.saturating_sub(earlier.total),
        }
        .normalized()
    }

    fn is_empty(self) -> bool {
        self.input == 0 && self.output == 0 && self.reasoning == 0
    }
}

struct Event {
    at: DateTime<Utc>,
    model: String,
    usage: Usage,
    /// Set on compaction usage: the response a `token_usage_record` and a `compacted` line share.
    response_id: Option<String>,
    /// Set on a request whose `token_count` reports the usage record just before it.
    record_id: Option<String>,
}

impl Event {
    fn signature(&self) -> String {
        let Usage { input, cached, cache_write, output, reasoning, total } = self.usage;
        format!("{}|{input}|{cached}|{cache_write}|{output}|{reasoning}|{total}|{}", self.at.timestamp_millis(), self.model)
    }

    fn usage_event(&self, local: bool) -> UsageEvent {
        let Usage { input, cached, cache_write, output, reasoning, .. } = self.usage;
        UsageEvent {
            input: input.saturating_sub(cached).saturating_sub(cache_write),
            output,
            cache_read: cached,
            cache_write,
            reasoning,
            local,
            ..UsageEvent::new(PROVIDER, self.model.as_str(), self.at)
        }
    }
}

/// Everything one rollout file says, before fork replay is removed.
#[derive(Default)]
struct Rollout {
    id: Option<String>,
    /// The session whose history this rollout copied when it was forked or spawned.
    parent: Option<String>,
    forked_at: Option<DateTime<Utc>>,
    /// A spawned subagent, which inherits no `token_usage_record` lines, unlike a user fork.
    spawned: bool,
    local: bool,
    /// Working directory the session started in.
    cwd: Option<String>,
    events: Vec<Event>,
    // Where a fork's thread markers put its boundary, as positions in `events`: the first
    // marker naming the fork itself, the first naming another thread before that, and the
    // first usage record that settles which leading requests can still be replay.
    own_start: Option<usize>,
    foreign_start: Option<usize>,
    settled: Option<usize>,
    /// Compaction responses recorded here, with the record's time.
    compactions: HashMap<String, DateTime<Utc>>,
}

/// What reading a rollout carries from line to line.
#[derive(Default)]
struct Reading {
    totals: Option<Usage>,
    model: Option<String>,
    compacted: HashSet<String>,
    /// Usage records not yet claimed by a `compacted` line or a token_count, each with the
    /// thread total it reported.
    pending: HashMap<String, (Event, Option<Usage>)>,
    claimed: HashSet<String>,
    latest_record: Option<String>,
    record_awaits_count: bool,
    record_times: HashMap<String, DateTime<Utc>>,
}

impl Rollout {
    fn read(path: &Path, skipped: &mut usize) -> Rollout {
        let mut rollout = Rollout::default();
        let mut reading = Reading::default();
        let (mut first, mut bad) = (true, 0);
        let torn = common::read_lines(path, |line| {
            if line.trim().is_empty() {
                return;
            }
            let Ok(Line { kind, timestamp, payload }) = serde_json::from_str(line) else {
                bad += 1;
                return;
            };
            let payload = payload.unwrap_or_default();
            let at = instant(timestamp.0.as_ref());
            let is_first = std::mem::take(&mut first);
            match (text(&kind).unwrap_or(""), text(&payload.kind).unwrap_or("")) {
                // Later ones are the parent's, copied into a fork.
                ("session_meta", _) if is_first => rollout.adopt(path, &payload, at),
                ("turn_context", _) => {
                    if let Some(model) = logged_model(&payload.model, &payload.model_name, &payload.metadata) {
                        reading.model = Some(model);
                    }
                }
                ("compacted", _) => reading.compacted(&payload, &mut rollout.events),
                ("token_usage_record", _) => {
                    rollout.marker(true, &payload);
                    bad += reading.record(&payload, at, &mut rollout.events);
                }
                ("event_msg", "thread_settings_applied") => rollout.marker(false, &payload),
                ("event_msg", "token_count") => bad += reading.token_count(&payload, at, &mut rollout.events),
                _ => {}
            }
        });
        *skipped += bad + torn;
        reading.record_times.retain(|id, _| reading.compacted.contains(id));
        rollout.compactions = reading.record_times;
        rollout
    }

    fn adopt(&mut self, path: &Path, meta: &Payload, at: Option<DateTime<Utc>>) {
        let spawn_parent = || meta.source.0.as_ref()?.pointer("/subagent/thread_spawn/parent_thread_id")?.as_str();
        let spawn_parent = spawn_parent().map(str::trim).filter(|id| !id.is_empty());
        self.id = text(&meta.id).map(str::to_string);
        self.cwd = text(&meta.cwd).map(str::to_string);
        self.forked_at = at;
        self.spawned = spawn_parent.is_some();
        let provider = text(&meta.model_provider).unwrap_or("").to_ascii_lowercase();
        self.local = provider == "oss" || common::is_local_provider(&provider); // `codex --oss` runs a local model
        // A fork that points at its parent's history (`history_base`), or a later rollout of
        // its own thread (`rollout-<time>-<thread>_<rollout>`), holds no copied requests.
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ids = name.trim_end_matches(".zst").trim_end_matches(".jsonl").strip_prefix("rollout-").and_then(|n| n.get(20..));
        let continues_thread = ids.and_then(|ids| ids.split_once('_')).is_some_and(|(thread, rollout)| {
            is_uuid(thread) && is_uuid(rollout) && thread != rollout && self.id.as_deref() == Some(thread)
        });
        let copies_history = !meta.history_base.0.as_ref().is_some_and(Value::is_object) && !continues_thread;
        self.parent = text(&meta.forked_from_id).or(spawn_parent).filter(|_| copies_history).map(str::to_string);
    }

    /// Codex 0.152+ stamps settings lines and usage records with the thread that wrote them,
    /// and copied lines keep their original thread. The fork's own usage starts at the first
    /// marker naming it; a settings line without a thread proves nothing.
    fn marker(&mut self, is_record: bool, payload: &Payload) {
        if self.parent.is_none() || self.settled.is_some() {
            return;
        }
        let (thread, here) = (text(&payload.thread_id), self.events.len());
        if thread.is_some() && thread == self.id.as_deref() {
            self.own_start.get_or_insert(here);
            if is_record {
                self.settled = Some(here);
            }
        } else if is_record && thread.is_none() && self.spawned {
            self.settled = Some(here);
        } else if thread.is_some() && self.id.is_some() && self.own_start.is_none() {
            self.foreign_start.get_or_insert(here);
        }
    }

    /// The events this rollout adds on top of the history it copied from `parent`.
    /// Timestamps are not compared: Codex restamps replayed lines.
    fn own_events(&self, parent: Option<&Rollout>) -> Vec<&Event> {
        let before_fork = |at: DateTime<Utc>| self.forked_at.is_none_or(|fork| at <= fork);
        let window = self.own_start.or(self.settled).unwrap_or(self.events.len());
        // Between a marker of another thread and the first own marker, lines are copies even
        // when the parent rollout is gone. Before that, nothing proves it, so they count.
        let copied = match (self.foreign_start, self.own_start) {
            (Some(foreign), Some(own)) => foreign..own,
            _ => 0..0,
        };
        fn requests(rollout: &Rollout, upto: usize) -> Vec<&Event> {
            rollout.events.iter().take(upto).filter(|event| event.response_id.is_none()).collect()
        }
        let history: Vec<Usage> = parent.map_or(Vec::new(), |parent| {
            requests(parent, usize::MAX).iter().take_while(|event| before_fork(event.at)).map(|event| event.usage).collect()
        });
        let leading: Vec<Usage> = requests(self, window).iter().take(history.len()).map(|event| event.usage).collect();
        let mut replayed = replayed_len(&history, &leading);
        let own = self.events.iter().enumerate().filter(|(position, event)| match &event.response_id {
            // A compaction the parent already recorded before the fork, even where the parent
            // counted it through a token_count instead.
            Some(id) => !parent.is_some_and(|parent| parent.compactions.get(id).is_some_and(|at| before_fork(*at))),
            None if *position < window && replayed > 0 => {
                replayed -= 1;
                false
            }
            None => !copied.contains(position),
        });
        own.map(|(_, event)| event).collect()
    }
}

impl Reading {
    /// Each handler returns how many records it rejected (0 or 1).
    fn token_count(&mut self, payload: &Payload, at: Option<DateTime<Utc>>, events: &mut Vec<Event>) -> usize {
        let info = payload.info.0.as_ref();
        let last = info.map_or(Ok(None), |info| Usage::decode(&info.last_token_usage));
        let total = info.map_or(Ok(None), |info| Usage::decode(&info.total_token_usage));
        let malformed = last.is_err() || total.is_err();
        let (last, total) = (last.ok().flatten(), total.ok().flatten());
        // Codex repeats a token_count when nothing new was sent: the cumulative total stands still.
        let advanced = total.is_none_or(|total| self.totals != Some(total));
        let delta = last.filter(|_| advanced).or_else(|| total.map(|total| total.minus(self.totals)));
        // The baseline moves even when the record is rejected below, so its usage is not
        // shifted into the next cumulative-only delta.
        self.totals = total.or(self.totals);
        if malformed {
            return 1;
        }
        let record_awaits_count = advanced && std::mem::take(&mut self.record_awaits_count);
        let Some(at) = at else { return usize::from(last.is_some() || total.is_some()) };
        let Some(usage) = delta.filter(|usage| !usage.is_empty()) else { return 0 };

        // A local compaction logs its usage record, then a token_count that already includes
        // it, then the `compacted` line. Claim the record here so it is not added again, and
        // let it name this request. Remote compactions skip the token_count.
        let mut record_id = None;
        if advanced
            && let Some(id) = &self.latest_record
            && self.pending.get(id).is_some_and(|(record, thread_total)| {
                record.usage == usage || thread_total.zip(total).is_some_and(|(recorded, total)| recorded == total)
            })
        {
            record_id = record_awaits_count.then(|| id.clone());
            self.pending.remove(id);
            self.claimed.insert(id.clone());
        }

        let info_model = || info.and_then(|info| logged_model(&info.model, &info.model_name, &info.metadata));
        if let Some(model) = logged_model(&payload.model, &payload.model_name, &payload.metadata).or_else(info_model) {
            self.model = Some(model);
        }
        let model = self.model.get_or_insert_with(|| FALLBACK_MODEL.to_string()).clone();
        events.push(Event { at, model, usage, response_id: None, record_id });
        0
    }

    fn record(&mut self, payload: &Payload, at: Option<DateTime<Utc>>, events: &mut Vec<Event>) -> usize {
        let Some(id) = text(&payload.response_id).map(str::to_string) else { return 0 };
        if self.claimed.contains(&id) {
            return 0;
        }
        let (Ok(usage), Ok(thread_total)) = (Usage::decode(&payload.usage), Usage::decode(&payload.thread_token_usage)) else {
            return 1;
        };
        let Some(usage) = usage else { return 0 };
        let Some(at) = at else { return 1 };
        if usage.is_empty() {
            return 0;
        }
        self.record_times.entry(id.clone()).or_insert(at);
        // The record's own model, when it has one, does not become the session's.
        let model = logged_model(&payload.model, &payload.model_name, &payload.metadata).or_else(|| self.model.clone());
        let model = model.unwrap_or_else(|| FALLBACK_MODEL.to_string());
        let event = Event { at, model, usage, response_id: Some(id.clone()), record_id: None };
        self.latest_record = Some(id.clone());
        self.record_awaits_count = true;
        if self.compacted.contains(&id) {
            self.claimed.insert(id);
            events.push(event);
        } else {
            self.pending.entry(id).or_insert((event, thread_total));
        }
        0
    }

    fn compacted(&mut self, payload: &Payload, events: &mut Vec<Event>) {
        let Some(id) = text(&payload.compaction_response_id) else { return };
        self.compacted.insert(id.to_string());
        if let Some((event, _)) = self.pending.remove(id)
            && self.claimed.insert(id.to_string())
        {
            events.push(event);
        }
    }
}

/// How many leading requests of a fork repeat its parent's history: the longest run equal to
/// the start of that history, or to its end (a fork taken after the parent compacted copies
/// only the tail).
fn replayed_len(history: &[Usage], leading: &[Usage]) -> usize {
    let prefix = history.iter().zip(leading).take_while(|(theirs, ours)| theirs == ours).count();
    let tail = |len: &usize| leading.get(..*len).is_some_and(|run| history.ends_with(run));
    prefix.max((1..=leading.len()).rev().find(tail).unwrap_or(0))
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36 && text.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::{fixture, scratch};
    use crate::usage::{UsageEvent, dedupe};
    use std::fs;

    /// The two roots of a fake Codex home under `tests/fixtures/codex/`.
    fn home(name: &str) -> Vec<PathBuf> {
        let home = fixture("codex").join(name);
        vec![home.join("sessions"), home.join("archived_sessions")]
    }

    /// (input, output, cache_read, cache_write, reasoning) of one model's events in time order,
    /// after the shared dedupe.
    fn counts(events: &[UsageEvent], model: &str) -> Vec<(u64, u64, u64, u64, u64)> {
        let mut events = dedupe(events.to_vec());
        events.retain(|e| e.model == model);
        events.sort_by_key(|e| e.timestamp);
        events.iter().map(|e| (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)).collect()
    }

    fn inputs(events: &[UsageEvent], model: &str) -> Vec<u64> {
        counts(events, model).iter().map(|c| c.0).collect()
    }

    /// One request line for rollouts built in a scratch directory.
    fn request(second: u8, input: u64) -> String {
        format!(
            r#"{{"timestamp":"2026-04-01T00:00:{second:02}.000Z","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":{input},"output_tokens":1}}}}}}}}"#
        )
    }

    fn write(path: PathBuf, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match path.extension().is_some_and(|e| e == "zst") {
            true => fs::write(path, zstd::stream::encode_all(body.as_bytes(), 3).unwrap()).unwrap(),
            false => fs::write(path, body).unwrap(),
        }
    }

    #[test]
    fn the_session_cwd_becomes_the_project() {
        let events = parse(&home("fork")).events;
        assert!(events.iter().any(|e| e.model == "gpt-test-a"));
        assert!(events.iter().filter(|e| e.model == "gpt-test-a").all(|e| e.project.as_deref() == Some("/work/demo")));
    }

    #[test]
    fn per_turn_usage_is_mapped_with_cached_and_cache_write_taken_out_of_input() {
        let p = parse(&home("basic"));
        assert_eq!(counts(&p.events, "gpt-test-a"), [(200, 120, 800, 0, 40)]);
        assert_eq!(counts(&p.events, "gpt-test-b")[0], (150, 30, 100, 50, 10));
        assert!(p.events.iter().all(|e| e.provider == "codex"));
    }

    #[test]
    fn model_is_the_latest_turn_context_or_logged_model_with_gpt_5_before_any() {
        let p = parse(&home("basic"));
        assert_eq!(counts(&p.events, "gpt-5"), [(50, 5, 0, 0, 0)]);
        assert_eq!(inputs(&p.events, "gpt-test-c"), [10, 20]); // info.model sticks for later turns
    }

    #[test]
    fn cumulative_only_counts_are_diffed_against_the_last_total_even_an_undated_one() {
        // The undated record before it advanced the baseline, so its 100 tokens are not shifted here.
        assert_eq!(counts(&parse(&home("basic")).events, "gpt-test-b")[1], (200, 20, 100, 0, 10));
    }

    #[test]
    fn timestamps_are_rfc3339_strings_or_epoch_numbers() {
        let p = parse(&home("basic"));
        let at = |model: &str| -> Vec<String> {
            let mut times: Vec<_> = p.events.iter().filter(|e| e.model == model).map(|e| e.timestamp).collect();
            times.sort();
            times.iter().map(|t| t.to_rfc3339()).collect()
        };
        assert_eq!(at("gpt-test-a"), ["2026-01-02T03:04:10+00:00"]);
        assert_eq!(at("gpt-test-c"), ["2026-01-02T03:04:15+00:00", "2026-01-02T03:04:56+00:00"]);
    }

    #[test]
    fn null_info_and_repeated_totals_are_ignored_while_bad_lines_are_counted() {
        let p = parse(&home("basic"));
        assert_eq!(p.events.len(), 7);
        assert_eq!(p.skipped, 2); // `{not json` and the token_count dated "yesterday"
    }

    #[test]
    fn sessions_of_a_local_model_provider_are_flagged_local() {
        let p = parse(&home("basic"));
        let local: Vec<_> = p.events.iter().filter(|e| e.local).map(|e| (e.model.as_str(), e.input)).collect();
        assert_eq!(local, [("qwen-test", 400)]);
    }

    #[test]
    fn compaction_usage_counts_once_when_its_record_meets_a_compacted_marker() {
        let p = parse(&home("compaction"));
        // resp_local is already inside the token_count after it; resp_early has no model of its own.
        assert_eq!(counts(&p.events, "gpt-test-a"), [(100, 50, 400, 0, 5), (300, 30, 0, 0, 0)]);
        assert_eq!(counts(&p.events, "gpt-test-compact"), [(500, 200, 1500, 0, 20)]);
        assert_eq!((p.events.len(), p.skipped), (3, 0)); // resp_plain was never compacted
    }

    #[test]
    fn an_archived_copy_of_a_rollout_adds_nothing_with_or_without_its_records() {
        let sessions = home("compaction").remove(0);
        let name = "rollout-2026-01-05T00-00-00-bbbbbbbb-0000-4000-8000-000000000001.jsonl";
        let original = fs::read_to_string(sessions.join("2026/01/05").join(name)).unwrap();
        let recordless: Vec<&str> = original.lines().filter(|l| !l.contains("token_usage_record")).collect();
        for (case, body) in [("same", original.clone()), ("recordless", recordless.join("\n"))] {
            let archived = scratch(&format!("codex-archived-{case}")).join("archived_sessions");
            write(archived.join(name), &body);
            for roots in [[sessions.clone(), archived.clone()], [archived.clone(), sessions.clone()]] {
                let events = dedupe(parse(&roots).events);
                assert_eq!(events.len(), 3, "{case}");
                assert_eq!(events.iter().map(|e| e.input).sum::<u64>(), 900, "{case}");
            }
        }
    }

    #[test]
    fn a_fork_counts_only_what_it_sent_after_the_history_it_replays() {
        let p = parse(&home("fork"));
        assert_eq!(inputs(&p.events, "gpt-test-a"), [1000, 1000, 4000, 500]); // the parent, once
        assert_eq!(inputs(&p.events, "gpt-test-f1"), [700]); // prefix replayed, parent compaction copied
        assert_eq!(inputs(&p.events, "gpt-test-f4"), [900]); // tail of the parent's history replayed
        assert_eq!((dedupe(p.events).len(), p.skipped), (9, 0));
    }

    #[test]
    fn a_spawned_subagents_first_usage_record_ends_the_replayed_history() {
        assert_eq!(inputs(&parse(&home("fork")).events, "gpt-test-f2"), [1000]);
    }

    #[test]
    fn without_the_parent_rollout_only_usage_between_thread_markers_is_dropped() {
        assert_eq!(inputs(&parse(&home("fork")).events, "gpt-test-f3"), [111, 333]);
    }

    #[test]
    fn forks_that_reference_history_instead_of_copying_it_keep_all_their_usage() {
        let p = parse(&home("refs"));
        assert_eq!(inputs(&p.events, "gpt-test-physical"), [] as [u64; 0]);
        assert_eq!(inputs(&p.events, "gpt-test-reference"), [100]); // has `history_base`
        assert_eq!(inputs(&p.events, "gpt-test-segment"), [100]); // `<thread>_<rollout>` file name
        assert_eq!(p.events.len(), 3);
    }

    #[test]
    fn plain_beats_zst_and_sessions_beats_archived_for_the_same_rollout() {
        let home = scratch("codex-precedence");
        write(home.join("sessions/2026/04/01/r.jsonl"), &request(1, 10));
        write(home.join("sessions/2026/04/01/r.jsonl.zst"), &request(2, 20));
        write(home.join("archived_sessions/2026/04/01/r.jsonl.zst"), &request(3, 30));
        write(home.join("archived_sessions/only.jsonl.zst"), &request(4, 40));
        write(home.join("archived_sessions/notes.zst"), &request(5, 50)); // not a rollout
        let p = parse(&[home.join("sessions"), home.join("archived_sessions")]);
        assert_eq!(inputs(&p.events, "gpt-5"), [10, 40]);
        assert_eq!(p.skipped, 0);
    }

    #[test]
    fn a_home_without_session_directories_is_read_directly() {
        let home = scratch("codex-direct");
        write(home.join("saved/r.jsonl"), &request(1, 5));
        assert_eq!(inputs(&parse(&roots(&Env::fake("/h", &[("CODEX_HOME", home.to_str().unwrap())]))).events, "gpt-5"), [5]);
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here/sessions"), PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_are_both_session_directories_of_dot_codex_or_of_each_listed_codex_home() {
        let default = ["/home/me/.codex/sessions", "/home/me/.codex/archived_sessions"].map(PathBuf::from);
        assert_eq!(roots(&Env::fake("/home/me", &[])), default);
        assert_eq!(roots(&Env::fake("/home/me", &[("CODEX_HOME", " , ")])), default);
        assert_eq!(
            roots(&Env::fake("/home/me", &[("CODEX_HOME", "/a, /b")])),
            ["/a/sessions", "/a/archived_sessions", "/b/sessions", "/b/archived_sessions"].map(PathBuf::from)
        );
    }
}
