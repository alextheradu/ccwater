//! USD prices from LiteLLM's model_prices_and_context_window.json: fetched live, with a pruned
//! snapshot in `assets/` for offline use.

use crate::usage::UsageEvent;
use serde::Deserialize;
use std::collections::HashMap;

pub const LITELLM_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const BUNDLED: &str = include_str!("../assets/litellm-prices.json");

/// USD per token.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Price {
    input_cost_per_token: Option<f64>,
    output_cost_per_token: Option<f64>,
    cache_read_input_token_cost: Option<f64>,
    cache_creation_input_token_cost: Option<f64>,
    cache_creation_input_token_cost_above_1hr: Option<f64>,
}

pub struct Prices {
    exact: HashMap<String, Price>,
    /// normalised id -> original key, bare keys winning over provider-qualified ones.
    normalised: HashMap<String, String>,
}

impl Prices {
    pub fn parse(json: &str) -> Result<Prices, String> {
        let raw: HashMap<String, serde_json::Value> = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let exact: HashMap<String, Price> = raw
            .into_iter()
            .filter(|(k, _)| k != "sample_spec")
            .filter_map(|(k, v)| Some((k, Price::deserialize(v).ok()?)))
            .filter(|(_, p)| p.input_cost_per_token.is_some() || p.output_cost_per_token.is_some())
            .collect();
        let mut keys: Vec<&String> = exact.keys().collect();
        // Bare ids first, so "claude-y" beats "azure/claude-y" for the same normalised id.
        keys.sort_by_key(|k| (normalise(k) != k.to_lowercase(), k.as_str()));
        let mut normalised = HashMap::new();
        for key in keys {
            let n = normalise(key);
            for form in [n.replace('.', "-"), n] {
                normalised.entry(form).or_insert_with(|| key.clone());
            }
        }
        Ok(Prices { exact, normalised })
    }

    pub fn bundled() -> Prices {
        Prices::parse(BUNDLED).unwrap_or(Prices { exact: HashMap::new(), normalised: HashMap::new() })
    }

    /// The live file, or None when offline or the download fails.
    pub fn fetch() -> Option<Prices> {
        let agent: ureq::Agent =
            ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(8))).build().into();
        let body = agent.get(LITELLM_URL).call().ok()?.body_mut().with_config().limit(64 << 20).read_to_string().ok()?;
        Prices::parse(&body).ok()
    }

    /// The LiteLLM key that prices this model id.
    pub fn lookup(&self, model: &str) -> Option<&str> {
        if let Some((key, _)) = self.exact.get_key_value(model) {
            return Some(key);
        }
        let n = normalise(model);
        let forms = [n.clone(), n.replace('.', "-")];
        if let Some(key) = forms.iter().find_map(|f| self.normalised.get(f)) {
            return Some(key);
        }
        // Longest known id that the model extends, e.g. "gpt-5.5-codex-high" -> "gpt-5.5-codex".
        forms.iter().find_map(|f| {
            f.match_indices('-')
                .rev()
                .map(|(i, _)| &f[..i])
                .filter(|prefix| prefix.len() >= 5)
                .find_map(|prefix| self.normalised.get(prefix))
                .map(String::as_str)
        })
    }

    /// USD for one event; None when the model has no known price.
    pub fn cost(&self, e: &UsageEvent) -> Option<f64> {
        if e.local {
            return Some(0.0);
        }
        let p = &self.exact[self.lookup(&e.model)?];
        let input = p.input_cost_per_token.unwrap_or(0.0);
        let rate = |r: Option<f64>| r.unwrap_or(input);
        let write = rate(p.cache_creation_input_token_cost);
        let one_hour = e.cache_write_1h.min(e.cache_write);
        Some(
            e.input as f64 * input
                + e.output as f64 * p.output_cost_per_token.unwrap_or(0.0)
                + e.cache_read as f64 * rate(p.cache_read_input_token_cost)
                + (e.cache_write - one_hour) as f64 * write
                + one_hour as f64 * p.cache_creation_input_token_cost_above_1hr.unwrap_or(write),
        )
    }
}

