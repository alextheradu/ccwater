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
mod gemini;
mod goose;
mod grok;
mod hermes;
mod kilo;
mod kimi;
mod openclaw;
mod opencode;
mod pi;
mod pricing;
mod qwen;
mod usage;
mod water;
mod zcode;

use common::Env;
use std::path::PathBuf;
use usage::{Parsed, Totals};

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

fn main() {
    let parsed = load_all(&Env::real());
    let raw = parsed.events.len();
    let events = usage::dedupe(parsed.events);

    let mut grand = Totals::default();
    events.iter().for_each(|e| grand.add(e));

    let header = ["Provider", "Model", "Requests", "Input", "Output", "(Reasoning)", "Cache read", "Cache write", "Total"];
    let mut rows: Vec<[String; 9]> = usage::totals_by_model(&events)
        .iter()
        .map(|((provider, model), t)| row(provider, model, t))
        .collect();
    rows.push(row("TOTAL", "", &grand));

    let width = |i: usize| rows.iter().map(|r| r[i].len()).chain([header[i].len()]).max().unwrap_or(0);
    let print = |cells: &[String; 9]| {
        let line: Vec<String> = (0..9)
            .map(|i| if i < 2 { format!("{:<w$}", cells[i], w = width(i)) } else { format!("{:>w$}", cells[i], w = width(i)) })
            .collect();
        println!("{}", line.join("  "));
    };
    print(&header.map(String::from));
    rows.iter().for_each(print);

    println!("\n{} duplicate log lines dropped.", thousands((raw - events.len()) as u64));
    if parsed.skipped > 0 {
        println!("{} malformed lines skipped.", thousands(parsed.skipped as u64));
    }
}

fn row(provider: &str, model: &str, t: &Totals) -> [String; 9] {
    [
        provider.to_string(),
        model.to_string(),
        thousands(t.events),
        thousands(t.input),
        thousands(t.output),
        thousands(t.reasoning),
        thousands(t.cache_read),
        thousands(t.cache_write),
        thousands(t.total()),
    ]
}

fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn thousands_groups_digits() {
        assert_eq!(super::thousands(0), "0");
        assert_eq!(super::thousands(999), "999");
        assert_eq!(super::thousands(1000), "1,000");
        assert_eq!(super::thousands(1234567), "1,234,567");
    }
}
