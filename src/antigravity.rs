//! Antigravity: SQLite conversation databases (`*.db`) whose `gen_metadata` and `steps` tables
//! hold protobuf blobs with per-request usage. Accounting rules ported from ccusage's
//! antigravity adapter (MIT). The `.pb` files next to the databases are not read (ccusage does
//! not read them either).

use crate::common::{self, Env};
use crate::usage::{Parsed, UsageEvent};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const PROVIDER: &str = "antigravity";

const DEFAULT_MODEL: &str = "gemini-internal-model";
const PLACEHOLDER_PREFIX: &str = "model_placeholder_m";
const UNKNOWN_ID_PREFIX: &str = "antigravity-model-";

/// ANTIGRAVITY_DATA_DIR (comma-separated) replaces the defaults. Each entry may be a
/// `conversations` directory or its parent: `parse` resolves that.
pub fn roots(env: &Env) -> Vec<PathBuf> {
    env.list("ANTIGRAVITY_DATA_DIR").unwrap_or_else(|| {
        env.home_dirs(&[
            ".gemini/antigravity/conversations",
            ".gemini/antigravity-cli/conversations",
            ".gemini/antigravity-ide/conversations",
            ".gemini/antigravity-backup/conversations",
            ".gemini/antigravity-acp/conversations",
            ".config/antigravity/conversations",
        ])
    })
}

pub fn parse(roots: &[PathBuf]) -> Parsed {
    let dirs: Vec<PathBuf> = roots.iter().map(|root| Some(root.join("conversations")).filter(|d| d.is_dir()).unwrap_or_else(|| root.clone())).collect();
    let mut skipped = 0;
    let mut events = Vec::new();
    let mut seen = HashSet::new();
    for path in common::files(&dirs, |p| p.extension().is_some_and(|e| e == "db")) {
        if !seen.insert(std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone())) {
            continue; // the same file reached through a symlinked root
        }
        match read_db(&path, &mut skipped) {
            Ok(found) => events.extend(found),
            Err(Unreadable) => skipped += 1,
        }
    }
    let events = merge_copies(events).into_iter().map(|e| UsageEvent {
        input: e.input,
        output: e.total_output,
        cache_read: e.cache_read,
        cache_write: e.cache_write,
        reasoning: e.reasoning,
        ..UsageEvent::new(PROVIDER, e.model, e.timestamp)
    });
    Parsed { events: events.collect(), skipped }
}

/// A database or blob we cannot read. A database contributes only when all of it reads.
struct Unreadable;
type Read<T> = Result<T, Unreadable>;

/// One request as one table row saw it. The same request shows up in `gen_metadata`, in `steps`,
/// in retry lists and in copies of the database, so events carry identities to merge on.
struct Event {
    timestamp: DateTime<Utc>,
    /// 3 = the row's own time or a linked row's, 1 = the conversation's start.
    rank: u8,
    model: String,
    input: u64,
    visible: u64,
    cache_write: u64,
    cache_read: u64,
    reasoning: u64,
    total_output: u64,
    ids: Vec<String>,
}

#[derive(Default)]
struct Usage {
    model_id: Option<u64>,
    input: u64,
    total_output: u64,
    cache_write: u64,
    cache_read: u64,
    reasoning: u64,
    visible: u64,
    ids: Vec<String>,
}

impl Usage {
    fn counts(&self) -> [u64; 7] {
        [self.model_id.unwrap_or(0), self.input, self.total_output, self.cache_write, self.cache_read, self.reasoning, self.visible]
    }
}

/// A `gen_metadata` or `steps` row.
struct Row {
    model: Option<String>,
    model_id: Option<u64>,
    usage: Option<Usage>,
    retries: Vec<Usage>,
    timestamp: Option<DateTime<Utc>>,
    /// Identities for usage that carries no id of its own: the step(s) this row belongs to.
    row_ids: Vec<String>,
}

