mod amp;
mod antigravity;
mod claude;
mod cline;
mod codebuff;
mod codex;
mod common;
mod copilot;
mod droid;
mod dsh;
mod fx;
mod gemini;
mod goose;
mod grok;
mod hermes;
mod kilo;
mod kimi;
mod openclaw;
mod omniroute;
mod opencode;
mod pi;
mod pricing;
mod qwen;
mod report;
mod usage;
mod water;
mod zcode;


use chrono::{Local, NaiveDate};
use clap::{Parser, Subcommand};
use comfy_table::{Cell, CellAlignment, ContentArrangement, Table, presets::UTF8_FULL_CONDENSED};
use common::Env;
use pricing::Prices;
use report::{Group, Row, amount, money, thousands};
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;
use usage::Parsed;
use water::Range;

#[derive(Parser)]
#[command(name = "ccwater", version, about = "Estimate how much water your AI coding tools used, from their local logs.")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Print JSON instead of a table
    #[arg(long, global = true)]
    json: bool,
    /// Only usage on or after this local date (YYYYMMDD or YYYY-MM-DD)
    #[arg(long, global = true, value_parser = parse_date)]
    since: Option<NaiveDate>,
    /// Only usage on or before this local date (YYYYMMDD or YYYY-MM-DD)
    #[arg(long, global = true, value_parser = parse_date)]
    until: Option<NaiveDate>,
    /// Attribute all usage to one region preset from water.toml (list them with `ccwater regions`)
    #[arg(long, global = true)]
    region: Option<String>,
    /// Use the bundled price snapshot instead of downloading LiteLLM's current prices
    #[arg(long, global = true)]
    offline: bool,
}

#[derive(Subcommand, Clone, Copy, PartialEq)]
enum Command {
    /// Usage per day
    Daily,
    /// Usage per month
    Monthly,
    /// List the region presets accepted by --region
    Regions,
}

