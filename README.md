# ccwater

ccwater is like ccusage but for water. it reads the logs your ai coding tools already keep on your machine and estimates how much water you've burned through (approximately). everything runs locally, no server at all, so none of your usage leaves your computer.

```sh
npx ccwater
```

that's it. if you're using claude code, codex, copilot cli or basically any other agent, it'll find the logs.

## commands

```sh
npx ccwater              # per provider and model
npx ccwater daily        # per day (weekly, monthly too), plus the change from the period before
npx ccwater blocks       # per five-hour block of activity
npx ccwater projects     # per project (working directory), for tools whose logs say which one
npx ccwater webui        # dashboard in your browser (one local html file, still no server)
npx ccwater share        # one paragraph you can paste somewhere, or --svg for a badge
npx ccwater statusline   # one line for claude code's status line
npx ccwater regions      # region presets for --region
```

options: `--since` / `--until` (`YYYYMMDD` or `YYYY-MM-DD`, local time), `--region <preset>`, `--json`, `--offline` (uses the bundled price list instead of downloading litellm's).

every report also shows CO₂e and compares your total to stuff you actually know, like water bottles, showers, cups of coffee and km driven.

### claude code status line

add this to `~/.claude/settings.json` (install ccwater first so it's not waiting on npx every time):

```json
{ "statusLine": { "type": "command", "command": "ccwater statusline" } }
```

it shows today's mid estimate and caches it for a minute.

## ok but it's an estimate

every water number shows up as **low / mid / high**, and yeah the range is wide on purpose. nobody publishes energy per token for commercial models, nobody's measured what input and cached tokens actually cost at production scale, and your logs don't say which datacenter answered you. so i'm not gonna pretend to be precise.

here's the math:

```
water_L = energy_kWh × (on-site WUE / PUE + off-site L per kWh)
```

- **energy** comes from tokens: Wh per million output, input, cache-read and cache-write tokens, per model size tier. cache reads get their own way lower rate, which matters a lot since they're most of an agent's tokens.
- **on-site water** is the datacenter's water usage effectiveness (basically cooling).
- **off-site water** is the water used to make the electricity, and it's usually the bigger part.
- **region**: by default each model family is counted at its cloud's fleet average (anthropic → aws, openai → azure, gemini → google). use `--region` to pick a preset instead. if a log names a real region (like claude code's `inference_geo`), that gets used.
- **local models** (ollama, lm studio, llama.cpp, etc) get their own rows with zero datacenter water.
- **CO₂e** is the same energy times the region's grid carbon intensity. that's location-based, so the grid average, not whatever renewables the operator bought. sources are ember via our world in data, plus epa egrid for us subregions.

every number and where it came from is in [`water.toml`](water.toml). the main sources: google's gemini disclosure (elsworth et al. 2025), li, yang, islam & ren "making ai less thirsty", jegham et al. "how hungry is ai?", ecologits, epoch ai, ml.energy, lbnl's 2024 us data center energy usage report, wri's water factors for electricity, and the operators' own pue and wue reports.

cost comes from [litellm's price list](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json), downloaded every run, with a bundled copy as a fallback.

## supported tools

it covers the same 20 sources as ccusage, plus fx, omniroute, roo code, continue and zed (ccusage doesn't have adapters for those, so i read the formats from their source). "checked" means i compared the totals against ccusage on real logs. the rest are covered by fixture tests built from ccusage's parsers.

| tool | default location | override | checked |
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

some notes:
- projects come from claude code, codex, copilot cli, grok, roo code and zed logs.
- continue logs its own token count for the whole prompt with no cache split, so its input counts as uncached and runs high.
- zed keeps one running total per thread, dated at the thread's last update.
- aider isn't supported since it doesn't keep a log outside each project's own folder.

ccwater only reads your logs, it never writes to them. sqlite databases get opened read-only and immutable, and if a database has a live write-ahead log, it reads from a private temp copy so nothing gets written next to it.

## building it yourself

```sh
cargo test
cargo run --release
```

releases are built with [cargo-dist](https://opensource.axo.dev/cargo-dist/) (`dist-workspace.toml`), which also makes the npm package behind `npx ccwater`.

## credits

huge thanks to [ccusage](https://github.com/ryoppippi/ccusage) by ryoppippi and contributors (MIT). i use it a lot and mostly copied how it works. its adapters figured out where every tool keeps its logs, how to read them and how not to count the same request twice, and ccwater's parsers follow them.