fn read_db(path: &Path, skipped: &mut usize) -> Read<Vec<Event>> {
    let db = common::open_ro(path).ok_or(Unreadable)?;
    let has = |table: &str| {
        let sql = "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1";
        db.query_row(sql, [table], |row| row.get::<_, i64>(0)).map(|n| n > 0).map_err(|_| Unreadable)
    };
    let blobs = |sql: &str| -> Read<Vec<(i64, Vec<u8>)>> {
        let mut statement = db.prepare(sql).map_err(|_| Unreadable)?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default())));
        rows.and_then(Iterator::collect).map_err(|_| Unreadable)
    };
    if !has("gen_metadata")? {
        // Other databases live here too (summaries, empty snapshots). Only one that looks like
        // a conversation in a layout we do not know is worth counting.
        return if has("steps")? || has("trajectory_metadata_blob")? { Err(Unreadable) } else { Ok(Vec::new()) };
    }
    let session = path.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown");

    let mut trajectory = None;
    if has("trajectory_metadata_blob")? {
        for (_, blob) in blobs("SELECT rowid, data FROM trajectory_metadata_blob ORDER BY rowid ASC")? {
            let time = bytes(&fields(&blob)?, 2).map(timestamp).transpose()?.flatten();
            trajectory = trajectory.or(time);
        }
    }
    let generations = blobs("SELECT idx, data FROM gen_metadata ORDER BY idx ASC")?;
    let generations = generations.iter().map(|(idx, blob)| generation_row(session, *idx, blob)).collect::<Read<Vec<Row>>>()?;
    let mut steps = Vec::new();
    if has("steps")? {
        for (idx, blob) in blobs("SELECT idx, metadata FROM steps WHERE metadata IS NOT NULL ORDER BY idx ASC")? {
            steps.push(step_row(session, idx, &blob)?);
        }
    }

    // Undated usage borrows the time of a dated row that shares one of its identities.
    let mut known: HashMap<String, (DateTime<Utc>, u8)> = HashMap::new();
    for row in steps.iter().chain(&generations) {
        let Some(time) = row.timestamp else { continue };
        let usage_ids = row.usage.iter().chain(&row.retries).flat_map(|u| &u.ids);
        for id in row.row_ids.iter().chain(usage_ids) {
            let entry = known.entry(id.clone()).or_insert((time, 3));
            entry.0 = entry.0.min(time);
        }
    }

    let mut events = Vec::new();
    let step_model = generations.iter().rev().find_map(|g| row_model(g.model.as_deref(), g.model_id));
    let mut generation_model = None;
    let rows = steps.into_iter().map(|s| (s, true)).chain(generations.into_iter().map(|g| (g, false)));
    for (row, is_step) in rows {
        let model = if is_step {
            row_model(row.model.as_deref(), row.model_id).or_else(|| step_model.clone())
        } else {
            // A generation without a model keeps the one of the generation before it.
            let own = row_model(row.model.as_deref(), row.model_id);
            let own = own.or_else(|| row.usage.as_ref().and_then(|u| u.model_id).and_then(model_from_id));
            generation_model = own.or(generation_model);
            generation_model.clone()
        };
        let primary = row.usage.into_iter().map(|u| (u, row.row_ids.as_slice()));
        for (usage, row_ids) in primary.chain(row.retries.into_iter().map(|u| (u, &[][..]))) {
            let context = Context { model: model.as_deref(), model_id: row.model_id, timestamp: row.timestamp, trajectory, row_ids };
            match event(usage, &context, &mut known) {
                Ok(found) => events.extend(found),
                Err(Unreadable) => *skipped += 1, // usage we cannot date
            }
        }
    }
    Ok(events)
}

struct Context<'a> {
    model: Option<&'a str>,
    model_id: Option<u64>,
    timestamp: Option<DateTime<Utc>>,
    trajectory: Option<DateTime<Utc>>,
    row_ids: &'a [String],
}

/// Ok(None) = no tokens, Err = tokens but no way to date them.
fn event(usage: Usage, cx: &Context, known: &mut HashMap<String, (DateTime<Utc>, u8)>) -> Read<Option<Event>> {
    if usage.counts().iter().skip(1).all(|n| *n == 0) {
        return Ok(None);
    }
    let ids = if usage.ids.is_empty() { cx.row_ids.to_vec() } else { usage.ids };
    let linked = || ids.iter().chain(cx.row_ids).find_map(|id| known.get(id).copied());
    let dated = cx.timestamp.map(|t| (t, 3)).or_else(linked).or(cx.trajectory.map(|t| (t, 1)));
    let (timestamp, rank) = dated.ok_or(Unreadable)?;

    // Three overlapping counters: a total, the visible part and the reasoning part. Any of them
    // can be missing, so take whichever reading is largest.
    let total_output = usage.total_output.max(usage.visible.saturating_add(usage.reasoning));
    let visible = usage.visible.max(total_output.saturating_sub(usage.reasoning));
    let reasoning = usage.reasoning.max(total_output.saturating_sub(visible));

    // The usage's own model id beats the row's model, unless only the row's resolves to a name.
    let by_id = usage.model_id.and_then(model_from_id);
    let by_row = cx.model.and_then(normalize);
    let same_id = cx.model_id == usage.model_id;
    let model = (by_id.clone().filter(|m| resolution(m) == 2))
        .or_else(|| by_row.clone().filter(|m| same_id && resolution(m) == 2))
        .or(by_id)
        .or(by_row)
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    for id in &ids {
        let better = known.get(id).is_none_or(|(old, old_rank)| rank > *old_rank || (rank == *old_rank && timestamp < *old));
        if better {
            known.insert(id.clone(), (timestamp, rank));
        }
    }
    Ok(Some(Event { timestamp, rank, model, input: usage.input, visible, cache_write: usage.cache_write, cache_read: usage.cache_read, reasoning, total_output, ids }))
}

