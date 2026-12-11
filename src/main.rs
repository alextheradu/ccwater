mod amp;
mod antigravity;
mod claude;
mod cline;
mod codebuff;
mod codex;
mod common;
mod continue_dev;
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
mod kitty;
mod openclaw;
mod omniroute;
mod opencode;
mod pi;
mod pricing;
mod qwen;
mod report;
mod roo;
mod usage;
mod water;
mod webui;
mod zed;
mod zcode;


use chrono::{Local, NaiveDate};
use clap::{Parser, Subcommand};
use comfy_table::{
    Attribute, Cell, CellAlignment, Color, ContentArrangement, Table,
    presets::UTF8_FULL_CONDENSED,
};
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
    /// Usage per week (weeks start on Monday)
    Weekly,
    /// Usage per month
    Monthly,
    /// Usage per five-hour block of activity
    Blocks,
    /// Usage per project (working directory), for tools whose logs name one
    Projects,
    /// List the region presets accepted by --region
    Regions,
    /// One line for Claude Code's status line: today's estimate (cached for a minute)
    Statusline,
    /// Open a dashboard in the browser (one local HTML file, no server)
    #[command(alias = "ui")]
    Webui,
    /// A short summary to share
    Share {
        /// Print an SVG badge instead of text
        #[arg(long)]
        svg: bool,
    },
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
    (roo::PROVIDER, roo::roots, roo::parse),
    (continue_dev::PROVIDER, continue_dev::roots, continue_dev::parse),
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
    (zed::PROVIDER, zed::roots, zed::parse),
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

    if cli.command == Some(Command::Statusline) {
        return statusline(&cfg, region.as_deref());
    }

    // Download prices while the logs are read instead of after (the fetch can take seconds).
    let live = std::thread::spawn(move || if cli.offline { None } else { Prices::fetch() });
    let parsed = load_all(&Env::real());
    let in_range = |e: &usage::UsageEvent| {
        let day = e.timestamp.with_timezone(&Local).date_naive();
        cli.since.is_none_or(|s| day >= s) && cli.until.is_none_or(|u| day <= u)
    };
    let events: Vec<_> = usage::dedupe(parsed.events).into_iter().filter(in_range).collect();

    let live = live.join().ok().flatten();
    let prices_source = if live.is_some() { "live" } else { "bundled" };
    let prices = live.unwrap_or_else(Prices::bundled);

    if cli.command == Some(Command::Webui) {
        let total = report::total(&report::aggregate(&events, Group::Model, &cfg, &prices, region.as_deref(), &Local));
        let mut notes = vec![format!(
            "This is an estimate, not a measurement. Logs do not say which datacenter served a request, so {}. Coefficients and their sources: water.toml. Ranges combine each coefficient's bounds as independent uncertainties.",
            attribution(&cfg, region.as_deref())
        )];
        if total.unpriced > 0 {
            notes.push(format!("Cost leaves out {} requests to models without a known price ({prices_source} LiteLLM prices).", thousands(total.unpriced)));
        }
        if parsed.skipped > 0 {
            notes.push(format!("{} malformed log lines were skipped.", thousands(parsed.skipped as u64)));
        }
        notes.push(format!("Generated {} from local logs by ccwater. Run `npx ccwater webui` again to refresh.", webui::generated()));
        let html = webui::page(&events, &cfg, &prices, region.as_deref(), &notes, &Local);
        return match webui::write_and_open(&html) {
            Ok((path, opened)) => {
                println!("{} {}", if opened { "Opened" } else { "Open this file in your browser:" }, path.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ccwater: could not write the dashboard: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let group = match cli.command {
        Some(Command::Daily) => Group::Day,
        Some(Command::Weekly) => Group::Week,
        Some(Command::Monthly) => Group::Month,
        Some(Command::Blocks) => Group::Block,
        Some(Command::Projects) => Group::Project,
        _ => Group::Model,
    };
    let mut rows = report::aggregate(&events, group, &cfg, &prices, region.as_deref(), &Local);
    if group == Group::Project && !cli.json {
        let home = dirs::home_dir().map(|h| h.to_string_lossy().into_owned()).filter(|h| h.len() > 1);
        for r in &mut rows {
            if let Some(rest) = home.as_deref().and_then(|h| r.label.strip_prefix(h)).filter(|rest| rest.is_empty() || rest.starts_with('/')) {
                r.label = format!("~{rest}");
            }
            let chars: Vec<char> = r.label.chars().collect();
            if chars.len() > 60 {
                r.label = format!("{}\u{2026}{}", chars[..24].iter().collect::<String>(), chars[chars.len() - 35..].iter().collect::<String>());
            }
        }
    }
    let total = report::total(&rows);
    let bottles = total.estimate.litres * (1.0 / cfg.bottle_litres);

    if let Some(Command::Share { svg }) = cli.command {
        let since = events.iter().map(|e| e.timestamp).min().map(|t| t.with_timezone(&Local).format("%Y-%m-%d").to_string());
        println!("{}", if svg { share_svg(&total) } else { share_text(&cfg, &total, since.as_deref()) });
        return ExitCode::SUCCESS;
    }

    if cli.json {
        let out = json!({
            "estimate": true,
            "group": match group {
                Group::Model => "model",
                Group::Day => "daily",
                Group::Week => "weekly",
                Group::Month => "monthly",
                Group::Block => "blocks",
                Group::Project => "projects",
            },
            "region": region,
            "prices": prices_source,
            "rows": rows.iter().map(|r| row_json(r, group)).collect::<Vec<_>>(),
            "total": row_json(&total, group),
            "bottles": bottles,
            "bottle_litres": cfg.bottle_litres,
            "comparisons": comparisons(&cfg, &total).iter().map(|(label, n)| json!({ "label": label, "count": n })).collect::<Vec<_>>(),
            "skipped_lines": parsed.skipped,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return ExitCode::SUCCESS;
    }

    let paint = Paint::detect();
    if rows.is_empty() {
        println!("No usage found in the logs of any supported tool.");
        return ExitCode::SUCCESS;
    }
    let mut tail = vec![String::new()];
    tail.extend(match group {
        Group::Day => sparkline(&rows, "Water per active day", paint),
        Group::Block => sparkline(&rows, "Water per 5-hour block", paint),
        _ => bars(&rows, group, paint),
    });
    tail.push(String::new());
    tail.push(format!(
        "  {} {} {}",
        paint.fg(45, "\u{1F4A7}"),
        paint.sgr("1;38;5;45", &format!("\u{2248} {} L of water", amount(total.estimate.litres.mid))),
        paint.sgr(
            "38;5;117",
            &format!(
                "\u{2014} about {} water bottles ({} mL each)",
                if bottles.mid >= 10.0 { thousands(bottles.mid.round() as u64) } else { amount(bottles.mid) },
                (cfg.bottle_litres * 1000.0).round(),
            )
        ),
    ));
    if let Some(g) = gauge(total.estimate.litres, 32, paint) {
        tail.push(format!("     {g}"));
    }
    let co2 = total.estimate.co2_kg;
    tail.push(format!(
        "  {} {}",
        paint.fg(250, "\u{2601}\u{fe0f}"),
        paint.sgr("38;5;250", &format!("\u{2248} {} kg CO\u{2082}e (range {} to {} kg)", amount(co2.mid), amount(co2.low), amount(co2.high))),
    ));
    let count = |n: f64| if n >= 10.0 { thousands(n.round() as u64) } else { format!("{n:.1}") };
    let familiar: Vec<String> = comparisons(&cfg, &total).iter().map(|(label, n)| format!("{} {label}", count(*n))).collect();
    if !familiar.is_empty() {
        tail.push(format!("     {}", paint.sgr("2", &format!("about the same as {}", familiar.join(", ")))));
    }
    tail.push(String::new());
    let mut notes = vec![
        format!("This is an estimate, not a measurement. Logs do not say which datacenter served a request, so {}.", attribution(&cfg, region.as_deref())),
        "Coefficients and their sources: water.toml. Low / high combine each coefficient's bounds as independent uncertainties (in log space), not all extremes at once.".to_string(),
    ];
    if total.unpriced > 0 {
        notes.push(format!("Cost leaves out {} requests to models without a known price ({prices_source} LiteLLM prices).", thousands(total.unpriced)));
    }
    if parsed.skipped > 0 {
        notes.push(format!("{} malformed log lines were skipped.", thousands(parsed.skipped as u64)));
    }

    // Fit one screen: fold table rows until header + table + tail fit the window's height.
    let header = [
        String::new(),
        format!(
            "  {} {}  {}",
            paint.fg(45, "\u{1F4A7}"),
            paint.sgr("1;38;5;45", "ccwater"),
            paint.sgr("2", "\u{00B7} the water behind your AI coding tools"),
        ),
        String::new(),
    ];
    let mut fold = 0;
    let mut t = table(&rows, &total, group, paint, fold);
    if let Some((height, width)) = terminal_size() {
        notes.push("Some rows are folded to fit the window; pipe the output (`| less`) to see every row.".into());
        let fixed: usize = header.iter().chain(&tail).map(|l| screen_lines(l, width)).sum::<usize>()
            + notes.iter().map(|n| screen_lines(&format!("  {n}"), width)).sum::<usize>();
        let budget = height.saturating_sub(fixed + 1); // + 1 for the shell prompt
        let max = foldable(&rows, group);
        while fold < max && t.to_string().lines().count() > budget {
            fold += 1;
            t = table(&rows, &total, group, paint, fold);
        }
        if fold == 0 {
            notes.pop();
        }
    }
    for line in &header {
        println!("{line}");
    }
    println!("{t}");
    for line in &tail {
        println!("{line}");
    }
    for n in &notes {
        println!("  {}", paint.sgr("2", n));
    }
    ExitCode::SUCCESS
}

fn attribution(cfg: &water::Config, region: Option<&str>) -> String {
    match region {
        Some(key) => format!("all usage is attributed to the {} preset (--region)", cfg.regions[key].label),
        None => "each model is attributed to its operator's fleet-average water use (pick one with --region)".into(),
    }
}

fn parse_date(s: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s, "%Y%m%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
        .map_err(|_| format!("expected YYYYMMDD or YYYY-MM-DD, got \"{s}\""))
}

/// How many of each familiar thing in water.toml the total's mid estimate equals.
fn comparisons(cfg: &water::Config, total: &Row) -> Vec<(String, f64)> {
    let e = total.estimate;
    cfg.comparisons
        .iter()
        .map(|c| {
            let n = match (c.litres, c.co2_kg) {
                (Some(litres), _) => e.litres.mid / litres,
                (_, co2) => e.co2_kg.mid / co2.unwrap_or(f64::INFINITY), // parse() checks one is set
            };
            (c.label.clone(), n)
        })
        .collect()
}

fn share_text(cfg: &water::Config, total: &Row, since: Option<&str>) -> String {
    let e = total.estimate;
    let since = since.map(|d| format!(" since {d}")).unwrap_or_default();
    format!(
        "My AI coding tools used about {} L of water ({} to {} L, \u{2248} {} bottles) and {} kg CO\u{2082}e{since}. Estimated from local logs with ccwater: npx ccwater",
        amount(e.litres.mid),
        amount(e.litres.low),
        amount(e.litres.high),
        thousands((e.litres.mid / cfg.bottle_litres).round() as u64),
        amount(e.co2_kg.mid),
    )
}

/// A shields-style badge: "AI water | ≈ N L".
fn share_svg(total: &Row) -> String {
    let (left, right) = ("AI water", format!("\u{2248} {} L", amount(total.estimate.litres.mid)));
    let width = |s: &str| 10 + 7 * s.chars().count();
    let (lw, rw) = (width(left), width(&right));
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="20" role="img" aria-label="{left}: {right}">
<title>{left}: {right} (estimate, ccwater)</title>
<rect width="{lw}" height="20" fill="#555"/><rect x="{lw}" width="{rw}" height="20" fill="#1e88e5"/>
<g fill="#fff" font-family="Verdana,DejaVu Sans,sans-serif" font-size="11" text-anchor="middle">
<text x="{lx}" y="14">{left}</text><text x="{rx}" y="14">{right}</text>
</g>
</svg>"##,
        w = lw + rw,
        lx = lw / 2,
        rx = lw + rw / 2,
    )
}

/// Today's estimate in one line. A full scan takes about a second and Claude Code reruns the
/// status line after every message, so the line is cached for a minute.
fn statusline(cfg: &water::Config, region: Option<&str>) -> ExitCode {
    let cache = dirs::cache_dir().map(|d| d.join("ccwater").join(format!("statusline-{}.txt", region.unwrap_or("default"))));
    let fresh = |p: &PathBuf| {
        let age = p.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        age.is_some_and(|age| age.as_secs() < 60)
    };
    if let Some(line) = cache.as_ref().filter(|p| fresh(p)).and_then(|p| std::fs::read_to_string(p).ok()) {
        println!("{line}");
        return ExitCode::SUCCESS;
    }
    let today = Local::now().date_naive();
    let mut e = water::Estimate::default();
    for event in usage::dedupe(load_all(&Env::real()).events) {
        if event.timestamp.with_timezone(&Local).date_naive() == today {
            e += cfg.estimate(&event, region);
        }
    }
    let line = format!("\u{1f4a7} {} L water \u{b7} {} kg CO\u{2082}e today (est.)", amount(e.litres.mid), amount(e.co2_kg.mid));
    if let Some(path) = &cache {
        // Best effort: without a cache the next call is only slower.
        let _ = path.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(path, &line);
    }
    println!("{line}");
    ExitCode::SUCCESS
}

fn row_json(r: &Row, group: Group) -> serde_json::Value {
    let (label, detail) = match group {
        Group::Model => ("provider", "model"),
        Group::Project => ("project", "providers"),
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
        "co2_kg": r.estimate.co2_kg,
    })
}

/// ANSI styling, on only when stdout is a terminal and NO_COLOR is unset.
#[derive(Clone, Copy)]
struct Paint(bool);

impl Paint {
    fn detect() -> Self {
        use std::io::IsTerminal;
        Paint(std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()))
    }

    fn sgr(self, code: &str, s: &str) -> String {
        if self.0 { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }

    fn fg(self, color: u8, s: &str) -> String {
        self.sgr(&format!("38;5;{color}"), s)
    }

    fn cell(self, s: impl ToString, color: Option<u8>, attrs: &[Attribute]) -> Cell {
        let mut c = Cell::new(s);
        if self.0 {
            if let Some(color) = color {
                c = c.fg(Color::AnsiValue(color));
            }
            c = c.add_attributes(attrs.to_vec());
        }
        c
    }
}

/// 256-colour cyan-to-pink ramp, one per provider (or period) in order of appearance.
const PALETTE: [u8; 8] = [45, 81, 117, 153, 147, 183, 219, 217];

fn label_colors(rows: &[Row]) -> Vec<(&str, u8)> {
    let mut seen: Vec<(&str, u8)> = Vec::new();
    for r in rows {
        if !seen.iter().any(|(l, _)| *l == r.label) {
            seen.push((&r.label, PALETTE[seen.len() % PALETTE.len()]));
        }
    }
    seen
}

/// How many fold steps `table` accepts: providers that can collapse to one row (model view), else
/// rows that can merge into one "earlier" / "others" row.
fn foldable(rows: &[Row], group: Group) -> usize {
    match group {
        Group::Model => collapsible(rows).len(),
        _ => rows.len().saturating_sub(2),
    }
}

/// Providers with more than one model, most models first: the first to collapse when folding.
fn collapsible(rows: &[Row]) -> Vec<&str> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for r in rows {
        match counts.iter_mut().find(|(l, _)| *l == r.label) {
            Some((_, n)) => *n += 1,
            None => counts.push((&r.label, 1)),
        }
    }
    counts.retain(|&(_, n)| n > 1);
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    counts.into_iter().map(|(l, _)| l).collect()
}

/// `fold` > 0 shortens the table to fit a window: in the model view the `fold` providers with
/// the most models show one row each; otherwise `fold + 1` rows merge into one (the oldest
/// periods, or the smallest projects).
fn table(rows: &[Row], total: &Row, group: Group, paint: Paint, fold: usize) -> Table {
    let (label, detail) = match group {
        Group::Model => ("Provider", "Model"),
        Group::Day => ("Day", "Providers"),
        Group::Week => ("Week of", "Providers"),
        Group::Month => ("Month", "Providers"),
        Group::Block => ("Block start", "Providers"),
        Group::Project => ("Project", "Providers"),
    };
    // Change in mid water from the row above, for periods that follow one another.
    let periodic = matches!(group, Group::Day | Group::Week | Group::Month);
    let change = |i: usize| match i.checked_sub(1).map(|p| rows[p].estimate.litres.mid) {
        Some(prev) if periodic && prev > 0.0 => format!("{:+.0}%", (rows[i].estimate.litres.mid / prev - 1.0) * 100.0),
        _ => String::new(),
    };
    let colors = label_colors(rows);
    let color_of = |l: &str| match group {
        Group::Model => colors.iter().find(|(c, _)| *c == l).map(|(_, c)| *c),
        _ => Some(117),
    };
    let mut t = Table::new();
    t.load_style(UTF8_FULL_CONDENSED.with_rounded_corners()).set_content_arrangement(ContentArrangement::Dynamic);
    let mut header =
        vec![label, detail, "Requests", "Tokens", "Cost (USD)", "Energy kWh", "CO\u{2082}e kg", "Water L low", "Water L mid", "Water L high"];
    if periodic {
        header.push("vs prev");
    }
    t.set_header(header.into_iter().map(|h| paint.cell(h, Some(45), &[Attribute::Bold])));
    // kind: 0 = row, 1 = subtotal, 2 = total
    let line = |label: &str, detail: &str, r: &Row, kind: u8, change: String| {
        let money = if r.totals.events > 0 && r.unpriced == r.totals.events { "-".into() } else { money(r.cost) };
        let water: Range = r.estimate.litres;
        let (dim, strong): (&[Attribute], &[Attribute]) = match kind {
            0 => (&[], &[Attribute::Bold]),
            1 => (&[Attribute::Dim, Attribute::Italic], &[Attribute::Italic]),
            _ => (&[Attribute::Bold], &[Attribute::Bold]),
        };
        let label_color = if kind == 2 { Some(255) } else { color_of(label) };
        let detail_color = if r.local { Some(120) } else { None };
        let num = |v: String, color: Option<u8>, attrs: &[Attribute]| {
            paint.cell(v, color, attrs).set_alignment(CellAlignment::Right)
        };
        let mut cells = vec![
            paint.cell(label, label_color, &[Attribute::Bold]),
            paint.cell(detail, detail_color, dim),
            num(thousands(r.totals.events), None, dim),
            num(thousands(r.totals.total()), None, dim),
            num(money, Some(186), dim),
            num(amount(r.estimate.kwh.mid), Some(222), dim),
            num(amount(r.estimate.co2_kg.mid), Some(250), dim),
            num(amount(water.low), Some(110), dim),
            num(amount(water.mid), Some(45), strong),
            num(amount(water.high), Some(110), dim),
        ];
        if periodic {
            cells.push(num(change, None, dim));
        }
        cells
    };
    let collapsed: Vec<&str> = if group == Group::Model { collapsible(rows).into_iter().take(fold).collect() } else { Vec::new() };
    let hidden = if group == Group::Model || fold == 0 { 0 } else { (fold + 1).min(rows.len()) };
    let unit = match group {
        Group::Day => "days",
        Group::Week => "weeks",
        Group::Month => "months",
        Group::Block => "blocks",
        _ => "projects",
    };
    // projects are sorted by water, so the smallest (last) fold; periods fold the oldest (first)
    let (shown, folded) = if group == Group::Project { (0..rows.len() - hidden, rows.len() - hidden..rows.len()) } else { (hidden..rows.len(), 0..hidden) };
    let folded_row = |label: &str| line(label, &format!("{} {unit}", folded.len()), &report::total(&rows[folded.clone()]), 1, String::new());
    if hidden > 0 && group != Group::Project {
        t.add_row(folded_row("earlier"));
    }
    let mut i = shown.start;
    while i < shown.end {
        let same = rows[i..shown.end].iter().take_while(|r| r.label == rows[i].label).count();
        if collapsed.contains(&rows[i].label.as_str()) {
            t.add_row(line(&rows[i].label, &format!("{same} models"), &report::total(&rows[i..i + same]), 0, String::new()));
            i += same;
            continue;
        }
        for (j, r) in rows[i..i + same].iter().enumerate() {
            let detail = if r.local { format!("{} (local)", r.detail) } else { r.detail.clone() };
            t.add_row(line(if j == 0 { &r.label } else { "" }, &detail, r, 0, change(i + j)));
        }
        if group == Group::Model && same > 1 {
            t.add_row(line("", "subtotal", &report::total(&rows[i..i + same]), 1, String::new()));
        }
        i += same;
    }
    if hidden > 0 && group == Group::Project {
        t.add_row(folded_row("others"));
    }
    t.add_row(line("Total", "", total, 2, String::new()));
    t
}

/// Window (rows, columns) when stdout is a terminal.
// shortcut: asks `stty size` on /dev/tty, so no fitting on Windows; upgrade to crossterm (already
// pulled in by comfy-table) as a direct dependency if Windows users want it.
fn terminal_size() -> Option<(usize, usize)> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return None;
    }
    let tty = std::fs::File::open("/dev/tty").ok()?;
    let out = std::process::Command::new("stty").arg("size").stdin(tty).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let mut nums = text.split_whitespace().map(|n| n.parse::<usize>().ok().filter(|&n| n > 0));
    Some((nums.next()??, nums.next()??))
}

