//! Tokens -> energy -> water. Every coefficient comes from water.toml; none live in code.
//!
//! water_L = energy_kWh x (onsite_WUE / PUE + offsite_L_per_kWh)
//!
//! energy is facility energy, PUE included, because that is what published per-token figures
//! measure. On-site WUE is defined per kWh of IT energy (The Green Grid), so it applies to
//! energy / PUE. Same as Ren et al.'s e_IT x (WUE + PUE x offsite) and Jegham et al. (2025).
//!
//! Low / high treat the coefficients as independent: each one alone at its low and its high
//! gives a log deviation from mid, and each side's deviations add in quadrature.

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

impl Mul<f64> for Range {
    type Output = Range;
    fn mul(self, k: f64) -> Range {
        Range { low: self.low * k, mid: self.mid * k, high: self.high * k }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Tier {
    /// Wh per million output tokens.
    pub output: Range,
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
    /// Grid carbon intensity, g CO2e per kWh (location-based).
    pub carbon: Range,
}

/// Something familiar to compare a total with: litres of water or kg of CO2e per unit.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Comparison {
    pub label: String,
    pub litres: Option<f64>,
    pub co2_kg: Option<f64>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bottle_litres: f64,
    pub default_tier: String,
    pub default_operator: String,
    /// Wh per uncached input token / Wh per output token.
    pub input_per_output: Range,
    /// Wh per cache-read token / Wh per uncached input token.
    pub cache_read_per_input: Range,
    /// Wh per cache-write token / Wh per uncached input token.
    pub cache_write_per_input: Range,
    pub tiers: BTreeMap<String, Tier>,
    #[serde(default)]
    pub models: Vec<ModelRule>,
    pub operators: BTreeMap<String, Operator>,
    pub regions: BTreeMap<String, Region>,
    #[serde(default)]
    pub comparisons: Vec<Comparison>,
}

#[derive(serde::Serialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct Estimate {
    pub kwh: Range,
    pub litres: Range,
    pub co2_kg: Range,
}