/// Fold events that share an identity into one, across tables and across database copies
/// (Antigravity keeps the same conversation under several install directories).
fn merge_copies(events: Vec<Event>) -> Vec<Event> {
    let mut slots: Vec<Option<Event>> = Vec::new();
    let mut slot_of: HashMap<String, usize> = HashMap::new();
    for event in events {
        let mut hits: Vec<usize> = event.ids.iter().filter_map(|id| slot_of.get(id).copied()).collect();
        hits.sort_unstable();
        hits.dedup();
        let target = hits.first().copied().unwrap_or(slots.len());
        // One event can bridge several earlier ones: fold them all into the first.
        let earlier: Vec<Event> = hits.iter().filter_map(|i| slots.get_mut(*i)?.take()).collect();
        let mut parts = earlier.into_iter().chain([event]);
        let Some(mut merged) = parts.next() else { continue };
        parts.for_each(|part| absorb(&mut merged, part));
        for id in &merged.ids {
            slot_of.insert(id.clone(), target);
        }
        match slots.get_mut(target) {
            Some(slot) => *slot = Some(merged),
            None => slots.push(Some(merged)),
        }
    }
    slots.into_iter().flatten().collect()
}

/// Copies can be at different stages of the same request, so keep the largest of each counter.
fn absorb(target: &mut Event, copy: Event) {
    target.input = target.input.max(copy.input);
    target.visible = target.visible.max(copy.visible);
    target.cache_write = target.cache_write.max(copy.cache_write);
    target.cache_read = target.cache_read.max(copy.cache_read);
    target.reasoning = target.reasoning.max(copy.reasoning);
    target.total_output = target.total_output.max(copy.total_output).max(target.visible.saturating_add(target.reasoning));
    if resolution(&copy.model) > resolution(&target.model) {
        target.model = copy.model;
    }
    if copy.rank > target.rank || (copy.rank == target.rank && copy.timestamp < target.timestamp) {
        target.timestamp = copy.timestamp;
        target.rank = copy.rank;
    }
    for id in copy.ids {
        if !target.ids.contains(&id) {
            target.ids.push(id);
        }
    }
}

// ---- protobuf blobs --------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

type Fields<'a> = Vec<(u32, Value<'a>)>;

fn varint(blob: &mut &[u8]) -> Read<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = blob.split_first().ok_or(Unreadable)?;
        *blob = rest;
        let payload = u64::from(byte & 0x7f);
        if shift == 63 && payload > 1 {
            return Err(Unreadable);
        }
        value |= payload << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(Unreadable)
}

fn take<'a>(blob: &mut &'a [u8], len: u64) -> Read<&'a [u8]> {
    let (head, rest) = usize::try_from(len).ok().and_then(|len| blob.split_at_checked(len)).ok_or(Unreadable)?;
    *blob = rest;
    Ok(head)
}

fn fields(mut blob: &[u8]) -> Read<Fields<'_>> {
    let mut found = Vec::new();
    while !blob.is_empty() {
        let tag = varint(&mut blob)?;
        let number = u32::try_from(tag >> 3).ok().filter(|n| *n != 0).ok_or(Unreadable)?;
        let value = match tag & 7 {
            0 => Value::Varint(varint(&mut blob)?),
            1 => take(&mut blob, 8).map(|_| Value::Fixed)?,
            2 => {
                let len = varint(&mut blob)?;
                Value::Bytes(take(&mut blob, len)?)
            }
            5 => take(&mut blob, 4).map(|_| Value::Fixed)?,
            _ => return Err(Unreadable),
        };
        found.push((number, value));
    }
    Ok(found)
}

/// Last varint with this number (protobuf: the last scalar wins).
fn num(fields: &Fields, number: u32) -> Option<u64> {
    fields.iter().rev().find_map(|f| match f {
        (n, Value::Varint(v)) if *n == number => Some(*v),
        _ => None,
    })
}

fn all_bytes<'a>(fields: &Fields<'a>, number: u32) -> impl DoubleEndedIterator<Item = &'a [u8]> {
    fields.iter().filter_map(move |f| match f {
        (n, Value::Bytes(b)) if *n == number => Some(*b),
        _ => None,
    })
}

/// First sub-message with this number.
fn bytes<'a>(fields: &Fields<'a>, number: u32) -> Option<&'a [u8]> {
    all_bytes(fields, number).next()
}

fn text(fields: &Fields, number: u32) -> Option<String> {
    let last = all_bytes(fields, number).next_back()?;
    std::str::from_utf8(last).ok().filter(|s| !s.trim().is_empty()).map(str::to_string)
}