/// Screen lines `s` takes in a window `width` columns wide, ANSI styling ignored.
fn screen_lines(s: &str, width: usize) -> usize {
    let mut visible = 0usize;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // SGR ends at 'm'; a kitty image (APC, ESC _ ... ESC \\) ends at '\\'
            let end = if chars.next() == Some('_') { '\\' } else { 'm' };
            chars.by_ref().find(|&c| c == end);
        } else {
            visible += 1;
        }
    }
    visible.div_ceil(width.max(1)).max(1)
}

/// `frac` of `width` cells drawn with eighth blocks; never empty for a non-zero share.
fn bar(frac: f64, width: usize) -> String {
    const PARTS: [char; 8] = [' ', '\u{258F}', '\u{258E}', '\u{258D}', '\u{258C}', '\u{258B}', '\u{258A}', '\u{2589}'];
    let eighths = ((frac.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize).max(usize::from(frac > 0.0));
    let mut s = "\u{2588}".repeat(eighths / 8);
    if eighths % 8 > 0 {
        s.push(PARTS[eighths % 8]);
    }
    s
}

/// Mid-estimate water per provider (model view) or per month, as horizontal bars.
fn bars(rows: &[Row], group: Group, paint: Paint) -> Vec<String> {
    let mut out = Vec::new();
    let colors = label_colors(rows);
    let mut sums: Vec<(&str, u8, f64)> = colors
        .iter()
        .map(|&(l, c)| {
            let group_rows: Vec<Row> = rows.iter().filter(|r| r.label == l).cloned().collect();
            (l, if group == Group::Model { c } else { 117 }, report::total(&group_rows).estimate.litres.mid)
        })
        .collect();
    if group == Group::Model {
        sums.sort_by(|a, b| b.2.total_cmp(&a.2));
    }
    let all: f64 = sums.iter().map(|s| s.2).sum();
    let max = sums.iter().map(|s| s.2).fold(0.0, f64::max);
    if max <= 0.0 {
        return out;
    }
    if group == Group::Project {
        sums.truncate(12); // already sorted by water; a long tail of tiny projects is noise
    }
    let width = sums.iter().map(|s| s.0.chars().count()).max().unwrap_or(0);
    let title = match group {
        Group::Model => "Where the water went",
        Group::Week => "Water per week",
        Group::Project => "Water per project (top 12)",
        _ => "Water per month",
    };
    out.push(format!("  {} {}", paint.sgr("1", title), paint.sgr("2", "(mid estimate)")));
    for (label, color, litres) in sums {
        let share = litres / all * 100.0;
        let share = if share > 0.0 && share < 1.0 { "<1%".to_string() } else { format!("{share:.0}%") };
        out.push(format!(
            "  {} {} {} {}",
            paint.fg(color, &format!("{label:<width$}")),
            paint.fg(color, &format!("{:<30}", bar(litres / max, 30))),
            paint.sgr("1", &format!("{:>8} L", amount(litres))),
            paint.sgr("2", &format!("{share:>4}")),
        ));
    }
    out
}

/// One bar per active day, scaled to the busiest one: pixels where the kitty graphics protocol
/// works, else four rows of eighth blocks (32 steps), which any terminal can show.
fn sparkline(rows: &[Row], title: &str, paint: Paint) -> Vec<String> {
    let values: Vec<f64> = rows.iter().map(|r| r.estimate.litres.mid).collect();
    let max = values.iter().copied().fold(0.0, f64::max);
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else { return Vec::new() };
    if max <= 0.0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let peak = rows.iter().find(|r| r.estimate.litres.mid == max).map_or("", |r| r.label.as_str());
    out.push(format!("  {} {}", paint.sgr("1", title), paint.sgr("2", "(mid estimate)")));
    if paint.0 && kitty::enabled(|k| std::env::var(k).ok()) {
        // the image stays put (C=1) and covers the four lines printed under it
        out.push(format!("  {}", kitty::chart(&values, [0, 215, 255], rows.len().clamp(24, 80), 4)));
        out.extend(std::iter::repeat_n(String::new(), 3));
    } else {
        for line in column_chart(&values, 4) {
            out.push(format!("  {}", paint.fg(45, &line)));
        }
    }
    out.push(format!("  {}", paint.sgr("2", &format!("{} \u{2192} {} \u{00B7} peak {} L on {peak}", first.label, last.label, amount(max)))));
    out
}

/// Vertical bars `height` rows tall, top row first, one column per value. Non-zero values keep
/// at least one eighth so they never vanish.
fn column_chart(values: &[f64], height: usize) -> Vec<String> {
    const EIGHTHS: [char; 8] = ['\u{2581}', '\u{2582}', '\u{2583}', '\u{2584}', '\u{2585}', '\u{2586}', '\u{2587}', '\u{2588}'];
    let max = values.iter().copied().fold(0.0, f64::max);
    let filled: Vec<usize> = values
        .iter()
        .map(|&v| if max > 0.0 && v > 0.0 { ((v / max) * (height * 8) as f64).round().max(1.0) as usize } else { 0 })
        .collect();
    (0..height)
        .rev()
        .map(|row| filled.iter().map(|&f| match f.saturating_sub(row * 8).min(8) { 0 => ' ', n => EIGHTHS[n - 1] }).collect())
        .collect()
}

/// Where mid sits between low and high, on a log scale (the bounds are combined in log space).
fn gauge(r: Range, width: usize, paint: Paint) -> Option<String> {
    if !(r.low > 0.0 && r.high > r.low) {
        return None;
    }
    let pos = (((r.mid / r.low).ln() / (r.high / r.low).ln()).clamp(0.0, 1.0) * (width - 1) as f64).round() as usize;
    // light to deep blue, left to right
    const RAMP: [u8; 6] = [159, 153, 117, 111, 75, 69];
    let track: String = (0..width)
        .map(|i| {
            let c = RAMP[i * RAMP.len() / width];
            if i == pos { paint.sgr("1;38;5;231", "\u{25CF}") } else { paint.fg(c, "\u{2501}") }
        })
        .collect();
    Some(format!(
        "{} {track} {}",
        paint.sgr("2", &format!("low {} L", amount(r.low))),
        paint.sgr("2", &format!("{} L high", amount(r.high))),
    ))
}

fn print_regions(cfg: &water::Config) {
    let paint = Paint::detect();
    let mut t = Table::new();
    t.load_style(UTF8_FULL_CONDENSED.with_rounded_corners()).set_content_arrangement(ContentArrangement::Dynamic);
    t.set_header(
        ["--region", "Preset", "PUE", "On-site WUE L/kWh", "Off-site L/kWh", "Grid g CO\u{2082}e/kWh", "Fleet default for"]
            .map(|h| paint.cell(h, Some(45), &[Attribute::Bold])),
    );
    let r3 = |r: Range| format!("{} / {} / {}", r.low, r.mid, r.high);
    for (key, r) in &cfg.regions {
        let users: Vec<&str> =
            cfg.operators.iter().filter(|(_, op)| &op.region == key).map(|(name, _)| name.as_str()).collect();
        t.add_row([key.clone(), r.label.clone(), r3(r.pue), r3(r.wue), r3(r.offsite), r3(r.carbon), users.join(", ")]);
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
    fn bars_use_eighths_and_never_vanish() {
        assert_eq!(bar(1.0, 4), "\u{2588}".repeat(4));
        assert_eq!(bar(0.75, 2), "\u{2588}\u{258C}"); // 12 of 16 eighths
        assert_eq!(bar(1e-9, 30), "\u{258F}");
        assert_eq!(bar(0.0, 30), "");
    }

    fn rows(pairs: &[(&str, &str)]) -> Vec<Row> {
        pairs.iter().map(|&(label, detail)| Row { label: label.into(), detail: detail.into(), ..Row::default() }).collect()
    }

    #[test]
    fn folding_collapses_the_biggest_provider_first() {
        let r = rows(&[("claude", "a"), ("claude", "b"), ("claude", "c"), ("codex", "x"), ("codex", "y"), ("grok", "z")]);
        assert_eq!(foldable(&r, Group::Model), 2);
        let t = table(&r, &report::total(&r), Group::Model, Paint(false), 1).to_string();
        assert!(t.contains("3 models") && !t.contains(" a ") && t.contains(" x ") && t.contains(" z "));
    }

    #[test]
    fn folding_merges_oldest_periods_and_smallest_projects() {
        let r = rows(&[("d1", ""), ("d2", ""), ("d3", ""), ("d4", ""), ("d5", "")]);
        assert_eq!(foldable(&r, Group::Day), 3);
        let t = table(&r, &report::total(&r), Group::Day, Paint(false), 2).to_string();
        assert!(t.contains("earlier") && t.contains("3 days") && !t.contains("d3") && t.contains("d4"));
        let t = table(&r, &report::total(&r), Group::Project, Paint(false), 2).to_string();
        assert!(t.contains("others") && t.contains("3 projects") && t.contains("d2") && !t.contains("d3"));
    }

    #[test]
    fn screen_lines_ignore_styling_and_wrap() {
        assert_eq!(screen_lines("\x1b[1;38;5;45mabcd\x1b[0m", 4), 1);
        assert_eq!(screen_lines("abcde", 4), 2);
        assert_eq!(screen_lines("", 4), 1);
        assert_eq!(screen_lines("  \x1b_Ga=T;AAAA\x1b\\", 80), 1);
    }

    #[test]
    fn column_chart_stacks_eighths_and_keeps_tiny_values() {
        // 16 eighths over 2 rows: 8 -> full, 4 -> half (8 eighths), 0 -> blank, tiny -> one eighth
        let lines = column_chart(&[8.0, 4.0, 0.0, 1e-9], 2);
        assert_eq!(lines, ["\u{2588}   ", "\u{2588}\u{2588} \u{2581}"]);
    }

    #[test]
    fn gauge_puts_mid_on_a_log_scale() {
        let plain = Paint(false);
        let g = gauge(Range { low: 1.0, mid: 10.0, high: 100.0 }, 5, plain).unwrap();
        assert_eq!(g, "low 1.00 L \u{2501}\u{2501}\u{25CF}\u{2501}\u{2501} 100.0 L high");
        assert!(gauge(Range { low: 0.0, mid: 0.0, high: 0.0 }, 5, plain).is_none());
    }

    #[test]
    fn every_provider_has_a_unique_name() {
        let mut names: Vec<&str> = PROVIDERS.iter().map(|p| p.0).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), PROVIDERS.len());
    }
}