/// Every supported tool, in report order: (name, where its logs live, how to parse them).
type Provider = (&'static str, fn(&Env) -> Vec<PathBuf>, fn(&[PathBuf]) -> Parsed);
const PROVIDERS: &[Provider] = &[
    (claude::PROVIDER, claude::roots, claude::parse),
    (codex::PROVIDER, codex::roots, codex::parse),
    (opencode::PROVIDER, opencode::roots, opencode::parse),
    (amp::PROVIDER, amp::roots, amp::parse),
    (droid::PROVIDER, droid::roots, droid::parse),
    (codebuff::PROVIDER, codebuff::roots, codebuff::parse),
    (cline::PROVIDER, cline::roots, cline::parse),
    (hermes::PROVIDER, hermes::roots, hermes::parse),
    (pi::PROVIDER, pi::roots, pi::parse),
    (goose::PROVIDER, goose::roots, goose::parse),
    (openclaw::PROVIDER, openclaw::roots, openclaw::parse),
    (kilo::PROVIDER, kilo::roots, kilo::parse),
    (kimi::PROVIDER, kimi::roots, kimi::parse),
    (qwen::PROVIDER, qwen::roots, qwen::parse),
    (copilot::PROVIDER, copilot::roots, copilot::parse),
    (gemini::PROVIDER, gemini::roots, gemini::parse),
    (antigravity::PROVIDER, antigravity::roots, antigravity::parse),
    (grok::PROVIDER, grok::roots, grok::parse),
    (zcode::PROVIDER, zcode::roots, zcode::parse),
    (dsh::PROVIDER, dsh::roots, dsh::parse),
    (fx::PROVIDER, fx::roots, fx::parse),
    (omniroute::PROVIDER, omniroute::roots, omniroute::parse),
];

fn load_all(env: &Env) -> Parsed {
    let mut all = Parsed::default();
    for (_, roots, parse) in PROVIDERS {
        let parsed = parse(&roots(env));
        all.events.extend(parsed.events);
        all.skipped += parsed.skipped;
    }
    all
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cfg = match water::Config::parse(water::BUNDLED) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("ccwater: {e}");
            return ExitCode::FAILURE;
        }
    };
    if cli.command == Some(Command::Regions) {
        print_regions(&cfg);
        return ExitCode::SUCCESS;
    }
    let region = match cli.region.as_deref().map(|r| (r, cfg.region_key(r))) {
        None => None,
        Some((_, Some(key))) => Some(key.to_string()),
        Some((name, None)) => {
            let known: Vec<&str> = cfg.regions.keys().map(String::as_str).collect();
            eprintln!("ccwater: unknown region \"{name}\". Known regions: {}", known.join(", "));
            return ExitCode::from(2);
        }
    };

    let parsed = load_all(&Env::real());
    let in_range = |e: &usage::UsageEvent| {
        let day = e.timestamp.with_timezone(&Local).date_naive();
        cli.since.is_none_or(|s| day >= s) && cli.until.is_none_or(|u| day <= u)
    };
    let events: Vec<_> = usage::dedupe(parsed.events).into_iter().filter(in_range).collect();

    let live = if cli.offline { None } else { Prices::fetch() };
    let prices_source = if live.is_some() { "live" } else { "bundled" };
    let prices = live.unwrap_or_else(Prices::bundled);

    let group = match cli.command {
        Some(Command::Daily) => Group::Day,
        Some(Command::Monthly) => Group::Month,
        _ => Group::Model,
    };
    let rows = report::aggregate(&events, group, &cfg, &prices, region.as_deref(), &Local);
    let total = report::total(&rows);
    let bottles = total.estimate.litres * (1.0 / cfg.bottle_litres);

    if cli.json {
        let out = json!({
            "estimate": true,
            "group": match group { Group::Model => "model", Group::Day => "daily", Group::Month => "monthly" },
            "region": region,
            "prices": prices_source,
            "rows": rows.iter().map(|r| row_json(r, group)).collect::<Vec<_>>(),
            "total": row_json(&total, group),
            "bottles": bottles,
            "bottle_litres": cfg.bottle_litres,
            "skipped_lines": parsed.skipped,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return ExitCode::SUCCESS;
    }

    if rows.is_empty() {
        println!("No usage found in the logs of any supported tool.");
        return ExitCode::SUCCESS;
    }
    println!("{}", table(&rows, &total, group));
    println!();
    println!(
        "\u{2248} {} water bottles ({} mL each); range {} to {} L.",
        if bottles.mid >= 10.0 { thousands(bottles.mid.round() as u64) } else { amount(bottles.mid) },
        (cfg.bottle_litres * 1000.0).round(),
        amount(total.estimate.litres.low),
        amount(total.estimate.litres.high),
    );
    println!();
    let attribution = match &region {
        Some(key) => format!("all usage is attributed to the {} preset (--region)", cfg.regions[key].label),
        None => "each model is attributed to its operator's fleet-average water use (pick one with --region)".into(),
    };
    println!("This is an estimate, not a measurement. Logs do not say which datacenter served a request, so {attribution}.");
    println!("Coefficients and their sources: water.toml. Low / high combine each coefficient's bounds as independent uncertainties (in log space), not all extremes at once.");
    if total.unpriced > 0 {
        println!("Cost leaves out {} requests to models without a known price ({prices_source} LiteLLM prices).", thousands(total.unpriced));
    }
    if parsed.skipped > 0 {
        println!("{} malformed log lines were skipped.", thousands(parsed.skipped as u64));
    }
    ExitCode::SUCCESS
}

fn parse_date(s: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s, "%Y%m%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
        .map_err(|_| format!("expected YYYYMMDD or YYYY-MM-DD, got \"{s}\""))
}

fn row_json(r: &Row, group: Group) -> serde_json::Value {
    let (label, detail) = match group {
        Group::Model => ("provider", "model"),
        _ => ("period", "providers"),
    };
    let t = &r.totals;
    json!({
        label: r.label,
        detail: r.detail,
        "local": r.local,
        "requests": t.events,
        "input_tokens": t.input,
        "output_tokens": t.output,
        "reasoning_tokens": t.reasoning,
        "cache_read_tokens": t.cache_read,
        "cache_write_tokens": t.cache_write,
        "total_tokens": t.total(),
        "cost_usd": r.cost,
        "unpriced_requests": r.unpriced,
        "energy_kwh": r.estimate.kwh,
        "water_litres": r.estimate.litres,
    })
}

fn table(rows: &[Row], total: &Row, group: Group) -> Table {
    let (label, detail) = match group {
        Group::Model => ("Provider", "Model"),
        Group::Day => ("Day", "Providers"),
        Group::Month => ("Month", "Providers"),
    };
    let mut t = Table::new();
    t.load_style(UTF8_FULL_CONDENSED).set_content_arrangement(ContentArrangement::Dynamic).set_header([
        label, detail, "Requests", "Tokens", "Cost (USD)", "Energy kWh", "Water L low", "Water L mid", "Water L high",
    ]);
    let line = |label: &str, detail: &str, r: &Row| {
        let money = if r.totals.events > 0 && r.unpriced == r.totals.events { "-".into() } else { money(r.cost) };
        let water: Range = r.estimate.litres;
        let mut cells = vec![Cell::new(label), Cell::new(detail)];
        cells.extend(
            [
                thousands(r.totals.events),
                thousands(r.totals.total()),
                money,
                amount(r.estimate.kwh.mid),
                amount(water.low),
                amount(water.mid),
                amount(water.high),
            ]
            .map(|v| Cell::new(v).set_alignment(CellAlignment::Right)),
        );
        cells
    };
    let mut i = 0;
    while i < rows.len() {
        let same = rows[i..].iter().take_while(|r| r.label == rows[i].label).count();
        for r in &rows[i..i + same] {
            let detail = if r.local { format!("{} (local)", r.detail) } else { r.detail.clone() };
            t.add_row(line(&r.label, &detail, r));
        }
        if group == Group::Model && same > 1 {
            t.add_row(line("", "subtotal", &report::total(&rows[i..i + same])));
        }
        i += same;
    }
    t.add_row(line("Total", "", total));
    t
}

fn print_regions(cfg: &water::Config) {
    let mut t = Table::new();
    t.load_style(UTF8_FULL_CONDENSED).set_content_arrangement(ContentArrangement::Dynamic).set_header([
        "--region", "Preset", "PUE", "On-site WUE L/kWh", "Off-site L/kWh", "Fleet default for",
    ]);
    let r3 = |r: Range| format!("{} / {} / {}", r.low, r.mid, r.high);
    for (key, r) in &cfg.regions {
        let users: Vec<&str> =
            cfg.operators.iter().filter(|(_, op)| &op.region == key).map(|(name, _)| name.as_str()).collect();
        t.add_row([key.clone(), r.label.clone(), r3(r.pue), r3(r.wue), r3(r.offsite), users.join(", ")]);
    }
    println!("{t}");
    println!("Values are low / mid / high. Sources: water.toml.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_parse_in_both_forms_and_reject_garbage() {
        let want = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        assert_eq!(parse_date("20260309"), Ok(want));
        assert_eq!(parse_date("2026-03-09"), Ok(want));
        assert!(parse_date("March").is_err());
    }

    #[test]
    fn every_provider_has_a_unique_name() {
        let mut names: Vec<&str> = PROVIDERS.iter().map(|p| p.0).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), PROVIDERS.len());
    }
}