/// google.protobuf.Timestamp. Ok(None) when unset.
fn timestamp(blob: &[u8]) -> Read<Option<DateTime<Utc>>> {
    let f = fields(blob)?;
    let Some(secs) = num(&f, 1).and_then(|s| i64::try_from(s).ok()).filter(|s| *s > 0) else { return Ok(None) };
    let millis = num(&f, 2).unwrap_or(0).min(999_999_999) / 1_000_000;
    Ok(common::from_ms(secs.saturating_mul(1000).saturating_add(millis as i64)))
}

fn usage(blob: &[u8]) -> Read<Usage> {
    let f = fields(blob)?;
    let count = |number| num(&f, number).unwrap_or(0);
    // response id, provider-assigned message id, message id
    let ids = [(11, "response"), (12, "provider"), (7, "message")];
    Ok(Usage {
        model_id: num(&f, 1).filter(|id| *id != 0),
        input: count(2),
        total_output: count(3),
        cache_write: count(4),
        cache_read: count(5),
        reasoning: count(9),
        visible: count(10),
        ids: ids.iter().filter_map(|(number, kind)| Some(format!("{kind}:{}", text(&f, *number)?))).collect(),
    })
}

/// The row's own usage plus its retry attempts. Antigravity repeats the primary attempt in the
/// retry list, so one retry that mirrors it is dropped; distinct retries are real extra requests.
fn usages(f: &Fields, usage_field: u32, retry_field: u32) -> Read<(Option<Usage>, Vec<Usage>)> {
    let primary = bytes(f, usage_field).map(usage).transpose()?;
    let mut retries = Vec::new();
    for info in all_bytes(f, retry_field) {
        retries.extend(bytes(&fields(info)?, 2).map(usage).transpose()?);
    }
    if let Some(primary) = &primary {
        let mirrors = |retry: &Usage| retry.counts() == primary.counts() && retry.ids.iter().all(|id| primary.ids.contains(id));
        if let Some(position) = retries.iter().position(mirrors) {
            retries.remove(position);
        }
    }
    Ok((primary, retries))
}

fn generation_row(session: &str, idx: i64, blob: &[u8]) -> Read<Row> {
    let root = fields(blob)?;
    let chat = fields(bytes(&root, 1).ok_or(Unreadable)?)?;
    let (usage, retries) = usages(&chat, 4, 17)?;
    let timestamp = match bytes(&chat, 9) {
        Some(info) => bytes(&fields(info)?, 4).map(timestamp).transpose()?.flatten(),
        None => None,
    };
    // Field 2 lists the steps this generation produced, packed or one varint each.
    let mut step_indices = Vec::new();
    for (number, value) in &root {
        match value {
            Value::Varint(v) if *number == 2 => step_indices.push(*v),
            Value::Bytes(packed) if *number == 2 => {
                let mut packed = *packed;
                while !packed.is_empty() {
                    let Ok(v) = varint(&mut packed) else { break };
                    step_indices.push(v);
                }
            }
            _ => {}
        }
    }
    let row_ids = match step_indices.is_empty() {
        true => vec![format!("gen:{session}:{idx}")],
        false => step_indices.iter().filter(|i| i64::try_from(**i).is_ok()).map(|i| format!("step:{session}:{i}")).collect(),
    };
    Ok(Row { model: text(&chat, 19).or_else(|| text(&chat, 21)), model_id: num(&chat, 3).filter(|id| *id != 0), usage, retries, timestamp, row_ids })
}

fn step_row(session: &str, idx: i64, blob: &[u8]) -> Read<Row> {
    let f = fields(blob)?;
    let (usage, retries) = usages(&f, 9, 28)?;
    let info = bytes(&f, 24).map(fields).transpose()?.unwrap_or_default();
    let timestamp = bytes(&f, 8).or_else(|| bytes(&f, 1)).map(timestamp).transpose()?.flatten();
    Ok(Row {
        model: text(&info, 12).or_else(|| text(&info, 8)),
        model_id: num(&info, 1).filter(|id| *id != 0),
        usage,
        retries,
        timestamp,
        row_ids: vec![format!("step:{session}:{idx}")],
    })
}

// ---- model names -----------------------------------------------------------------------

fn row_model(model: Option<&str>, model_id: Option<u64>) -> Option<String> {
    model.filter(|m| !m.trim().is_empty()).map(str::to_string).or_else(|| model_id.and_then(model_from_id))
}

/// 2 = a real model name, 1 = an id we could not name, 0 = nothing known.
fn resolution(model: &str) -> u8 {
    match model {
        DEFAULT_MODEL => 0,
        m if m.starts_with(PLACEHOLDER_PREFIX) || m.starts_with(UNKNOWN_ID_PREFIX) => 1,
        _ => 2,
    }
}

