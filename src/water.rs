//! Tokens -> energy -> water. Every coefficient comes from water.toml; none live in code.
//!
//! water_L = energy_kWh x (onsite_WUE / PUE + offsite_L_per_kWh)
//!
//! energy is facility energy, PUE included, because that is what published per-token figures
//! measure. On-site WUE is defined per kWh of IT energy (The Green Grid), so it applies to
//! energy / PUE. Same as Ren et al.'s e_IT x (WUE + PUE x offsite) and Jegham et al. (2025).

use crate::usage::UsageEvent;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ops::{Add, AddAssign, Mul};

/// The coefficients shipped with the binary.
pub const BUNDLED: &str = include_str!("../water.toml");

#[derive(Deserialize, serde::Serialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub low: f64,
    pub mid: f64,
    pub high: f64,
}

impl Add for Range {
    type Output = Range;
    fn add(self, o: Range) -> Range {
        Range { low: self.low + o.low, mid: self.mid + o.mid, high: self.high + o.high }
    }
}

impl AddAssign for Range {
    fn add_assign(&mut self, o: Range) {
        *self = *self + o;
    }
}

/// Bound-wise product: low with low, high with high.
impl Mul for Range {
    type Output = Range;
    fn mul(self, o: Range) -> Range {
        Range { low: self.low * o.low, mid: self.mid * o.mid, high: self.high * o.high }
    }
}

impl Mul<f64> for Range {
    type Output = Range;
    fn mul(self, k: f64) -> Range {
        Range { low: self.low * k, mid: self.mid * k, high: self.high * k }
    }
}

