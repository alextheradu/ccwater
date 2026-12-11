//! `ccwater webui`: one self-contained HTML page (inline CSS, SVG and script; no server, no
//! network) with the usage embedded as JSON, written to the cache directory and opened in the
//! default browser. The page itself is `assets/webui.html`.

use crate::pricing::Prices;
use crate::usage::{Totals, UsageEvent};
use crate::water::{self, Estimate};
use chrono::{Local, TimeZone};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const TEMPLATE: &str = include_str!("../assets/webui.html");
const SLOT: &str = "__CCWATER_DATA__";

/// The page with one row per (local day, provider, model, local) and `notes` as its footer.
pub fn page<Tz: TimeZone>(
    events: &[UsageEvent],
    cfg: &water::Config,
    prices: &Prices,
    region: Option<&str>,
    notes: &[String],
    tz: &Tz,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut groups: BTreeMap<(String, &str, &str, bool), (Totals, f64, Estimate)> = BTreeMap::new();
    for e in events {
        let day = e.timestamp.with_timezone(tz).format("%Y-%m-%d").to_string();
        let (totals, cost, estimate) = groups.entry((day, e.provider, &e.model, e.local)).or_default();
        totals.add(e);
        *cost += prices.cost(e).unwrap_or(0.0);
        *estimate += cfg.estimate(e, region);
    }
    let range = |r: water::Range| [r.low, r.mid, r.high];
    let rows: Vec<_> = groups
        .into_iter()
        .map(|((d, p, m, l), (t, usd, e))| {
            json!({ "d": d, "p": p, "m": m, "l": l, "n": t.events, "t": t.total(), "usd": usd,
                    "kwh": e.kwh.mid, "w": range(e.litres), "c": range(e.co2_kg) })
        })
        .collect();
    let data = json!({
        "rows": rows,
        "bottle_litres": cfg.bottle_litres,
        "comparisons": cfg.comparisons.iter().map(|c| json!({ "label": c.label, "litres": c.litres, "co2_kg": c.co2_kg })).collect::<Vec<_>>(),
        "notes": notes,
        "version": env!("CARGO_PKG_VERSION"),
    });
    // Inside <script> a "</script>" in a model name would end the block: `<` only occurs in
    // JSON strings, where < means the same.
    let data = data.to_string().replace('<', "\\u003c");
    TEMPLATE.replacen(SLOT, &data, 1)
}

/// Write the page and open it. Returns the path, and whether a browser was started.
pub fn write_and_open(html: &str) -> std::io::Result<(PathBuf, bool)> {
    let dir = dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("ccwater");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("ccwater.html");
    std::fs::write(&path, html)?;
    Ok((path.clone(), open(&path)))
}

fn open(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(path).status().is_ok_and(|s| s.success())
}

/// Today's local date, for the footer.
pub fn generated() -> String {
    Local::now().format("%Y-%m-%d %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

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

    fn data(html: &str) -> serde_json::Value {
        let start = html.find("<script type=\"application/json\" id=\"data\">").unwrap();
        let rest = &html[start..];
        let body = &rest[rest.find('>').unwrap() + 1..rest.find("</script>").unwrap()];
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn rows_sum_per_day_provider_and_model_and_names_cannot_close_the_script() {
        let cfg = water::Config::parse(CFG).unwrap();
        let prices = Prices::parse(r#"{"m1": {"input_cost_per_token": 1e-6, "output_cost_per_token": 1e-6}}"#).unwrap();
        let ev = |model: &str, ts: &str, output| UsageEvent { output, ..UsageEvent::new("a", model, ts.parse().unwrap()) };
        let events = [
            ev("m1", "2026-01-01T09:00:00Z", 250_000),
            ev("m1", "2026-01-01T18:00:00Z", 250_000),
            ev("m1", "2026-01-02T09:00:00Z", 1),
            ev("</script><b>", "2026-01-02T09:00:00Z", 1),
        ];
        let html = page(&events, &cfg, &prices, None, &["an estimate".into()], &Utc);
        assert!(!html.contains(SLOT));
        assert!(!html.contains("</script><b>"));
        let d = data(&html);
        let rows = d["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let first = &rows[0];
        assert_eq!((first["d"].as_str(), first["m"].as_str(), first["n"].as_u64()), (Some("2026-01-01"), Some("m1"), Some(2)));
        assert!((first["usd"].as_f64().unwrap() - 0.5).abs() < 1e-9);
        assert!((first["w"][1].as_f64().unwrap() - 1.0).abs() < 1e-9); // 0.5M output = 1 kWh x 1 L/kWh
        assert_eq!(rows[1]["m"], "</script><b>");
        assert_eq!(d["notes"][0], "an estimate");
    }
}