fn model_from_id(id: u64) -> Option<String> {
    let name = match id {
        246 => "gemini-2.5-pro".to_string(),
        312 => "gemini-2.5-flash".to_string(),
        313 | 329 => "gemini-2.5-flash-thinking".to_string(),
        330 => "gemini-2.5-flash-lite".to_string(),
        281 | 282 => "claude-sonnet-4".to_string(),
        290 | 291 => "claude-opus-4".to_string(),
        333 | 334 => "claude-4.5-sonnet".to_string(),
        340 | 341 => "claude-4.5-haiku".to_string(),
        342 => "model_openai_gpt_oss_120b_medium".to_string(),
        1000.. => format!("{PLACEHOLDER_PREFIX}{}", id - 1000),
        _ => format!("{UNKNOWN_ID_PREFIX}{id}"),
    };
    normalize(&name)
}

/// ccusage's table of Antigravity display names, internal ids and placeholders (as of its
/// commit 68eb2c8). Names it does not know pass through unchanged.
fn normalize(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    // "Gemini 3.6 Flash (High)" keeps its effort level: those variants are priced apart.
    if let Some((base, rest)) = lower.split_once(" (")
        && let Some(effort) = rest.strip_suffix(')')
        && !base.contains('-')
        && ["high", "medium", "low"].contains(&effort)
    {
        let family = base.replace(' ', "-");
        if ["gemini-3.8-flash", "gemini-3.7-flash", "gemini-3.6-flash"].contains(&family.as_str()) {
            return Some(format!("{family}-{effort}"));
        }
    }
    let base = lower.split('(').next().unwrap_or(&lower).trim();
    let known = match base {
        "gemini 3.8 flash" | "gemini 3.8 flash thinking" => "gemini-3.8-flash",
        "gemini 3.7 flash" | "gemini 3.7 flash thinking" => "gemini-3.7-flash",
        "gemini 3.7 pro" | "gemini 3.7 pro thinking" => "gemini-3.7-pro",
        "gemini 3.6 flash" | "gemini 3 flash" => "gemini-3.6-flash",
        "gemini 3.6 pro" => "gemini-3.6-pro",
        "gemini 3 pro" | "gemini 3 pro thinking" => "gemini-3-pro",
        "gemini 2.5 flash" => "gemini-2.5-flash",
        "gemini 2.5 pro" => "gemini-2.5-pro",
        "gemini 2.0 flash" | "gemini 2 flash" => "gemini-2.0-flash",
        "gemini 2.0 pro" => "gemini-2.0-pro",
        "gemini 1.5 flash" => "gemini-1.5-flash",
        "gemini 1.5 pro" => "gemini-1.5-pro",
        "model_placeholder_m318" => "gemini-3.8-flash-high",
        "model_placeholder_m319" => "gemini-3.8-flash-medium",
        "model_placeholder_m320" => "gemini-3.8-flash-low",
        "model_placeholder_m298" => "gemini-3.7-flash-high",
        "model_placeholder_m299" => "gemini-3.7-flash-medium",
        "model_placeholder_m300" => "gemini-3.7-flash-low",
        "model_placeholder_m71" => "gemini-3.6-flash-high",
        "model_placeholder_m72" => "gemini-3.6-flash-medium",
        "model_placeholder_m73" => "gemini-3.6-flash-low",
        "model_placeholder_m417" | "model_placeholder_m418" | "model_placeholder_m419" => "gemini-4-argon",
        "model_placeholder_m402" => "claude-opus-5-5",
        "model_placeholder_m50" => "gemini-3.1-flash-lite",
        "model_placeholder_m26" => "claude-opus-4-6",
        "model_placeholder_m35" => "claude-sonnet-4-6",
        "model_placeholder_m36" | "model_placeholder_m37" | "model_placeholder_m16" => "gemini-3.1-pro",
        "model_placeholder_m18" | "model_placeholder_m84" | "model_placeholder_m47" => "gemini-3-flash-preview",
        "model_placeholder_m132" | "model_placeholder_m133" => "gemini-3.5-flash-high",
        "model_placeholder_m187" => "gemini-3.5-flash-extra-low",
        "model_placeholder_m20" => "gemini-3.5-flash-medium",
        "model_openai_gpt_oss_120b_medium" => "gpt-oss-120b-medium",
        "gemini-pro-default" | "gemini-pro-agent" => "gemini-3.1-pro",
        "gemini-3-flash-agent" | "gemini-3-flash-agent-a" | "gemini-3-flash-agent-b" | "gemini-3-flash-a" | "gemini-3-flash-b" => "gemini-3.5-flash-high",
        "gemini-3-flash-c" | "gemini-3-flash" => "gemini-3-flash-preview",
        "gemini-3.5-flash-low" => "gemini-3.5-flash-medium",
        "gemini-3.1-pro-high" | "gemini-3.1-pro-low" => "gemini-3.1-pro",
        "gemini-3-pro-high" | "gemini-3-pro-low" => "gemini-3-pro",
        "claude 3.7 sonnet" | "claude 3.7 sonnet thinking" => "claude-3-7-sonnet",
        "claude 3.5 sonnet" => "claude-3-5-sonnet",
        "claude 3.5 haiku" => "claude-3-5-haiku",
        "claude 3 opus" => "claude-3-opus",
        _ => {
            let dashed = base.replace(' ', "-");
            let named = ["gemini-", "claude-", "gpt-"].iter().any(|prefix| dashed.starts_with(prefix));
            return Some(if named { dashed } else { trimmed.to_string() });
        }
    };
    Some(known.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::scratch;
    use crate::usage::UsageEvent;
    use std::path::Path;

    const T0: u64 = 1_780_000_000;

    // A minimal protobuf writer: varint fields and length-delimited fields are all the format uses.
    fn varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn num(field: u64, v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        varint(field << 3, &mut out);
        varint(v, &mut out);
        out
    }

    fn msg(field: u64, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint((field << 3) | 2, &mut out);
        varint(body.len() as u64, &mut out);
        out.extend_from_slice(body);
        out
    }

    #[derive(Clone, Copy, Default)]
    struct U {
        model_id: u64,
        input: u64,
        total_output: u64,
        cache_write: u64,
        cache_read: u64,
        reasoning: u64,
        visible: u64,
        response: &'static str,
    }

    fn usage(u: U) -> Vec<u8> {
        let nums = [(1, u.model_id), (2, u.input), (3, u.total_output), (4, u.cache_write), (5, u.cache_read), (9, u.reasoning), (10, u.visible)];
        let mut out: Vec<u8> = nums.iter().filter(|(_, v)| *v > 0).flat_map(|(f, v)| num(*f, *v)).collect();
        if !u.response.is_empty() {
            out.extend(msg(11, u.response.as_bytes()));
        }
        out
    }

    fn ts(secs: u64) -> Vec<u8> {
        [num(1, secs), num(2, 500_000_000)].concat()
    }

    #[derive(Default)]
    struct Gen {
        model_id: u64,
        name: &'static str,
        usage: Option<U>,
        retries: Vec<U>,
        secs: u64,
        steps: Vec<u64>,
    }

    fn generation(g: Gen) -> Vec<u8> {
        let mut chat = Vec::new();
        if g.model_id > 0 {
            chat.extend(num(3, g.model_id));
        }
        chat.extend(g.usage.iter().flat_map(|u| msg(4, &usage(*u))));
        if g.secs > 0 {
            chat.extend(msg(9, &msg(4, &ts(g.secs))));
        }
        chat.extend(g.retries.iter().flat_map(|u| msg(17, &msg(2, &usage(*u)))));
        if !g.name.is_empty() {
            chat.extend(msg(19, g.name.as_bytes()));
        }
        let mut root = msg(1, &chat);
        if !g.steps.is_empty() {
            let mut packed = Vec::new();
            g.steps.iter().for_each(|s| varint(*s, &mut packed));
            root.extend(msg(2, &packed));
        }
        root
    }

    fn step(secs: u64, u: Option<U>) -> Vec<u8> {
        let mut out = if secs > 0 { msg(8, &ts(secs)) } else { Vec::new() };
        out.extend(u.iter().flat_map(|u| msg(9, &usage(*u))));
        out
    }

    /// Writes a conversation database with the real table and column names.
    fn db(path: &Path, gens: Vec<Vec<u8>>, steps: Vec<Vec<u8>>, trajectory_secs: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE gen_metadata (idx integer, data blob, size integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));
             CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0, status integer NOT NULL DEFAULT 0, metadata blob, step_payload blob, PRIMARY KEY (idx));
             CREATE TABLE trajectory_metadata_blob (id text DEFAULT 'main', data blob, PRIMARY KEY (id));",
        )
        .unwrap();
        for (i, blob) in gens.iter().enumerate() {
            conn.execute("INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)", rusqlite::params![i as i64, blob]).unwrap();
        }
        for (i, blob) in steps.iter().enumerate() {
            conn.execute("INSERT INTO steps (idx, metadata) VALUES (?1, ?2)", rusqlite::params![i as i64, blob]).unwrap();
        }
        if trajectory_secs > 0 {
            conn.execute("INSERT INTO trajectory_metadata_blob (data) VALUES (?1)", [msg(2, &ts(trajectory_secs))]).unwrap();
        }
    }

    fn counts(e: &UsageEvent) -> (u64, u64, u64, u64, u64) {
        (e.input, e.output, e.cache_read, e.cache_write, e.reasoning)
    }

    fn full() -> U {
        U { model_id: 1132, input: 1000, total_output: 70, cache_read: 5000, reasoning: 50, visible: 20, response: "resp-1", ..U::default() }
    }

    #[test]
    fn generation_usage_maps_tokens_time_and_model_id() {
        let dir = scratch("agy-basic");
        db(&dir.join("s1.db"), vec![generation(Gen { model_id: 1132, name: "Some Label", usage: Some(full()), secs: T0, ..Gen::default() })], vec![], 0);
        let p = parse(&[dir]);
        assert_eq!((p.events.len(), p.skipped), (1, 0));
        let e = &p.events[0];
        assert_eq!((e.provider, e.model.as_str()), ("antigravity", "gemini-3.5-flash-high"));
        assert_eq!(counts(e), (1000, 70, 5000, 0, 50));
        assert_eq!(e.timestamp.timestamp_millis(), T0 as i64 * 1000 + 500);
        assert_eq!(e.dedupe_key, None);
    }

    #[test]
    fn output_is_the_larger_of_the_total_and_visible_plus_reasoning() {
        let dir = scratch("agy-output");
        let split = U { input: 1, reasoning: 50, visible: 20, response: "a", ..U::default() };
        let total_only = U { input: 1, total_output: 70, reasoning: 50, response: "b", ..U::default() };
        let no_reasoning = U { input: 1, total_output: 70, cache_write: 9, response: "c", ..U::default() };
        let gens = [split, total_only, no_reasoning].map(|u| generation(Gen { name: "Gemini 2.5 Pro", usage: Some(u), secs: T0, ..Gen::default() }));
        db(&dir.join("s1.db"), gens.to_vec(), vec![], 0);
        let p = parse(&[dir]);
        let got: Vec<_> = p.events.iter().map(counts).collect();
        assert_eq!(got, vec![(1, 70, 0, 0, 50), (1, 70, 0, 0, 50), (1, 70, 0, 9, 0)]);
        assert!(p.events.iter().all(|e| e.model == "gemini-2.5-pro"));
    }

    #[test]
    fn step_copy_and_mirrored_retry_of_a_generation_count_once() {
        let dir = scratch("agy-mirror");
        let retry = U { response: "resp-2", input: 300, total_output: 7, reasoning: 0, visible: 0, ..full() };
        let g = generation(Gen { model_id: 1132, usage: Some(full()), retries: vec![full(), retry], secs: T0, ..Gen::default() });
        db(&dir.join("s1.db"), vec![g], vec![step(T0 + 5, Some(full()))], 0);
        let p = parse(&[dir]);
        let mut got: Vec<_> = p.events.iter().map(counts).collect();
        got.sort();
        // the generation (also seen as a step and as its own first retry) plus one distinct retry
        assert_eq!(got, vec![(300, 7, 5000, 0, 0), (1000, 70, 5000, 0, 50)]);
        // equal-rank timestamps: the earliest one is kept
        assert!(p.events.iter().all(|e| e.timestamp.timestamp() == T0 as i64));
    }

    #[test]
    fn the_same_conversation_under_two_roots_counts_once_with_field_maxima() {
        let dir = scratch("agy-copies");
        let newer = U { total_output: 90, visible: 40, ..full() };
        db(&dir.join("a/conversations/s1.db"), vec![generation(Gen { usage: Some(full()), secs: T0, ..Gen::default() })], vec![], 0);
        db(&dir.join("b/conversations/s1.db"), vec![generation(Gen { model_id: 1132, usage: Some(newer), secs: T0, ..Gen::default() })], vec![], 0);
        // roots given as the parents of `conversations`
        let p = parse(&[dir.join("a"), dir.join("b")]);
        assert_eq!(p.events.len(), 1);
        assert_eq!(counts(&p.events[0]), (1000, 90, 5000, 0, 50));
        assert_eq!(p.events[0].model, "gemini-3.5-flash-high");
    }

    #[test]
    fn rows_without_ids_are_matched_by_conversation_and_step_index() {
        let dir = scratch("agy-indexes");
        let anon = U { response: "", model_id: 0, ..full() };
        let g = generation(Gen { model_id: 246, usage: Some(anon), steps: vec![1], ..Gen::default() });
        db(&dir.join("s1.db"), vec![g], vec![step(T0, None), step(T0 + 9, Some(anon))], 0);
        let p = parse(&[dir]);
        assert_eq!((p.events.len(), p.skipped), (1, 0));
        // the undated generation takes the time of the step it points at
        assert_eq!(p.events[0].timestamp.timestamp(), T0 as i64 + 9);
        assert_eq!(p.events[0].model, "gemini-2.5-pro");
    }

    #[test]
    fn undated_usage_falls_back_to_the_trajectory_time_or_is_skipped() {
        let dir = scratch("agy-undated");
        let g = || vec![generation(Gen { usage: Some(full()), ..Gen::default() })];
        db(&dir.join("with/t.db"), g(), vec![], T0 + 77);
        let p = parse(&[dir.join("with")]);
        assert_eq!(p.events[0].timestamp.timestamp(), T0 as i64 + 77);
        db(&dir.join("without/t.db"), g(), vec![], 0);
        let p = parse(&[dir.join("without")]);
        assert_eq!((p.events.len(), p.skipped), (0, 1));
    }

    #[test]
    fn unknown_model_ids_keep_a_placeholder_name_and_no_model_gets_the_default() {
        let dir = scratch("agy-models");
        let a = generation(Gen { usage: Some(U { model_id: 77, response: "a", ..full() }), secs: T0, ..Gen::default() });
        let b = generation(Gen { usage: Some(U { model_id: 0, response: "b", ..full() }), secs: T0, ..Gen::default() });
        db(&dir.join("a.db"), vec![a], vec![], 0);
        db(&dir.join("b.db"), vec![b], vec![], 0);
        let p = parse(&[dir]);
        let models: Vec<_> = p.events.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, vec!["antigravity-model-77", "gemini-internal-model"]);
    }

    #[test]
    fn display_names_and_placeholders_are_normalised() {
        for (raw, want) in [
            ("Gemini 3 Pro (High)", "gemini-3-pro"),
            ("Gemini 3.6 Flash (High)", "gemini-3.6-flash-high"),
            ("MODEL_PLACEHOLDER_M26", "claude-opus-4-6"),
            ("Claude Sonnet 4.5 (Thinking)", "claude-sonnet-4.5"),
            ("some-internal-name", "some-internal-name"),
        ] {
            assert_eq!(normalize(raw).as_deref(), Some(want), "{raw}");
        }
        assert_eq!(normalize("  "), None);
        assert_eq!(model_from_id(1132).as_deref(), Some("gemini-3.5-flash-high"));
        assert_eq!(model_from_id(333).as_deref(), Some("claude-4.5-sonnet"));
    }

    #[test]
    fn databases_that_are_not_conversations_are_ignored_and_broken_ones_counted() {
        let dir = scratch("agy-other");
        db(&dir.join("good.db"), vec![generation(Gen { usage: Some(full()), secs: T0, ..Gen::default() })], vec![], 0);
        // no tables at all, and tables of another kind: not a conversation, ignored quietly
        std::fs::write(dir.join("empty.db"), "").unwrap();
        rusqlite::Connection::open(dir.join("summaries.db")).unwrap().execute_batch("CREATE TABLE summaries (id text);").unwrap();
        assert_eq!(parse(&[dir.clone()]).skipped, 0);
        // steps without gen_metadata: a schema we cannot read
        rusqlite::Connection::open(dir.join("steps-only.db")).unwrap().execute_batch("CREATE TABLE steps (idx integer, metadata blob);").unwrap();
        std::fs::write(dir.join("junk.db"), "this is not a sqlite file, not even close ............").unwrap();
        // one undecodable blob drops the whole database, including its good row
        let good = generation(Gen { usage: Some(U { response: "x", ..full() }), secs: T0, ..Gen::default() });
        db(&dir.join("torn.db"), vec![good, vec![0x0a, 0x7f, 0x01]], vec![], 0);
        std::fs::write(dir.join("notes.pb"), [0x10, 0xca, 0xd4]).unwrap();
        let p = parse(&[dir]);
        assert_eq!((p.events.len(), p.skipped), (1, 3));
    }

    #[test]
    fn missing_directory_is_skipped_quietly() {
        let p = parse(&[PathBuf::from("/definitely/not/here")]);
        assert_eq!((p.events.len(), p.skipped), (0, 0));
    }

    #[test]
    fn roots_cover_every_install_flavour_and_the_env_list_replaces_them() {
        let got = roots(&Env::fake("/h", &[]));
        let want = ["antigravity", "antigravity-cli", "antigravity-ide", "antigravity-backup", "antigravity-acp"];
        let mut want: Vec<_> = want.iter().map(|d| PathBuf::from(format!("/h/.gemini/{d}/conversations"))).collect();
        want.push(PathBuf::from("/h/.config/antigravity/conversations"));
        assert_eq!(got, want);
        assert_eq!(roots(&Env::fake("/h", &[("ANTIGRAVITY_DATA_DIR", "/a,/b/conversations")])), vec![PathBuf::from("/a"), PathBuf::from("/b/conversations")]);
    }
}
