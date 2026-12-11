# ccwater

Estimate how much water your AI coding tools used, from the logs they already keep on your
machine. Nothing about your usage leaves your computer.

```sh
npx ccwater              # per provider and model
npx ccwater daily        # per day (weekly, monthly too), with the change from the period before
npx ccwater blocks       # per five-hour block of activity
npx ccwater projects     # per project (working directory), for tools whose logs name one
npx ccwater webui        # dashboard in your browser (one local HTML file, no server)
npx ccwater share        # one paragraph to paste somewhere; --svg for a badge
npx ccwater statusline   # one line for Claude Code's status line
npx ccwater regions      # region presets for --region
```

Options: `--since` / `--until` (`YYYYMMDD` or `YYYY-MM-DD`, local time), `--region <preset>`,
`--json`, `--offline` (use the bundled price list instead of downloading LiteLLM's).

Every report also gives CO₂e (the same energy times the grid's carbon intensity) and compares the
total with a few familiar things: bottles, showers, cups of coffee, km driven.

### Claude Code status line

Add to `~/.claude/settings.json` (install ccwater first so the line does not wait for npx):

```json
{ "statusLine": { "type": "command", "command": "ccwater statusline" } }
```

It shows today's mid estimate and caches it for a minute.

## It is an estimate

Every water figure is shown as **low / mid / high**, and the range is wide on purpose. Nobody
publishes energy per token for commercial models, the energy cost of input and cached tokens
is unmeasured at production scale, and logs do not say which datacenter served a request.

```
water_L = energy_kWh × (on-site WUE / PUE + off-site L per kWh)
```

- **Energy** comes from tokens: Wh per million output, input, cache-read and cache-write
  tokens, per model size tier. Cache reads get their own much lower rate; they are most of an
  agent's tokens.
- **On-site water** is the datacenter's water usage effectiveness (cooling).
- **Off-site water** is the water consumed generating the electricity, usually the larger part.
- **Region**: by default each model family is attributed to its cloud's fleet average
  (Anthropic → AWS, OpenAI → Azure, Gemini → Google). `--region` picks a preset instead.
  When a log names a real region (Claude Code's `inference_geo`), that is used.
- Local models (Ollama, LM Studio, llama.cpp, ...) are reported on their own rows with zero
  datacenter water.
- **CO₂e** is the same energy times the region's grid carbon intensity (location-based: the
  grid average, not the operator's renewable purchases). Sources: Ember via Our World in Data,
  and EPA eGRID for US subregions.

Every coefficient, and the source for each, is in [`water.toml`](water.toml). Main sources:
Google's Gemini disclosure (Elsworth et al. 2025), Li, Yang, Islam & Ren "Making AI Less
Thirsty", Jegham et al. "How Hungry is AI?", EcoLogits, Epoch AI, ML.ENERGY, LBNL's 2024 US
Data Center Energy Usage Report, WRI's water factors for electricity, and the operators' own
PUE and WUE reports.

Cost uses [LiteLLM's price list](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json),
downloaded on each run, with a bundled copy as fallback.

## Supported tools

The same 20 sources as ccusage, plus fx, OmniRoute, Roo Code, Continue and Zed (no ccusage
adapter; formats read from their source). "Checked" means its totals were compared with ccusage on real
logs; the others are covered by fixture tests built from ccusage's parsers.

| Tool | Default location | Override | Checked |
|---|---|---|---|
| Claude Code | `~/.claude/projects`, `~/.config/claude/projects` | `CLAUDE_CONFIG_DIR` | yes |
| Codex | `~/.codex/sessions`, `archived_sessions` (`.jsonl`, `.jsonl.zst`) | `CODEX_HOME` | yes |
| OpenCode | `~/.local/share/opencode` | `OPENCODE_DATA_DIR` | empty logs only |
| Amp | `~/.local/share/amp/threads` | `AMP_DATA_DIR` | |
| Factory Droid | `~/.factory/sessions` | `DROID_SESSIONS_DIR` | |
| Codebuff | `~/.config/manicode*/projects` | `CODEBUFF_DATA_DIR` | |
| Cline | `~/.cline`, editor `globalStorage` | `CLINE_DATA_DIR` | |
| Hermes Agent | `~/.hermes/state.db` | `HERMES_HOME` | |
| pi-agent | `~/.pi/agent/sessions` | `PI_AGENT_DIR` | |
| Goose | `~/.local/share/goose/sessions/sessions.db` | `GOOSE_PATH_ROOT` | |
| OpenClaw | `~/.openclaw` (and older names) | `OPENCLAW_DIR` | |
| Kilo Code | `~/.local/share/kilo/kilo.db` | `KILO_DATA_DIR` | |
| Kimi CLI | `~/.kimi`, `~/.kimi-code` | `KIMI_DATA_DIR` | |
| Qwen Code | `~/.qwen/projects` | `QWEN_DATA_DIR` | |
| GitHub Copilot CLI | `~/.copilot` | `COPILOT_HOME` | yes |
| Gemini CLI | `~/.gemini/tmp` | `GEMINI_DATA_DIR` | empty logs only |
| Antigravity | `~/.gemini/antigravity*/conversations` | `ANTIGRAVITY_DATA_DIR` | yes |
| Grok Build CLI | `~/.grok/sessions` | `GROK_HOME` | yes |
| ZCode | `~/.zcode/cli/db/db.sqlite` | `ZCODE_HOME` | |
| DeepSeek Harness | `~/.dsh/sessions` | `DSH_HOME` | |
| fx (Vercel Labs) | `~/.fx/sessions/v2` | `FX_HOME` | |
| OmniRoute | `~/.omniroute/storage.sqlite` | `DATA_DIR` | |
| Roo Code | editor `globalStorage/rooveterinaryinc.roo-cline` | `ROO_CODE_DATA_DIR` | |
| Continue | `~/.continue/dev_data/devdata.sqlite` | `CONTINUE_GLOBAL_DIR` | local models only |
| Zed | Zed data dir `threads/threads.db` | `ZED_DATA_DIR` | |

Projects are read from Claude Code, Codex, Copilot CLI, Grok, Roo Code and Zed logs. Continue
logs its own token count of the whole prompt with no cache split, so its input counts as
uncached and runs high. Zed keeps one running total per thread, dated at the thread's last
update. Aider is not supported: it keeps no log outside each project's own folder.

Logs are only read. SQLite databases are opened read-only and immutable; a database with a
live write-ahead log is read from a private temporary copy, so nothing is written next to it.

## Build

```sh
cargo test
cargo run --release
```

Releases are built with [cargo-dist](https://opensource.axo.dev/cargo-dist/) (`dist-workspace.toml`),
which also produces the npm package behind `npx ccwater`.

## Credits

Modeled on [ccusage](https://github.com/ryoppippi/ccusage) by ryoppippi and contributors (MIT).
Its adapters worked out where every tool keeps its logs, how to read them and how to avoid
counting the same request twice; ccwater's parsers follow them.
