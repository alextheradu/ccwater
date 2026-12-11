//! Grouping events into report rows, and rendering them as a table or JSON.

use crate::pricing::Prices;
use crate::usage::{Totals, UsageEvent};
use crate::water::{self, Estimate};
use chrono::TimeZone;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Group {
    Model,
    Day,
    Month,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Row {
    /// Provider (model grouping) or period (day / month grouping).
    pub label: String,
    /// Model (model grouping) or the providers seen in the period.
    pub detail: String,
    /// Ran on the user's machine: no datacenter water.
    pub local: bool,
    pub totals: Totals,
    /// USD for the priced events.
    pub cost: f64,
    /// Events whose model has no known price.
    pub unpriced: u64,
    pub estimate: Estimate,
}

impl Row {
    fn add(&mut self, e: &UsageEvent, cost: Option<f64>, estimate: Estimate) {
        self.totals.add(e);
        self.cost += cost.unwrap_or(0.0);
        self.unpriced += u64::from(cost.is_none());
        self.estimate += estimate;
    }

    fn merge(&mut self, o: &Row) {
        let t = &mut self.totals;
        t.events += o.totals.events;
        t.input += o.totals.input;
        t.output += o.totals.output;
        t.cache_read += o.totals.cache_read;
        t.cache_write += o.totals.cache_write;
        t.reasoning += o.totals.reasoning;
        self.cost += o.cost;
        self.unpriced += o.unpriced;
        self.estimate += o.estimate;
    }
}

pub fn aggregate<Tz: TimeZone>(
    events: &[UsageEvent],
    group: Group,
    cfg: &water::Config,
    prices: &Prices,
    region: Option<&str>,
    tz: &Tz,
) -> Vec<Row>
where
    Tz::Offset: std::fmt::Display,
{
    let mut rows: BTreeMap<(String, String, bool), (Row, BTreeSet<&str>)> = BTreeMap::new();
    for e in events {
        let local_time = e.timestamp.with_timezone(tz);
        let key = match group {
            Group::Model => (e.provider.to_string(), e.model.clone(), e.local),
            Group::Day => (local_time.format("%Y-%m-%d").to_string(), String::new(), false),
            Group::Month => (local_time.format("%Y-%m").to_string(), String::new(), false),
        };
        let (row, providers) = rows.entry(key).or_default();
        row.add(e, prices.cost(e), cfg.estimate(e, region));
        providers.insert(e.provider);
    }
    rows.into_iter()
        .map(|((label, detail, local), (row, providers))| Row {
            detail: if group == Group::Model { detail } else { providers.into_iter().collect::<Vec<_>>().join(", ") },
            label,
            local,
            ..row
        })
        .collect()
}

/// Sum of rows.
pub fn total(rows: &[Row]) -> Row {
    let mut t = Row { label: "Total".into(), ..Row::default() };
    rows.iter().for_each(|r| t.merge(r));
    t
}

/// Litres or kWh, with precision that suits the size.
pub fn amount(x: f64) -> String {
    match x {
        0.0 => "0".into(),
        x if x < 0.001 => "<0.001".into(),
        x if x < 0.1 => format!("{x:.3}"),
        x if x < 10.0 => format!("{x:.2}"),
        x if x < 1000.0 => format!("{x:.1}"),
        x => thousands(x.round() as u64),
    }
}

/// USD with two decimals and thousands separators.
pub fn money(x: f64) -> String {
    let cents = (x * 100.0).round() as u64;
    format!("{}.{:02}", thousands(cents / 100), cents % 100)
}

pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    const CFG: &str = r#"
bottle_litres = 0.5
default_tier = "t"
default_operator = "o"
input_per_output = { low = 1.0, mid = 1.0, high = 1.0 }
cache_read_per_input = { low = 1.0, mid = 1.0, high = 1.0 }
cache_write_per_input = { low = 1.0, mid = 1.0, high = 1.0 }
[tiers.t]
output = { low = 1000.0, mid = 2000.0, high = 4000.0 }
[operators.o]
region = "r"
[regions.r]
label = "R"
pue     = { low = 1.0, mid = 1.0, high = 1.0 }
wue     = { low = 1.0, mid = 1.0, high = 1.0 }
offsite = { low = 0.0, mid = 0.0, high = 0.0 }
"#;

    fn ev(provider: &'static str, model: &str, day: &str, output: u64) -> UsageEvent {
        let ts: DateTime<Utc> = format!("{day}T12:00:00Z").parse().unwrap();
        UsageEvent { output, ..UsageEvent::new(provider, model, ts) }
    }

    fn run(events: &[UsageEvent], group: Group) -> Vec<Row> {
        let cfg = water::Config::parse(CFG).unwrap();
        let prices = Prices::parse(r#"{"m1": {"input_cost_per_token": 1e-6, "output_cost_per_token": 1e-6}}"#).unwrap();
        aggregate(events, group, &cfg, &prices, None, &Utc)
    }

    #[test]
    fn model_grouping_sums_per_provider_and_model_and_keeps_local_apart() {
        let events = [
            ev("b", "m1", "2026-01-01", 500_000),
            ev("a", "m2", "2026-01-01", 1),
            ev("b", "m1", "2026-01-02", 500_000),
            UsageEvent { local: true, ..ev("b", "m1", "2026-01-02", 7) },
        ];
        let rows = run(&events, Group::Model);
        let keys: Vec<_> = rows.iter().map(|r| (r.label.as_str(), r.detail.as_str(), r.local)).collect();
        assert_eq!(keys, [("a", "m2", false), ("b", "m1", false), ("b", "m1", true)]);
        let b = &rows[1];
        assert_eq!((b.totals.events, b.totals.output), (2, 1_000_000));
        assert!((b.cost - 1.0).abs() < 1e-9);
        assert!((b.estimate.litres.mid - 2.0).abs() < 1e-9); // 1M output = 2 kWh x 1 L/kWh
        assert_eq!(rows[2].estimate, Estimate::default());
        assert_eq!(rows[0].unpriced, 1);
    }

    #[test]
    fn day_and_month_grouping_label_periods_and_list_providers() {
        let events = [ev("b", "m1", "2026-01-31", 1), ev("a", "m1", "2026-01-31", 1), ev("a", "m1", "2026-02-01", 1)];
        let days = run(&events, Group::Day);
        let d: Vec<_> = days.iter().map(|r| (r.label.as_str(), r.detail.as_str(), r.totals.events)).collect();
        assert_eq!(d, [("2026-01-31", "a, b", 2), ("2026-02-01", "a", 1)]);
        let months = run(&events, Group::Month);
        let m: Vec<_> = months.iter().map(|r| (r.label.as_str(), r.totals.events)).collect();
        assert_eq!(m, [("2026-01", 2), ("2026-02", 1)]);
    }

    #[test]
    fn periods_follow_the_given_time_zone() {
        let cfg = water::Config::parse(CFG).unwrap();
        let prices = Prices::parse("{}").unwrap();
        let tokyo = chrono::FixedOffset::east_opt(9 * 3600).unwrap();
        let late = UsageEvent::new("a", "m", "2026-01-31T20:00:00Z".parse().unwrap());
        assert_eq!(aggregate(&[late], Group::Day, &cfg, &prices, None, &tokyo)[0].label, "2026-02-01");
    }

    #[test]
    fn total_adds_every_row() {
        let rows = run(&[ev("a", "m1", "2026-01-01", 500_000), ev("b", "m9", "2026-01-01", 500_000)], Group::Model);
        let t = total(&rows);
        assert_eq!((t.totals.events, t.unpriced), (2, 1));
        assert!((t.estimate.litres.mid - 2.0).abs() < 1e-9);
    }

    #[test]
    fn money_rounds_to_cents_and_groups_thousands() {
        assert_eq!(money(1119.616), "1,119.62");
        assert_eq!(money(0.004), "0.00");
        assert_eq!(money(2.5), "2.50");
    }

    #[test]
    fn thousands_groups_digits() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn amounts_use_precision_that_fits_their_size() {
        assert_eq!(amount(0.0), "0");
        assert_eq!(amount(0.01234), "0.012");
        assert_eq!(amount(3.14159), "3.14");
        assert_eq!(amount(42.26), "42.3");
        assert_eq!(amount(12345.6), "12,346");
    }
}
