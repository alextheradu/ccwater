# ccwater

Rust CLI, later shipped via npm (`npx ccwater`). Reads local logs from AI coding tools and
estimates how much water that usage consumed. Modeled on ccusage (MIT,
github.com/ryoppippi/ccusage) — keep the credit in the README.

## Architecture

One module per provider (`src/claude.rs`, later `codex.rs`, `opencode.rs`, ...), each returning
`usage::Parsed { events: Vec<UsageEvent>, skipped }`. Dedupe, pricing, water math and table
output are shared.

```rust
struct UsageEvent { provider, model: String, timestamp: DateTime<Utc>,
  input: u64 /* UNCACHED only */, output: u64 /* includes reasoning */,
  cache_read: u64, cache_write: u64, reasoning: u64,
  dedupe_key: Option<String> /* provider-scoped; consumed by usage::dedupe */ }
```

## Rules

- `input` is always uncached. Each parser normalises before returning.
- For every provider, write a small fake log fixture (`tests/fixtures/<provider>/`) and a
  failing test BEFORE the parser.
- Missing provider directory = skip quietly. Malformed line = skip and count. Never panic.
- Water coefficients live in `water.toml`, never in code. Always print low / mid / high.
- Open SQLite files read-only. Never write to any tool's log directory.
- Keep dependencies few: clap, serde, serde_json, walkdir, rusqlite (bundled), chrono,
  comfy-table, ureq, dirs. Ask before adding others.
- Say in the output that the result is an estimate.
- Stop after each phase, show real output from the user's machine, wait for their OK.

## Log formats

**Claude Code** — `~/.claude/projects/**/*.jsonl` (also `~/.config/claude/projects`;
`CLAUDE_CONFIG_DIR` overrides, comma-separated). Lines with `type == "assistant"`. Read
`message.model`, `message.id`, top-level `requestId` and `timestamp`. `message.usage` has
`input_tokens` (already uncached), `output_tokens`, `cache_read_input_tokens`,
`cache_creation_input_tokens`, `output_tokens_details.thinking_tokens` (the object can be
null). `usage.iterations[]` repeats the top-level totals: use top-level only. Dedupe by
`message.id` + `requestId`. `model == "<synthetic>"` lines are client-side error placeholders
with zero tokens: ignore them. `usage.inference_geo` is usually `"global"`.

**Codex** — `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` and `archived_sessions/`
(`CODEX_HOME` overrides). Lines with `type == "event_msg"` and
`payload.type == "token_count"`. Use `payload.info.last_token_usage` (per-turn):
`input_tokens`, `cached_input_tokens`, `cache_write_input_tokens`, `output_tokens`,
`reasoning_output_tokens`. `cached_input_tokens` is INSIDE `input_tokens`, so subtract it.
Reasoning is inside `output_tokens`. Model comes from the latest `turn_context` line
(`payload.model`). `payload.info` can be missing. Skip events whose `total_token_usage` equals
the previous one. Sessions with `session_meta.payload.forked_from_id` replay the parent's
history — don't count it twice.

**OpenCode** — SQLite at `~/.local/share/opencode/opencode.db`. Table
`message(id, session_id, time_created, time_updated, data)`; `data` is JSON. Rows with
`data.role == "assistant"`. `data.tokens`: `input`, `output`, `reasoning`, `cache.read`,
`cache.write`. `data.modelID`, `data.providerID`, `data.time.created` (ms epoch).
`providerID == "ollama"` ran locally: report it separately with zero datacenter water.

**Gemini CLI** — `~/.gemini/tmp/*/chats/*.json(l)`. **Antigravity** —
`~/.gemini/antigravity/conversations/` (SQLite + protobuf blobs). Both formats are
unverified: read ccusage's adapters for them before writing anything.

## Water math

`water_L = energy_kWh × (onsite_WUE + offsite_L_per_kWh)`.
Energy from tokens: Wh per million output / input / cache-read tokens, per model tier. Cache
reads get their own much lower rate — they are most of an agent's tokens. Every number in
`water.toml` carries a comment citing its source (Google's Gemini per-prompt disclosure, Ren
et al. "Making AI Less Thirsty", EcoLogits).

Region: logs do not reveal the datacenter. Default each provider to its cloud's published
fleet-average WUE, keep low/mid/high bounds for both on-site WUE and off-site grid water, and
add a `--region` flag that picks a preset from `water.toml`. Use `inference_geo` only when it
names a real region.

## Phases

1. UsageEvent + Claude Code parser. Print token totals per model. **(done, awaiting OK)**
2. Codex parser. Compare totals with `npx ccusage@latest` and `npx @ccusage/codex@latest` and
   explain any gap.
3. `water.toml` + water math + table: per provider, per model, total, plus a fun line like
   "≈ N water bottles".
4. Pricing from LiteLLM's `model_prices_and_context_window.json`, with a bundled copy as
   offline fallback and fuzzy model-name matching.
5. OpenCode, then Gemini, then Antigravity.
6. daily / monthly / `--json` / `--since` flags.
7. cargo-dist with the npm installer so `npx ccwater` works. Do not publish.

## Commands

`cargo test` · `cargo run --release`
