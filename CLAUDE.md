# ccwater

Rust CLI, later shipped via npm (`npx ccwater`). Reads local logs from AI coding tools and
estimates how much water that usage consumed. Modeled on ccusage (MIT,
github.com/ryoppippi/ccusage) — keep the credit in the README.

## Architecture

One module per provider (`src/claude.rs`, `src/codex.rs`, ... `src/copilot/`), each exposing
`PROVIDER`, `roots(&Env) -> Vec<PathBuf>` (pure) and `parse(&[PathBuf]) -> Parsed`, registered
in `PROVIDERS` in `src/main.rs`. Shared: `common.rs` (env with `~` expansion, file walk,
zstd-aware line reader, read-only SQLite `open_ro`, `is_local_provider`), `usage.rs`
(`UsageEvent`, first-wins `dedupe`), `water.rs` (water.toml + math), `pricing.rs` (LiteLLM,
bundled snapshot in `assets/litellm-prices.json`, fuzzy names), `report.rs` (grouping), CLI and
rendering in `main.rs`. ccusage's adapters are the reference for every format
(`rust/adapters/<name>/` in github.com/ryoppippi/ccusage).

```rust
struct UsageEvent { provider, model: String, timestamp: DateTime<Utc>,
  input: u64 /* UNCACHED only */, output: u64 /* includes reasoning */,
  cache_read: u64, cache_write: u64, cache_write_1h: u64 /* part of cache_write, priced higher */,
  reasoning: u64,
  dedupe_key: Option<String> /* provider-scoped; consumed by usage::dedupe */,
  local: bool /* ran on the user's machine: zero datacenter water */,
  region: Option<String> /* real region named by the log, matched to water.toml presets */,
  project: Option<String> /* working directory the session started in, when logged */ }
```

Dedupe rules that are not first-wins (larger copy wins, merges, replay removal) stay inside
the provider's `parse` and leave `dedupe_key` as None.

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
- Construct events with `UsageEvent { .., ..UsageEvent::new(provider, model, ts) }` so new
  fields do not break every provider.
- Tokens a log reports only as an unsplit total have no bucket and are dropped (marked
  `shortcut:` where it happens).

## Log formats

**Claude Code** — `~/.claude/projects/**/*.jsonl` (also `~/.config/claude/projects`;
`CLAUDE_CONFIG_DIR` overrides, comma-separated). Lines with `type == "assistant"`. Read
`message.model`, `message.id`, top-level `requestId` and `timestamp`. `message.usage` has
`input_tokens` (already uncached), `output_tokens`, `cache_read_input_tokens`,
`cache_creation_input_tokens`, `output_tokens_details.thinking_tokens` (the object can be
null). `cache_creation.ephemeral_1h_input_tokens` is the 1-hour part of the cache writes, priced at
LiteLLM's `cache_creation_input_token_cost_above_1hr` (kept in the bundled snapshot). `usage.iterations[]` repeats the top-level totals: use top-level only. Dedupe by
`message.id` + `requestId`; among copies keep the main-thread one, then the largest. A
sidechain file can replay a parent message under a new requestId: same session + message id
with any `isSidechain: true` copy keeps the parent copy only. `usage.iterations[]` entries with
`type: "advisor_message"` are extra usage under their own model. Older versions wrap subagent
responses in `type: "progress"` lines under `data.message`. `model == "<synthetic>"` lines are
client-side error placeholders: ignore them. `usage.inference_geo` is usually `"global"`. Claude Desktop Cowork sessions (`~/Library/Application Support/Claude/local-agent-mode-sessions/**/.claude/projects`, Windows `AppData/Roaming/Claude/...`) are the same format, read as extra Claude roots; their `audit.jsonl` repeats the transcript without `requestId` and is skipped.

**Codex** — `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` and `archived_sessions/`
(`CODEX_HOME` overrides). Lines with `type == "event_msg"` and
`payload.type == "token_count"`. Use `payload.info.last_token_usage` (per-turn):
`input_tokens`, `cached_input_tokens`, `cache_write_input_tokens`, `output_tokens`,
`reasoning_output_tokens`. `cached_input_tokens` is INSIDE `input_tokens`, so subtract it.
Reasoning is inside `output_tokens`. Model comes from the latest `turn_context` line
(`payload.model`). `payload.info` can be missing. Skip events whose `total_token_usage` equals
the previous one. Sessions with `session_meta.payload.forked_from_id` replay the parent's
history — don't count it twice.

Rollouts are mostly `.jsonl.zst`. See `src/codex.rs` for compaction and fork-replay rules.

**OpenCode** — `OPENCODE_DATA_DIR`, else `${XDG_DATA_HOME:-~/.local/share}/opencode`:
`opencode.db` / `opencode-*.db` (v1 `message` table and v2 `session_message`), plus legacy
`storage/message/**/*.json`. A `tokens` object is the criterion (no role check). `tokens.reasoning`
is OUTSIDE `tokens.output`: add it. `tokens` can be null. v2 forks copy parent rows: skip rows at
or below the fork boundary. `claude-agent` rows linked to a Claude Code session are skipped
(Claude's own transcript counts them). Local providers via `common::is_local_provider`.

**Gemini CLI** — every `*.json`/`*.jsonl` under `${GEMINI_DATA_DIR:-~/.gemini/tmp}`.
**Antigravity** — `.db` files under six `~/.gemini/antigravity*/conversations` style roots
(`ANTIGRAVITY_DATA_DIR`); usage is protobuf inside SQLite columns. The standalone `.pb` files
look encrypted and are not read by ccusage or ccwater.

Formats of the other 16 sources (including Roo Code, Continue and Zed, which ccusage lacks)
are documented at the top of each module.

## Water math

`water_L = energy_kWh × (onsite_WUE / PUE + offsite_L_per_kWh)`. Energy is facility-level (PUE
included), as published per-query figures are; WUE is per IT kWh, hence `/ PUE` (Ren et al.,
Jegham et al.). Mid uses every mid value; low / high move each coefficient alone to its bounds
and add the log deviations in quadrature (independent factors, PUE crossed by direction).
Energy from tokens: Wh per million output tokens per tier, times shared ratios for input,
cache-read and cache-write tokens; model → tier and model → operator rules, operator → fleet
region preset. CO2e = the same energy × the region's grid `carbon` (g/kWh), its own uncertain
factor. `[[comparisons]]` in water.toml give the "about the same as" line. `--region` overrides; a real
`region` on the event comes next. Every number in `water.toml` cites its source in a comment.

## Phases

1. UsageEvent + Claude Code parser. Print token totals per model.
2. Codex parser. Compare totals with `npx ccusage@latest` and `npx @ccusage/codex@latest` and
   explain any gap.
3. `water.toml` + water math + table: per provider, per model, total, plus a fun line like
   "≈ N water bottles".
4. Pricing from LiteLLM's `model_prices_and_context_window.json`, with a bundled copy as
   offline fallback and fuzzy model-name matching.
5. OpenCode, then Gemini, then Antigravity.
6. daily / monthly / `--json` / `--since` flags.
7. cargo-dist with the npm installer so `npx ccwater` works. Do not publish.

All phases implemented (Dec 2026); the user asked to do them in one go instead of stopping
after each. Release: `scripts/release.sh patch|minor|major|X.Y.Z` bumps, tags and pushes;
`.github/workflows/release.yml` then publishes to npm (needs the `NPM_TOKEN` secret).

## Commands

`cargo test` · `cargo run --release`
