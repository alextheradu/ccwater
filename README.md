# ccwater

npm package that tracks how much water your ai coding tools have used (approximately). its based on ccusage. reads the logs your tools already keep, all runs locally, no server at all.

```sh
npx ccwater
```

## usage

```sh
npx ccwater              # per provider and model
npx ccwater daily        # per day (also weekly, monthly) w/ change from last period
npx ccwater blocks       # per 5 hour block
npx ccwater projects     # per project (working dir), only for tools that log it
npx ccwater webui        # dashboard in your browser, one local html file
npx ccwater share        # paragraph to paste somewhere, --svg for a badge
npx ccwater statusline   # one line for claude code's status line
npx ccwater regions      # region presets for --region
```

options:
- `--since` / `--until` (`YYYYMMDD` or `YYYY-MM-DD`, local time)
- `--region <preset>`
- `--json`
- `--offline` (uses the bundled price list instead of downloading litellm's)

reports also show CO₂e and compare the total to bottles, showers, cups of coffee and km driven.

in kitty, ghostty and wezterm, `daily` and `blocks` draw a real bar chart with the kitty graphics protocol. `CCWATER_KITTY=1` forces it on in other terminals (ones without support, like apple terminal, print the raw image data instead), `CCWATER_KITTY=0` turns it off.

### claude code status line

install ccwater first so it doesnt wait on npx, then add this to `~/.claude/settings.json`:

```json
{ "statusLine": { "type": "command", "command": "ccwater statusline" } }
```

shows todays mid estimate, cached for a minute.

## how its calculated

water is shown as **low / mid / high** and the range is wide. nobody publishes energy per token for commercial models, input and cached token energy hasnt been measured at production scale, and logs dont say which datacenter served the request.

```
water_L = energy_kWh × (on-site WUE / PUE + off-site L per kWh)
```

- **energy**: Wh per million output, input, cache read and cache write tokens, per model size tier. cache reads have a much lower rate since theyre most of an agent's tokens
- **on-site water**: datacenter WUE (cooling)
- **off-site water**: water used to generate the electricity, usually the bigger part
- **region**: defaults to each model family's cloud fleet average (anthropic → aws, openai → azure, gemini → google). `--region` picks a preset. if a log has a real region (claude code's `inference_geo`) it uses that
- **local models** (ollama, lm studio, llama.cpp, etc) get their own rows with 0 datacenter water
- **CO₂e**: same energy × the region's grid carbon intensity (location based, grid average, not renewable purchases). sources: ember via our world in data, epa egrid for us subregions

all the coefficients and their sources are in [`water.toml`](water.toml). main sources: google's gemini disclosure (elsworth et al. 2025), li, yang, islam & ren "making ai less thirsty", jegham et al. "how hungry is ai?", ecologits, epoch ai, ml.energy, lbnl's 2024 us data center energy usage report, wri's water factors for electricity, and the operators' own pue/wue reports.

cost uses [litellm's price list](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json), downloaded each run with a bundled copy as fallback.

## supported tools

same 20 sources as ccusage plus fx, omniroute, roo code, continue and zed (ccusage doesnt have these, formats are from their source). checked = totals compared with ccusage on real logs. the rest have fixture tests based on ccusage's parsers.

| tool | default location | override | checked |
|---|---|---|---|
| Claude Code | `~/.claude/projects`, `~/.config/claude/projects` | `CLAUDE_CONFIG_DIR` | yes |
| Claude Desktop Cowork (counted as Claude Code) | `~/Library/Application Support/Claude/local-agent-mode-sessions` (`%APPDATA%\Claude\…` on Windows) | none | no |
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

notes:
- projects work for claude code, codex, copilot cli, grok, roo code and zed
- continue logs its own token count for the whole prompt with no cache split, so input counts as uncached and runs high
- zed keeps one running total per thread, dated at the thread's last update
- no aider, it doesnt keep logs outside each project's folder

logs are only read. sqlite dbs are opened read only + immutable. if a db has a live write-ahead log it reads from a private temp copy so nothing gets written next to it.

## build

```sh
cargo test
cargo run --release
```

releases use [cargo-dist](https://opensource.axo.dev/cargo-dist/) (`dist-workspace.toml`), which also builds the npm package for `npx ccwater`.

## credits

based on [ccusage](https://github.com/ryoppippi/ccusage) by ryoppippi and contributors (MIT). its adapters figured out where each tool keeps its logs, how to read them and how to not double count requests. ccwater's parsers follow them.
