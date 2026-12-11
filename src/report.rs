//! Grouping events into report rows, and rendering them as a table or JSON.

use crate::pricing::Prices;
use crate::usage::{Totals, UsageEvent};
use crate::water::{self, Estimate};
use chrono::{DateTime, Datelike, DurationRound, TimeDelta, TimeZone, Utc};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Group {
    Model,
    Day,
    /// Weeks starting on Monday, labelled by that Monday.
    Week,
    Month,
    /// Five-hour windows of activity, as in ccusage's `blocks`.
    Block,
    /// The project (working directory) a log names.
    Project,
}

/// Length of one activity block.
const BLOCK: TimeDelta = TimeDelta::hours(5);

/// Start of the block each event falls in, by index. A block starts at the hour of its first
/// event and ends five hours later; a later event, or one after a five-hour gap, starts the next.
fn block_starts(events: &[UsageEvent]) -> Vec<DateTime<Utc>> {
    let mut order: Vec<usize> = (0..events.len()).collect();
    order.sort_by_key(|&i| events[i].timestamp);
    let mut starts = vec![DateTime::UNIX_EPOCH; events.len()];
    let mut current: Option<(DateTime<Utc>, DateTime<Utc>)> = None; // (start, last event)
    for i in order {
        let at = events[i].timestamp;
        let start = match current {
            Some((start, last)) if at < start + BLOCK && at - last < BLOCK => start,
            _ => at.duration_trunc(TimeDelta::hours(1)).unwrap_or(at),
        };
        current = Some((start, at));
        starts[i] = start;
    }
    starts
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
    let blocks = if group == Group::Block { block_starts(events) } else { Vec::new() };
    let mut rows: BTreeMap<(String, String, bool), (Row, BTreeSet<&str>)> = BTreeMap::new();
    for (i, e) in events.iter().enumerate() {
        let local_time = e.timestamp.with_timezone(tz);
        let period = |label: String| (label, String::new(), false);
        let key = match group {
            Group::Model => (e.provider.to_string(), e.model.clone(), e.local),
            Group::Day => period(local_time.format("%Y-%m-%d").to_string()),
            Group::Week => {
                let monday = local_time.date_naive() - TimeDelta::days(local_time.weekday().num_days_from_monday().into());
                period(monday.format("%Y-%m-%d").to_string())
            }
            Group::Month => period(local_time.format("%Y-%m").to_string()),
            Group::Block => period(blocks[i].with_timezone(tz).format("%Y-%m-%d %H:%M").to_string()),
            Group::Project => period(e.project.clone().unwrap_or_else(|| "(unknown)".into())),
        };
        let (row, providers) = rows.entry(key).or_default();
        row.add(e, prices.cost(e), cfg.estimate(e, region));
        providers.insert(e.provider);
    }
    let mut rows: Vec<Row> = rows
        .into_iter()
        .map(|((label, detail, local), (row, providers))| Row {
            detail: if group == Group::Model { detail } else { providers.into_iter().collect::<Vec<_>>().join(", ") },
            label,
            local,
            ..row
        })
        .collect();
    if group == Group::Project {
        rows.sort_by(|a, b| b.estimate.litres.mid.total_cmp(&a.estimate.litres.mid));
    }
    rows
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
carbon  = { low = 500.0, mid = 500.0, high = 500.0 }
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
    fn weeks_start_on_monday() {
        // 2026-12-06 is a Sunday, 2026-12-07 a Monday
        let events = [ev("a", "m1", "2026-12-06", 1), ev("a", "m1", "2026-12-07", 1), ev("a", "m1", "2026-12-13", 1)];
        let weeks: Vec<_> = run(&events, Group::Week).iter().map(|r| (r.label.clone(), r.totals.events)).collect();
        assert_eq!(weeks, [("2026-11-30".to_string(), 1), ("2026-12-07".to_string(), 2)]);
    }

    #[test]
    fn blocks_start_on_the_hour_and_end_after_five_hours_or_a_five_hour_gap() {
        let at = |t: &str| UsageEvent::new("a", "m1", format!("2026-12-10T{t}:00Z").parse().unwrap());
        // 09:40 opens 09:00-14:00; 13:59 joins; 14:10 is past the end; 19:20 follows a 5h+ gap
        let events = [at("13:59"), at("09:40"), at("14:10"), at("19:20"), at("19:30")];
        let blocks: Vec<_> = run(&events, Group::Block).iter().map(|r| (r.label.clone(), r.totals.events)).collect();
        assert_eq!(
            blocks,
            [("2026-12-10 09:00".to_string(), 2), ("2026-12-10 14:00".to_string(), 1), ("2026-12-10 19:00".to_string(), 2)]
        );
    }

    #[test]
    fn projects_group_by_logged_project_and_sort_by_water() {
        let in_project = |p: Option<&str>, output| UsageEvent { project: p.map(Into::into), ..ev("a", "m1", "2026-01-01", output) };
        let events = [in_project(Some("/small"), 1), in_project(None, 2), in_project(Some("/big"), 500), in_project(Some("/big"), 500)];
        let rows: Vec<_> = run(&events, Group::Project).iter().map(|r| (r.label.clone(), r.totals.events)).collect();
        assert_eq!(rows, [("/big".to_string(), 2), ("(unknown)".to_string(), 1), ("/small".to_string(), 1)]);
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