// shortcut: summing events adds lows and highs as if every event's errors were fully correlated:
// exact within one tier and region, a little wide across them. Upgrade: carry per-factor deviations.
impl AddAssign for Estimate {
    fn add_assign(&mut self, o: Estimate) {
        self.kwh += o.kwh;
        self.litres += o.litres;
        self.co2_kg += o.co2_kg;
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
        // Energy factors scale the result, so a zero mid would hide every bound.
        let energy = c.tiers.iter().map(|(n, t)| (format!("tiers.{n}.output"), t.output)).chain([
            ("input_per_output".to_string(), c.input_per_output),
            ("cache_read_per_input".to_string(), c.cache_read_per_input),
            ("cache_write_per_input".to_string(), c.cache_write_per_input),
        ]);
        let energy: Vec<_> = energy.collect();
        if let Some((name, _)) = energy.iter().find(|(_, r)| r.mid <= 0.0) {
            return Err(format!("water.toml: {name} needs mid > 0"));
        }
        if let Some(name) = c.regions.iter().find(|(_, r)| r.wue.mid + r.offsite.mid <= 0.0).map(|(n, _)| n) {
            return Err(format!("water.toml: regions.{name} needs wue.mid + offsite.mid > 0"));
        }
        let regions = c.regions.iter().flat_map(|(n, r)| {
            [("pue", r.pue), ("wue", r.wue), ("offsite", r.offsite), ("carbon", r.carbon)].map(|(k, v)| (format!("regions.{n}.{k}"), v))
        });
        if let Some(name) = c.regions.iter().find(|(_, r)| r.pue.low < 1.0).map(|(n, _)| n) {
            return Err(format!("water.toml: regions.{name}.pue must be at least 1"));
        }
        if let Some(c) = c.comparisons.iter().find(|c| !matches!((c.litres, c.co2_kg), (Some(x), None) | (None, Some(x)) if x > 0.0)) {
            return Err(format!("water.toml: comparison \"{}\" needs exactly one of litres or co2_kg, above 0", c.label));
        }
        for (name, r) in energy.into_iter().chain(regions) {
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
        let r = &self.regions[self.region_for(event, region_override)];
        let factors = [tier.output, self.input_per_output, self.cache_read_per_input, self.cache_write_per_input, r.wue, r.pue, r.offsite, r.carbon];
        let mtok = |n: u64| n as f64 / 1e6;
        // [kWh, litres, kg CO2e] with every factor at one chosen value.
        let point = |[output, input, read, write, wue, pue, offsite, carbon]: [f64; 8]| {
            let kwh = output * (mtok(event.output) + input * (mtok(event.input) + read * mtok(event.cache_read) + write * mtok(event.cache_write))) * 1e-3;
            [kwh, kwh * (wue / pue + offsite), kwh * carbon * 1e-3]
        };
        let mid = factors.map(|f| f.mid);
        let at_mid = point(mid);
        // Per output: summed squared log deviations below and above mid.
        let mut spread = [[0.0f64; 2]; 3];
        for (i, f) in factors.iter().enumerate() {
            for bound in [f.low, f.high] {
                let mut v = mid;
                v[i] = bound;
                for (s, (x, m)) in spread.iter_mut().zip(point(v).into_iter().zip(at_mid)) {
                    if m > 0.0 {
                        let d = (x / m).ln(); // -inf when a bound is 0: low becomes 0
                        s[(d > 0.0) as usize] += d * d;
                    }
                }
            }
        }
        let range = |m: f64, [down, up]: [f64; 2]| Range { low: m * (-down.sqrt()).exp(), mid: m, high: m * up.sqrt().exp() };
        Estimate { kwh: range(at_mid[0], spread[0]), litres: range(at_mid[1], spread[1]), co2_kg: range(at_mid[2], spread[2]) }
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

input_per_output      = { low = 0.01, mid = 0.01, high = 0.01 }
cache_read_per_input  = { low = 0.1,  mid = 0.1,  high = 0.1 }
cache_write_per_input = { low = 1.0,  mid = 1.0,  high = 1.0 }

[tiers.medium]
output = { low = 1000.0, mid = 2000.0, high = 4000.0 }

[tiers.large]
output = { low = 10000.0, mid = 20000.0, high = 40000.0 }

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
carbon  = { low = 100.0, mid = 200.0, high = 400.0 }

[regions.global]
label = "Global"
pue     = { low = 1.1, mid = 1.2, high = 1.5 }
wue     = { low = 0.5, mid = 1.0, high = 2.0 }
offsite = { low = 1.0, mid = 3.0, high = 5.0 }
carbon  = { low = 400.0, mid = 500.0, high = 600.0 }

[regions.us]
label = "United States"
pue     = { low = 1.0, mid = 1.0, high = 1.0 }
wue     = { low = 1.0, mid = 1.0, high = 1.0 }
offsite = { low = 0.0, mid = 0.0, high = 0.0 }
carbon  = { low = 0.0, mid = 0.0, high = 0.0 }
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

    /// mid x exp(-/+ sqrt(sum of squared log ratios)) for the ratios each factor gives alone.
    fn combined(mid: f64, below: &[f64], above: &[f64]) -> Range {
        let rss = |r: &[f64]| r.iter().map(|x| x.ln().powi(2)).sum::<f64>().sqrt();
        Range { low: mid * (-rss(below)).exp(), mid, high: mid * rss(above).exp() }
    }

    #[test]
    fn water_is_facility_energy_times_onsite_over_pue_plus_offsite() {
        // 1 kWh mid in fleet-a (PUE 1): 1 x (0.2 / 1 + 2.0) = 2.2 L
        let e = cfg().estimate(&ev("claude-haiku", 0, 500_000, 0, 0), None);
        assert!(close(e.kwh, Range { low: 0.5, mid: 1.0, high: 2.0 }), "{:?}", e.kwh);
        // energy halves / doubles; WUE 0.1 / 0.4 and off-site 1 / 4 move 2.2 to 2.1, 2.4, 1.2, 4.2
        let want = combined(2.2, &[0.5, 2.1 / 2.2, 1.2 / 2.2], &[2.0, 2.4 / 2.2, 4.2 / 2.2]);
        assert!(close(e.litres, want), "{:?}", e.litres);
    }

    #[test]
    fn co2_is_energy_times_grid_intensity_and_ignores_water_factors() {
        // 1 kWh mid in fleet-a at 200 g/kWh = 0.2 kg; energy and carbon each halve / double
        let e = cfg().estimate(&ev("claude-haiku", 0, 500_000, 0, 0), None);
        assert!(close(e.co2_kg, combined(0.2, &[0.5, 0.5], &[2.0, 2.0])), "{:?}", e.co2_kg);
    }

    #[test]
    fn comparisons_need_exactly_one_positive_unit() {
        let with = |c: &str| Config::parse(&format!("{TEST}\n[[comparisons]]\nlabel = \"x\"\n{c}\n"));
        assert_eq!(with("litres = 2.0").unwrap().comparisons[0].litres, Some(2.0));
        assert!(with("co2_kg = 0.4").is_ok());
        assert!(with("litres = 2.0\nco2_kg = 0.4").unwrap_err().contains("\"x\""));
        assert!(with("litres = 0.0").is_err());
        assert!(with("").is_err());
    }

    #[test]
    fn independent_bounds_are_narrower_than_stacking_every_extreme() {
        let e = cfg().estimate(&ev("claude-haiku", 0, 500_000, 0, 0), None);
        assert!(e.litres.low > 0.5 * 1.1 && e.litres.high < 2.0 * 4.4, "{:?}", e.litres);
    }

    #[test]
    fn pue_bounds_are_crossed_because_a_higher_pue_means_less_on_site_water() {
        // global: PUE 1.1 / 1.2 / 1.5, WUE 0.5 / 1.0 / 2.0, off-site 1 / 3 / 5, energy 0.5 / 1 / 2 kWh
        let e = cfg().estimate(&ev("mystery", 0, 500_000, 0, 0), None);
        let mid = 1.0 / 1.2 + 3.0;
        let at = |wue: f64, pue: f64, off: f64| (wue / pue + off) / mid;
        let want = combined(mid, &[0.5, at(1.0, 1.5, 3.0), at(0.5, 1.2, 3.0), at(1.0, 1.2, 1.0)], &[2.0, at(1.0, 1.1, 3.0), at(2.0, 1.2, 3.0), at(1.0, 1.2, 5.0)]);
        assert!(close(e.litres, want), "{:?}", e.litres);
    }

    #[test]
    fn a_zero_bound_sends_low_to_zero_without_nan() {
        let zero = Config::parse(&TEST.replacen("wue     = { low = 0.1", "wue     = { low = 0.0", 1).replacen("offsite = { low = 1.0, mid = 2.0", "offsite = { low = 0.0, mid = 2.0", 1)).unwrap();
        let e = zero.estimate(&ev("claude-haiku", 0, 500_000, 0, 0), None);
        assert!(e.litres.low < 0.5 * 2.2 && e.litres.low >= 0.0 && e.litres.high.is_finite(), "{:?}", e.litres);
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
        let zero_mid = TEST.replacen("input_per_output      = { low = 0.01, mid = 0.01", "input_per_output      = { low = 0.0, mid = 0.0", 1);
        assert!(Config::parse(&zero_mid).unwrap_err().contains("input_per_output"));
    }

    #[test]
    fn the_bundled_water_toml_is_valid() {
        let c = Config::parse(BUNDLED).unwrap();
        assert!(c.regions.contains_key("global"));
    }
}