/// Wh per million tokens of each kind.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Tier {
    pub input: Range,
    pub output: Range,
    pub cache_read: Range,
    pub cache_write: Range,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ModelRule {
    /// Case-insensitive substrings of the model id. For tier and for operator separately, the
    /// first matching rule that sets one wins.
    #[serde(rename = "match")]
    pub patterns: Vec<String>,
    pub tier: Option<String>,
    pub operator: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Operator {
    /// Region preset used when nothing more specific is known: the operator's fleet average.
    pub region: String,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Region {
    pub label: String,
    pub pue: Range,
    /// On-site water usage effectiveness, L per IT kWh.
    pub wue: Range,
    /// Water consumed generating electricity, L per kWh delivered.
    pub offsite: Range,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bottle_litres: f64,
    pub default_tier: String,
    pub default_operator: String,
    pub tiers: BTreeMap<String, Tier>,
    #[serde(default)]
    pub models: Vec<ModelRule>,
    pub operators: BTreeMap<String, Operator>,
    pub regions: BTreeMap<String, Region>,
}

#[derive(serde::Serialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct Estimate {
    pub kwh: Range,
    pub litres: Range,
}

impl AddAssign for Estimate {
    fn add_assign(&mut self, o: Estimate) {
        self.kwh += o.kwh;
        self.litres += o.litres;
    }
}

impl Config {
    /// Parse and check that every name it refers to exists and every range is ordered.
    pub fn parse(text: &str) -> Result<Config, String> {
        let c: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        let missing = |kind: &str, name: &str| format!("water.toml: unknown {kind} \"{name}\"");
        if !c.tiers.contains_key(&c.default_tier) {
            return Err(missing("tier", &c.default_tier));
        }
        if !c.operators.contains_key(&c.default_operator) {
            return Err(missing("operator", &c.default_operator));
        }
        for rule in &c.models {
            if let Some(tier) = rule.tier.as_ref().filter(|t| !c.tiers.contains_key(*t)) {
                return Err(missing("tier", tier));
            }
            if let Some(op) = rule.operator.as_ref().filter(|o| !c.operators.contains_key(*o)) {
                return Err(missing("operator", op));
            }
        }
        for op in c.operators.values() {
            if !c.regions.contains_key(&op.region) {
                return Err(missing("region", &op.region));
            }
        }
        let tiers = c.tiers.iter().flat_map(|(n, t)| {
            [("input", t.input), ("output", t.output), ("cache_read", t.cache_read), ("cache_write", t.cache_write)]
                .map(|(k, r)| (format!("tiers.{n}.{k}"), r))
        });
        let regions = c.regions.iter().flat_map(|(n, r)| {
            [("pue", r.pue), ("wue", r.wue), ("offsite", r.offsite)].map(|(k, v)| (format!("regions.{n}.{k}"), v))
        });
        if let Some(name) = c.regions.iter().find(|(_, r)| r.pue.low < 1.0).map(|(n, _)| n) {
            return Err(format!("water.toml: regions.{name}.pue must be at least 1"));
        }
        for (name, r) in tiers.chain(regions) {
            if !(0.0 <= r.low && r.low <= r.mid && r.mid <= r.high) {
                return Err(format!("water.toml: {name} must satisfy 0 <= low <= mid <= high"));
            }
        }
        Ok(c)
    }

    /// (tier, operator) for a model id.
    pub fn classify(&self, model: &str) -> (&str, &str) {
        let model = model.to_lowercase();
        let matching = || self.models.iter().filter(|r| r.patterns.iter().any(|p| model.contains(&p.to_lowercase())));
        let tier = matching().find_map(|r| r.tier.as_deref()).unwrap_or(&self.default_tier);
        let operator = matching().find_map(|r| r.operator.as_deref()).unwrap_or(&self.default_operator);
        (tier, operator)
    }

    /// Case-insensitive lookup of a region preset's key.
    pub fn region_key(&self, name: &str) -> Option<&str> {
        self.regions.keys().find(|k| k.eq_ignore_ascii_case(name.trim())).map(String::as_str)
    }

    /// The region preset an event is attributed to: `--region`, else a real region named in
    /// the log, else the operator's fleet average.
    pub fn region_for(&self, event: &UsageEvent, region_override: Option<&str>) -> &str {
        region_override
            .and_then(|r| self.region_key(r))
            .or_else(|| event.region.as_deref().and_then(|r| self.region_key(r)))
            .unwrap_or_else(|| {
                let (_, operator) = self.classify(&event.model);
                &self.operators[operator].region // parse() guarantees both names exist
            })
    }

    pub fn estimate(&self, event: &UsageEvent, region_override: Option<&str>) -> Estimate {
        if event.local {
            return Estimate::default();
        }
        let tier = &self.tiers[self.classify(&event.model).0];
        let per_mtok = |n: u64| n as f64 / 1e6;
        let wh = tier.input * per_mtok(event.input)
            + tier.output * per_mtok(event.output)
            + tier.cache_read * per_mtok(event.cache_read)
            + tier.cache_write * per_mtok(event.cache_write);
        let kwh = wh * 1e-3;
        let r = &self.regions[self.region_for(event, region_override)];
        // Crossed: the highest PUE gives the least on-site water per facility kWh.
        let onsite = Range { low: r.wue.low / r.pue.high, mid: r.wue.mid / r.pue.mid, high: r.wue.high / r.pue.low };
        Estimate { kwh, litres: kwh * (onsite + r.offsite) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    const TEST: &str = r#"
bottle_litres = 0.5
default_tier = "medium"
default_operator = "unknown"

[tiers.medium]
input       = { low = 10.0,   mid = 20.0,   high = 40.0 }
output      = { low = 1000.0, mid = 2000.0, high = 4000.0 }
cache_read  = { low = 1.0,    mid = 2.0,    high = 4.0 }
cache_write = { low = 10.0,   mid = 20.0,   high = 40.0 }

[tiers.large]
input       = { low = 100.0,   mid = 200.0,   high = 400.0 }
output      = { low = 10000.0, mid = 20000.0, high = 40000.0 }
cache_read  = { low = 10.0,    mid = 20.0,    high = 40.0 }
cache_write = { low = 100.0,   mid = 200.0,   high = 400.0 }

[[models]]
match = ["opus", "Mythos"]
tier = "large"
operator = "anthropic"

[[models]]
match = ["claude"]
tier = "medium"
operator = "anthropic"

[operators.anthropic]
region = "fleet-a"

[operators.unknown]
region = "global"

[regions.fleet-a]
label = "Fleet A"
pue     = { low = 1.0, mid = 1.0, high = 1.0 }
wue     = { low = 0.1, mid = 0.2, high = 0.4 }
offsite = { low = 1.0, mid = 2.0, high = 4.0 }

[regions.global]
label = "Global"
pue     = { low = 1.1, mid = 1.2, high = 1.5 }
wue     = { low = 0.5, mid = 1.0, high = 2.0 }
offsite = { low = 1.0, mid = 3.0, high = 5.0 }

[regions.us]
label = "United States"
pue     = { low = 1.0, mid = 1.0, high = 1.0 }
wue     = { low = 1.0, mid = 1.0, high = 1.0 }
offsite = { low = 0.0, mid = 0.0, high = 0.0 }
"#;

    fn cfg() -> Config {
        Config::parse(TEST).unwrap()
    }

    fn ev(model: &str, input: u64, output: u64, cache_read: u64, cache_write: u64) -> UsageEvent {
        UsageEvent { input, output, cache_read, cache_write, ..UsageEvent::new("t", model, DateTime::UNIX_EPOCH) }
    }

    fn close(a: Range, b: Range) -> bool {
        [(a.low, b.low), (a.mid, b.mid), (a.high, b.high)].iter().all(|(x, y)| (x - y).abs() < 1e-9 * y.abs().max(1.0))
    }

    #[test]
    fn classify_first_matching_rule_wins_case_insensitively() {
        let c = cfg();
        assert_eq!(c.classify("claude-OPUS-5-5"), ("large", "anthropic"));
        assert_eq!(c.classify("claude-mythos-5-2"), ("large", "anthropic"));
        assert_eq!(c.classify("claude-haiku-5-5"), ("medium", "anthropic"));
        assert_eq!(c.classify("gpt-9"), ("medium", "unknown"));
    }

    #[test]
    fn energy_sums_each_token_kind_at_its_own_rate() {
        // 1M output at 2000 Wh + 1M cache read at 2 Wh + 0.5M input at 20 Wh + 0.5M write at 20 Wh
        let e = cfg().estimate(&ev("claude-haiku", 500_000, 1_000_000, 1_000_000, 500_000), None);
        assert!(close(e.kwh, Range { low: 1.011, mid: 2.022, high: 4.044 }), "{:?}", e.kwh);
    }

    #[test]
    fn water_is_facility_energy_times_onsite_over_pue_plus_offsite() {
        // 1 kWh mid in fleet-a (PUE 1): 1 x (0.2 / 1 + 2.0) = 2.2 L
        let e = cfg().estimate(&ev("claude-haiku", 0, 500_000, 0, 0), None);
        assert!(close(e.kwh, Range { low: 0.5, mid: 1.0, high: 2.0 }));
        assert!(close(e.litres, Range { low: 0.5 * 1.1, mid: 2.2, high: 2.0 * 4.4 }), "{:?}", e.litres);
    }

    #[test]
    fn pue_bounds_are_crossed_because_a_higher_pue_means_less_on_site_water() {
        // global: PUE 1.1 / 1.2 / 1.5, WUE 0.5 / 1.0 / 2.0, off-site 1 / 3 / 5, energy 0.5 / 1 / 2 kWh
        let e = cfg().estimate(&ev("mystery", 0, 500_000, 0, 0), None);
        let want = Range { low: 0.5 * (0.5 / 1.5 + 1.0), mid: 1.0 / 1.2 + 3.0, high: 2.0 * (2.0 / 1.1 + 5.0) };
        assert!(close(e.litres, want), "{:?}", e.litres);
    }

    #[test]
    fn tier_and_operator_rules_are_matched_independently() {
        let c = Config::parse(&format!("{TEST}\n[[models]]\nmatch = [\"mini\"]\ntier = \"large\"\n")).unwrap();
        // "mini" only sets a tier; the operator still comes from the first rule that names one
        let split = Config::parse(&TEST.replacen("[[models]]\nmatch = [\"opus\", \"Mythos\"]", "[[models]]\nmatch = [\"-mini\"]\ntier = \"large\"\n\n[[models]]\nmatch = [\"opus\", \"Mythos\"]", 1)).unwrap();
        assert_eq!(split.classify("claude-mini"), ("large", "anthropic"));
        assert_eq!(c.classify("gpt-mini"), ("large", "unknown"));
    }

    #[test]
    fn local_inference_uses_no_datacenter_water_or_energy() {
        let local = UsageEvent { local: true, ..ev("claude-opus", 1, 1_000_000, 1, 1) };
        assert_eq!(cfg().estimate(&local, None), Estimate::default());
    }

    #[test]
    fn region_precedence_is_flag_then_log_then_operator_fleet() {
        let c = cfg();
        let plain = ev("claude-haiku", 0, 0, 0, 0);
        let us = UsageEvent { region: Some("US".into()), ..plain.clone() };
        let nowhere = UsageEvent { region: Some("atlantis".into()), ..plain.clone() };
        assert_eq!(c.region_for(&plain, None), "fleet-a");
        assert_eq!(c.region_for(&us, None), "us");
        assert_eq!(c.region_for(&nowhere, None), "fleet-a");
        assert_eq!(c.region_for(&us, Some("global")), "global");
    }

    #[test]
    fn parse_rejects_dangling_names_and_unordered_ranges() {
        let bad_tier = TEST.replacen("tier = \"large\"", "tier = \"huge\"", 1);
        assert!(Config::parse(&bad_tier).unwrap_err().contains("huge"));
        let bad_region = TEST.replacen("region = \"fleet-a\"", "region = \"nowhere\"", 1);
        assert!(Config::parse(&bad_region).unwrap_err().contains("nowhere"));
        let bad_default = TEST.replacen("default_operator = \"unknown\"", "default_operator = \"nobody\"", 1);
        assert!(Config::parse(&bad_default).unwrap_err().contains("nobody"));
        let unordered = TEST.replacen("low = 0.1, mid = 0.2", "low = 0.3, mid = 0.2", 1);
        assert!(Config::parse(&unordered).is_err());
        let below_one = TEST.replacen("pue     = { low = 1.0, mid = 1.0, high = 1.0 }", "pue     = { low = 0.0, mid = 1.0, high = 1.0 }", 1);
        assert!(Config::parse(&below_one).unwrap_err().contains("pue"));
    }

    #[test]
    fn the_bundled_water_toml_is_valid() {
        let c = Config::parse(BUNDLED).unwrap();
        assert!(c.regions.contains_key("global"));
    }
}
