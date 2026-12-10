use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub struct UsageEvent {
    pub provider: &'static str,
    pub model: String,
    pub timestamp: DateTime<Utc>,
    /// Uncached input only. Every parser normalises to this.
    pub input: u64,
    /// Includes reasoning.
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    /// Provider-scoped identity for the shared dedupe. None = never deduped.
    pub dedupe_key: Option<String>,
    /// Ran on the user's own machine (e.g. Ollama): zero datacenter water.
    pub local: bool,
    /// Datacenter region when the log names a real one (never "global"); matched against
    /// the region presets in water.toml.
    pub region: Option<String>,
}

impl UsageEvent {
    /// All counters zero. Fill the rest with struct update syntax:
    /// `UsageEvent { input: 5, ..UsageEvent::new(PROVIDER, model, ts) }`.
    pub fn new(provider: &'static str, model: impl Into<String>, timestamp: DateTime<Utc>) -> Self {
        UsageEvent {
            provider,
            model: model.into(),
            timestamp,
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
            dedupe_key: None,
            local: false,
            region: None,
        }
    }
}

/// What a provider module returns: events plus how many lines it had to skip.
#[derive(Debug, Default)]
pub struct Parsed {
    pub events: Vec<UsageEvent>,
    pub skipped: usize,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Totals {
    pub events: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

/// Drop events whose (provider, dedupe_key) was already seen. First one wins.
pub fn dedupe(mut events: Vec<UsageEvent>) -> Vec<UsageEvent> {
    let mut seen = HashSet::new();
    events.retain(|e| match &e.dedupe_key {
        Some(k) => seen.insert((e.provider, k.clone())),
        None => true,
    });
    events
}

impl Totals {
    pub fn add(&mut self, e: &UsageEvent) {
        self.events += 1;
        self.input += e.input;
        self.output += e.output;
        self.cache_read += e.cache_read;
        self.cache_write += e.cache_write;
        self.reasoning += e.reasoning;
    }

    /// Reasoning is already inside `output`, so it is not added again.
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

pub fn totals_by_model(events: &[UsageEvent]) -> BTreeMap<(&'static str, String), Totals> {
    let mut map: BTreeMap<_, Totals> = BTreeMap::new();
    for e in events {
        map.entry((e.provider, e.model.clone())).or_default().add(e);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(provider: &'static str, model: &str, key: Option<&str>, n: u64) -> UsageEvent {
        UsageEvent {
            input: n,
            output: n * 10,
            cache_read: n * 100,
            cache_write: n * 1000,
            reasoning: n * 2,
            dedupe_key: key.map(Into::into),
            ..UsageEvent::new(provider, model, DateTime::UNIX_EPOCH)
        }
    }

    #[test]
    fn dedupe_keeps_first_event_per_key() {
        let out = dedupe(vec![ev("a", "m", Some("k"), 1), ev("a", "m", Some("k"), 2)]);
        assert_eq!(out, vec![ev("a", "m", Some("k"), 1)]);
    }

    #[test]
    fn dedupe_never_drops_events_without_a_key() {
        let out = dedupe(vec![ev("a", "m", None, 1), ev("a", "m", None, 1)]);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn dedupe_keys_do_not_collide_across_providers() {
        let out = dedupe(vec![ev("a", "m", Some("k"), 1), ev("b", "m", Some("k"), 1)]);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn totals_are_summed_per_provider_and_model() {
        let t = totals_by_model(&[ev("a", "m1", None, 1), ev("a", "m1", None, 2), ev("a", "m2", None, 5)]);
        assert_eq!(
            t[&("a", "m1".to_string())],
            Totals { events: 2, input: 3, output: 30, cache_read: 300, cache_write: 3000, reasoning: 6 }
        );
        assert_eq!(t[&("a", "m2".to_string())].events, 1);
    }
}