/// Lowercase bare model id without provider prefixes, version tags or dates.
fn normalise(id: &str) -> String {
    let mut s = id.trim().to_lowercase();
    if let Some((_, bare)) = s.rsplit_once('/') {
        s = bare.to_string();
    }
    // Bedrock ids: "us.anthropic.claude-z". A head with digits ("gpt-5.5") is part of the name.
    while let Some((head, rest)) = s.split_once('.') {
        let is_prefix = !head.is_empty() && head.chars().all(|c| c.is_ascii_lowercase() || c == '-');
        if !is_prefix || !rest.starts_with(|c: char| c.is_ascii_lowercase()) {
            break;
        }
        s = rest.to_string();
    }
    if let Some((name, _)) = s.split_once(['@', ':']) {
        s = name.to_string();
    }
    s = s.replace('_', "-");
    if let Some(name) = s.strip_suffix("-latest") {
        s = name.to_string();
    }
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    for (len, shape) in [(9, "dddddddd"), (11, "dddd-dd-dd")] {
        if s.len() > len && s.is_char_boundary(s.len() - len) {
            let tail = &s[s.len() - len..];
            let ok = tail.starts_with('-') && tail[1..].split('-').map(str::len).eq(shape.split('-').map(str::len))
                && tail[1..].split('-').all(digits);
            if ok {
                s.truncate(s.len() - len);
                break;
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    const TEST: &str = r#"{
        "sample_spec": {"input_cost_per_token": 9, "output_cost_per_token": 9},
        "claude-x-4-5": {"input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6, "cache_read_input_token_cost": 1e-7, "cache_creation_input_token_cost": 1.25e-6, "cache_creation_input_token_cost_above_1hr": 2e-6},
        "azure/claude-y": {"input_cost_per_token": 9e-6, "output_cost_per_token": 9e-6},
        "claude-y": {"input_cost_per_token": 2e-6, "output_cost_per_token": 2e-6},
        "us.anthropic.claude-z": {"input_cost_per_token": 3e-6, "output_cost_per_token": 3e-6},
        "gpt-5.5": {"input_cost_per_token": 1e-6, "output_cost_per_token": 1e-6},
        "gpt-5.5-codex": {"input_cost_per_token": 4e-6, "output_cost_per_token": 4e-6},
        "embedding-only": {"mode": "embedding"}
    }"#;

    fn p() -> Prices {
        Prices::parse(TEST).unwrap()
    }

    #[test]
    fn exact_key_wins() {
        assert_eq!(p().lookup("gpt-5.5"), Some("gpt-5.5"));
    }

    #[test]
    fn provider_prefixes_are_ignored_and_bare_keys_preferred() {
        assert_eq!(p().lookup("openrouter/claude-y"), Some("claude-y"));
        assert_eq!(p().lookup("anthropic/claude-x-4-5"), Some("claude-x-4-5"));
    }

    #[test]
    fn bedrock_style_dotted_prefixes_are_ignored() {
        assert_eq!(p().lookup("claude-z"), Some("us.anthropic.claude-z"));
    }

    #[test]
    fn dates_versions_case_and_dot_vs_dash_are_normalised() {
        let p = p();
        assert_eq!(p.lookup("Claude-X-4-5-20251101"), Some("claude-x-4-5"));
        assert_eq!(p.lookup("claude-x-4.5"), Some("claude-x-4-5"));
        assert_eq!(p.lookup("claude-x-4-5@20251101"), Some("claude-x-4-5"));
        assert_eq!(p.lookup("claude-x-4-5-latest"), Some("claude-x-4-5"));
    }

    #[test]
    fn longest_known_prefix_at_a_dash_boundary_matches() {
        let p = p();
        assert_eq!(p.lookup("gpt-5.5-codex-high"), Some("gpt-5.5-codex"));
        assert_eq!(p.lookup("gpt-5.55"), None);
        assert_eq!(p.lookup("totally-unknown"), None);
    }

    #[test]
    fn entries_without_prices_and_the_sample_spec_are_dropped() {
        let p = p();
        assert_eq!(p.lookup("embedding-only"), None);
        assert_eq!(p.lookup("sample_spec"), None);
    }

    #[test]
    fn cost_prices_every_token_kind_and_falls_back_to_input_rate_for_cache() {
        let p = p();
        let ev = |model: &str| UsageEvent {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 1_000_000,
            ..UsageEvent::new("t", model, DateTime::UNIX_EPOCH)
        };
        assert!((p.cost(&ev("claude-x-4-5")).unwrap() - (1.0 + 5.0 + 0.1 + 1.25)).abs() < 1e-9);
        assert!((p.cost(&ev("claude-y")).unwrap() - 8.0).abs() < 1e-9);
        assert_eq!(p.cost(&ev("nope")), None);
        assert_eq!(p.cost(&UsageEvent { local: true, ..ev("nope") }), Some(0.0));
    }

    #[test]
    fn one_hour_cache_writes_use_the_one_hour_rate_and_fall_back_to_the_five_minute_one() {
        let p = p();
        let ev = |model: &str| UsageEvent { cache_write: 1_000_000, cache_write_1h: 400_000, ..UsageEvent::new("t", model, DateTime::UNIX_EPOCH) };
        // 600k x 1.25e-6 + 400k x 2e-6
        assert!((p.cost(&ev("claude-x-4-5")).unwrap() - (0.75 + 0.8)).abs() < 1e-9);
        // no 1h price (and no cache price): every write at the input rate
        assert!((p.cost(&ev("claude-y")).unwrap() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn the_bundled_snapshot_prices_current_models() {
        let p = Prices::bundled();
        assert!(p.lookup("claude-opus-4-6").is_some());
        assert!(p.lookup("gpt-5.5").is_some());
    }
}
