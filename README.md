# Termibble

Termibble is a local-first, privacy-focused **single-binary Rust CLI/TUI companion** for terminal AI coding agents. It renders **Ember**, an original retro 16-bit chibi pixel-art fox, as a calm four-state lifecycle indicator:

- **IDLE** — sleeping/curled Ember (also the 150 s post-completion auto-return state)
- **WORKING** — running/bouncing Ember with fixed-timestep animation
- **COMPLETED** — celebrating Ember with sparkles (150 s default hold, configurable)
- **WAITING_INPUT** — attentive Ember with the baked `?` frame set shared by input and error alerts

Everything is local: no telemetry, no cloud sync, no external network calls, and no runtime image loading. Ember's frames are baked offline into the binary; the only IPC transport is loopback `127.0.0.1` TCP plus an atomic JSONL file fallback under the user's runtime directory.

## Requirements

- Rust **1.88+** (edition 2024)
- Windows PowerShell / Windows Terminal (primary), macOS, or Linux
- For `termibble run codex`: OpenAI Codex CLI (`codex` executable on `PATH`; Windows `PATHEXT`/`.exe`/`.cmd` shims are resolved automatically)
- For Gemini CLI integration: Gemini CLI with synchronous hooks

## Global Installation

Install Termibble into a user-local directory and register it on your user `PATH` (no admin/UAC required):

Windows (from a source checkout):

```powershell
.\scripts\install.ps1
```

macOS / Linux (from a source checkout):

```bash
./scripts/install.sh
```

Standalone prebuilt binary:

```powershell
.\termibble.exe install
```

```bash
./termibble install
```

Uninstall:

```powershell
termibble uninstall
```

Defaults are `%LOCALAPPDATA%\termibble\bin` on Windows and `~/.local/bin` on macOS/Linux. `termibble install` supports `--dir <PATH>`, `--no-path`, and `--force`; `termibble uninstall` supports `--dir <PATH>` and `--keep-path`. Open a new terminal tab after PATH changes, or dot-source `. .\scripts\install.ps1` in PowerShell to refresh the current session immediately. If an older `termibble` copy appears earlier on `PATH`, install prints a `[WARN]` with its exact path and removal command.

## Build

```powershell
cargo build --release
.\target\release\termibble.exe --help
```

```bash
cargo build --release
./target/release/termibble --help
```

For a global install, use `.\scripts\install.ps1` (Windows) or `./scripts/install.sh` (macOS/Linux), or run the built binary's `install` subcommand directly.

## Quickstart

### PTY-hosted Codex CLI: `termibble run codex`

```powershell
termibble run codex
termibble run --session my-codex --runtime-dir C:\temp\termibble-sessions codex
termibble run codex --dock bottom --model gpt-5
```

```bash
termibble run codex
termibble run --session my-codex --runtime-dir /tmp/termibble-sessions codex
termibble run codex --dock bottom --model gpt-5
```

`run codex` hosts the **real interactive `codex` CLI** inside a cross-platform PTY (`portable-pty`: ConPTY on Windows, POSIX PTY on macOS/Linux) and renders its `vt100` screen directly inside Termibble's Ratatui pane — no `codex app-server`, no custom chat box, and no duplicated streaming transcript. Every slash command (`/models`, `/model`, `/status`, `/diff`, `/compact`, …), approval prompt, and Codex shortcut behaves exactly as in standalone Codex. Extra arguments after `codex` are forwarded unchanged to the real CLI.

Termibble injects `TERMIBBLE_SESSION` and `TERMIBBLE_RUNTIME_DIR` into the PTY child while running its `IpcBus` in-process, so Codex hooks (`termibble emit --agent codex`) automatically drive Ember through `idle`, `working`, `completed`, `waiting_input`/`error`.

Layout: `--dock <auto|right|bottom|top>` (default `auto`). At `>= 100` columns, `auto` right-docks Ember bottom-aligned beside Codex, taking zero vertical rows from Codex. On graphics-capable terminals the dock is a sleek `24×12` cells (plus 2-col gutter; Compact `16×8`); on half-block fallback it uses the `40×16` / `28×11` cell footprints. Narrower terminals fall back to a compact bottom strip, then Minimal/Hidden, always with strictly disjoint rectangles.

Graphics rendering: Ember's exact native `53×41` art grid is baked 1:1 (zero downsampling) and rendered as real screen pixels with exact integer nearest-neighbor scaling (`1×`–`4×`) via **Sixel** (auto-selected on Windows Terminal via `WT_SESSION`, WezTerm, foot, mlterm), **Kitty** (kitty/Ghostty), or **iTerm2** inline PNG, with **half-block** automatic fallback for `NO_COLOR`, `TERM=dumb`, or unsupported terminals. Use `--renderer <auto|sixel|kitty|iterm2|halfblock>` to force a protocol; for example in Windows Terminal:

```powershell
termibble run codex --renderer sixel
# or inspect Ember standalone:
termibble watch --renderer sixel
```

Graphics updates are diff-gated: Ember's image is re-emitted only when state, animation frame, tier, or dock placement changes, so Codex PTY typing/streaming never clears or clobbers it. The image is cleared on resize/state downgrade/teardown.

`run` input:

- All normal keys, Enter, Shift+Enter/Alt+Enter, Tab/BackTab, Backspace, Delete, Esc, arrows, Home/End/PgUp/PgDn, `Ctrl+A..Z` (including `Ctrl+C` → `0x03` and `Ctrl+D` → `0x04`), Alt combos, and bracketed paste are forwarded directly to the PTY.
- `q` and `Ctrl+C` are **not** stolen from Codex. Termibble exits automatically when Codex exits and propagates the child's exit code.
- Emergency detach hotkey: `Ctrl+Shift+Q` (restores the terminal and exits 0).
- Windows press/repeat/release key streams are filtered so `KeyEventKind::Release` never double-types.
- Terminal resizes are debounced (16–50 ms) and immediately resize the PTY + VT parser so Codex reflows cleanly.

State transitions: Codex hooks over `IpcBus` are the primary/authoritative source. Tool/model activity (`UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PreModelRequest`, `PostModelRequest`, `SubagentStart`/`SubagentStop`) wakes Ember into `WORKING` even if an earlier prompt hook was missed; `PermissionRequest` triggers `WAITING_INPUT`; `Stop` triggers `COMPLETED`; `Interrupt`/`SessionEnd` return to `IDLE`; failures/denials map to the shared error (`?`) frames. As a secondary safety net for `run codex`, Termibble also tails the current Codex rollout JSONL envelope types (`task_started`, `function_call`/`custom_tool_call`, `task_complete`, `turn_aborted`) when no hook event has arrived recently—never reading or logging prompt text/tool contents.

### Hook-driven companion strip: `termibble watch`

```powershell
termibble watch --agent gemini
termibble watch --agent any --session gemini-pane
termibble watch --demo          # cycles Idle -> Working -> WaitingInput -> Error -> Completed -> Idle every 3s
```

```bash
termibble watch --agent gemini
termibble watch --agent codex --runtime-dir /tmp/termibble-sessions
```

`watch` opens the lightweight Ember viewer strip and listens on the dual IPC bus. It writes this session's `session.json` and updates `latest.json`, so `termibble emit` calls from hooks resolve the live instance automatically (and falls back to scanning live `session.json` descriptors if `latest.json` is stale). Press `q`, `Esc`, or `Ctrl+C` to exit; owned session descriptors and `latest.json` are removed on clean shutdown. Use `--demo` (alias `--cycle-states`) to cycle `Idle -> Working -> WaitingInput -> Error -> Completed -> Idle` every 3 seconds for visual verification without an agent.

Both `watch` and `run` require an interactive terminal. If stdout is piped/non-TTY they exit cleanly with code `1` and a concise stderr message instead of emitting terminal escape sequences.

## CLI Reference

### Global flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--name <string>` | `Ember` | Mascot name stored in configuration/metadata (UI remains sprite-only) |
| `--completion-duration <seconds>` | `150` | Seconds COMPLETED holds before returning to IDLE |
| `--color <auto\|truecolor\|256\|16\|none>` | `auto` | Force color tier or auto-detect (`NO_COLOR` / `TERM=dumb` honored) |
| `--renderer <auto\|sixel\|kitty\|iterm2\|halfblock>` | `auto` | Graphics protocol for Ember; `auto` detects Windows Terminal → Sixel, kitty/Ghostty → Kitty, iTerm2 → iTerm2, else half-block |
| `--compact` | false | Force the compact 28×22-pixel (`28×11`-cell) Ember tier |
| `--reduced-motion` | false | Disable animation frame cycling |
| `--ipc <both\|tcp\|jsonl>` | `both` | Select loopback TCP, watched JSONL, or both |
| `--config <path>` | — | Optional TOML config file; CLI flags override file values |

### `termibble emit`

The hook forwarder normalizes raw agent hook JSON from stdin (or direct `--event`/`--state` flags) into a validated wire event and sends it over loopback TCP (10 ms connect/write timeout) with atomic JSONL fallback.

```powershell
# Raw Gemini hook JSON on stdin (auto-detected)
'{"hook_event_name":"BeforeAgent","session_id":"gem-123"}' | termibble emit --agent gemini

# Raw Codex hook/notify JSON on stdin
'{"type":"agent-turn-complete","thread-id":"thread-abc"}' | termibble emit --agent codex

# Manual direct events/states
termibble emit --agent codex --event task_started --seq 1
termibble emit --agent gemini --state waiting_input
termibble emit --state error --alert-kind error

# Gemini hooks that require valid JSON on stdout
termibble emit --agent gemini --stdout json
```

Important flags:

- `--agent <auto|codex|gemini>` (default `auto`): auto-detects normalized wire events, Gemini `hook_event_name` payloads, and Codex hook/notify payloads. Explicit values override detection.
- `--event <event>`: emits a normalized event directly (snake_case or kebab-case names such as `task_started`, `attention_needed`, `task_failed`, `session_ended`).
- `--state <idle|working|completed|waiting_input|error>`: emits the canonical event for that Ember state.
- `--alert-kind <input|error>`: override alert semantics for attention-bearing events.
- `--agent-session <id>`: agent session/thread id included in the normalized envelope (also falls back from hook payload / `GEMINI_SESSION_ID` / `CODEX_SESSION_ID` / `CODEX_THREAD_ID`).
- `--seq <u64>`: deduplication sequence (defaults to current epoch milliseconds).
- `--session <runtime-session-id>`: target a specific Termibble `watch`/`run` instance instead of `latest.json` (also read from `TERMIBBLE_SESSION`).
- `--runtime-dir <DIR>`: override the sessions root directory (also `TERMIBBLE_RUNTIME_DIR`).
- `--stdout <empty|json>`: `empty` (default) writes **0 bytes** to stdout for all agents. `json` writes exact `{}` for Gemini hook invocations (never for Codex or direct/manual emits), for Gemini CLI versions that require a JSON object. Can also be enabled with `TERMIBBLE_EMIT_STDOUT=json`; `--stdout empty` overrides the env var.

Exit/stdout contract:

- Hook runtime outcomes (success, no active listener, malformed/unrecognized payload, invalid session override, transport failure, oversized stdin) exit `0` and print no decorative stdout text.
- Clap CLI usage errors (unknown flag/value) exit `2`.
- Diagnostics go to stderr **only** when `TERMIBBLE_DEBUG=1` is set, and never include raw prompt/response/config contents.
- Stdin reads are capped at 256 KiB; wire frames are capped at 4096 bytes. Unknown/extra hook fields are discarded during normalization.

### `termibble doctor`

```powershell
termibble doctor
termibble doctor --json
termibble doctor --runtime-dir C:\temp\termibble-sessions
```

`doctor` runs read-only diagnostics with plain `[PASS]` / `[WARN]` / `[FAIL]` output (no ANSI color codes, safe in piped output):

- TTY status, terminal dimensions, and selected Ember tier (`Standard`/`Compact`/`Minimal`/`Hidden`)
- Color tier (`TrueColor`/`ANSI-256`/`ANSI-16`/`NoColor`), DEC 2026 synchronized-output support, and UTF-8 half-block suitability
- Color tier and detected graphics renderer (`sixel`/`kitty`/`iterm2`/`halfblock`)
- Baked sprite integrity (frame counts, native 1:1 `53x41` grid, `40x32`/`28x22` fallback dimensions, minimal badges, shared `WAITING_INPUT`/`ERROR` frames, no runtime indicator overlay)
- `binary.path`: verifies `termibble` on `PATH` is the same executable as the running binary (warns with exact `cargo install --path . --force` / copy fix if missing or stale)
- `hooks.codex`: verifies `%USERPROFILE%\.codex\hooks.json` wires Termibble `emit --agent codex` for `UserPromptSubmit`, `PreToolUse`, `Stop`, and `PermissionRequest`, listing missing events and the exact non-destructive merge fix
- Runtime directory resolution, creatability/writability, Unix permission safety, active vs. stale session artifacts (never deleted)
- Isolated loopback TCP + JSONL self-test in a temporary directory (cleaned up afterward)
- Presence of `codex` and `gemini` executables on `PATH` (read-only file lookup; binaries are never executed)
- Read-only inspection of Gemini/Codex hook config locations for a `termibble` entry (presence/status only; file contents and secrets are never printed)

Doctor exit codes: `0` when there are no `FAIL` checks (warnings are allowed), `1` when a blocking check fails, and clap's `2` for invalid CLI arguments. `--json` emits deterministic fields:

```json
{
  "version": 1,
  "ok": true,
  "summary": { "pass": 12, "warn": 2, "fail": 0 },
  "checks": [
    { "id": "terminal.tty", "status": "warn", "message": "...", "hint": "..." }
  ]
}
```

## Environment Variables

| Variable | Used by | Behavior |
| --- | --- | --- |
| `TERMIBBLE_RUNTIME_DIR` | emit, watch, run, doctor | Overrides the sessions root directory directly (contains `<session_id>/` and `latest.json`). `run` injects it into the child. |
| `TERMIBBLE_SESSION` | emit, run child | Selects an exact runtime session instead of `latest.json`. `run` injects it into the child; `emit` uses it when `--session` is omitted. |
| `TERMIBBLE_DEBUG` | emit | When set to a non-empty value other than `0`, writes a structured privacy-safe line to stderr (`agent`, `event`, `target_session`, transport outcome, ignored reason) and never logs prompt text or secrets. |
| `TERMIBBLE_EMIT_STDOUT` | emit | `json` enables exact `{}` stdout for Gemini hook invocations; `empty` disables it. CLI `--stdout` wins. |
| `NO_COLOR` | all | Non-empty value disables colors and selects the ASCII sprite fallback under `--color auto`. |
| `TERM`, `COLORTERM`, `TERM_PROGRAM`, `WT_SESSION` | all | Terminal capability detection (ANSI tier, UTF-8/VT, DEC 2026 sync output). |
| `GEMINI_SESSION_ID` | emit | Fallback agent session id for Gemini hooks without `session_id`. |
| `CODEX_SESSION_ID`, `CODEX_THREAD_ID` | emit | Fallback agent session id for Codex hooks without `thread_id`. |

Runtime layout:

- **Windows:** `%LOCALAPPDATA%\termibble\sessions\<session_id>\` (fallback `%TEMP%\termibble\sessions\<session_id>\`)
- **macOS/Linux/WSL:** `$XDG_RUNTIME_DIR/termibble/sessions/<session_id>/` (fallback `$TMPDIR/termibble/sessions/<session_id>/`)
- Each session directory contains `session.json`, `events.jsonl`, and the sessions root has `latest.json`. Files are written atomically; on Unix created directories use `0700` and files `0600`.

## Hook Configuration

Termibble does **not** rewrite or install hook files automatically. When merging the snippets below, **preserve all existing user hooks** and key your Termibble entries with a unique name such as `termibble-ember`. Never replace an entire existing config file. Back up `settings.json` / `hooks.json` / `config.toml` first.

Replace `termibble` in commands with the absolute binary path if it is not on `PATH`.

### Gemini CLI (`.gemini/settings.json` or `~/.gemini/settings.json`)

Locations:

- Project: `.gemini/settings.json`
- User global (recommended): `~/.gemini/settings.json` — PowerShell: `$HOME\.gemini\settings.json`

Merge entries inside the existing `"hooks"` object (keep any existing hook groups). Gemini CLI's project-level hooks are fingerprinted and may ask for trust confirmation after edits.

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "BeforeAgent": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "BeforeModel": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "BeforeTool": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "AfterTool": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "AfterModel": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "Notification": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "AfterAgent": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ],
    "SessionEnd": [
      {
        "hooks": [
          {
            "name": "termibble-ember",
            "type": "command",
            "command": "termibble emit --agent gemini --stdout json"
          }
        ]
      }
    ]
  }
}
```

If your installed Gemini CLI accepts empty hook stdout, you can omit `--stdout json` (or set `TERMIBBLE_EMIT_STDOUT=empty`) so hooks remain completely silent on stdout.

Windows absolute-path JSON example (backslashes must be doubled inside JSON, and the executable path is quoted for `cmd`/PowerShell):

```json
"command": "\"C:\\Users\\<you>\\bin\\termibble.exe\" emit --agent gemini --stdout json"
```

### Codex CLI (`~/.codex/hooks.json` / `.codex/hooks.json`)

Locations:

- User global: `%USERPROFILE%\.codex\hooks.json` (PowerShell: `$HOME\.codex\hooks.json`); project-level `.codex/hooks.json` is also supported

Termibble's Codex hook translator accepts real Codex hook payloads (`hook_event_name`, `session_id`, etc.) as well as legacy names (`event`/`type`, `thread-id`/`thread_id`, `seq`, `error`). Merge the entries below into the existing `"hooks"` object non-destructively (keep all your existing hook groups). If `termibble` is not on `PATH`, replace the command with your absolute path, e.g. `& 'C:\Users\<you>\bin\termibble.exe' emit --agent codex; exit $LASTEXITCODE` on Windows:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "PermissionRequest": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "SubagentStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "SubagentStop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ],
    "Interrupt": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 3
          }
        ]
      }
    ],
    "SessionEnd": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "termibble emit --agent codex",
            "timeout": 10
          }
        ]
      }
    ]
  }
}
```

Codex may ask you to trust newly added hooks on first use; approve them or run with `--dangerously-bypass-hook-trust` only after reviewing the commands. Run `termibble watch --agent codex` alongside standalone Codex CLI to display the state without PTY hosting.

When using `termibble run codex`, hooks invoked by the PTY child automatically receive `TERMIBBLE_SESSION` and `TERMIBBLE_RUNTIME_DIR`, so `termibble emit` targets that exact running instance without needing an extra wrapper.

## Privacy & Local-Only Guarantees

- **Loopback only:** IPC binds `127.0.0.1:0` and accepts only loopback peers; JSONL files live under the current user's runtime directory. No `0.0.0.0` binding, no external network access.
- **No telemetry or cloud:** no analytics, remote logging, sync, or background update checks.
- **No raw payload persistence:** hook normalization filters raw payloads into a tiny validated event envelope (`v`, `session_id`, `seq`, `agent`, `event`, optional alert/subagent). Prompts, assistant responses, tool inputs, API keys, and stderr contents are never written to session files, emitted events, or debug stderr.
- **PTY viewport in memory only:** `run codex` renders the child's VT100 screen state in RAM (`vt100::Parser`); no transcript or screen contents are persisted to disk.
- **Safe doctor diagnostics:** `doctor` reads hook config files only to detect a `termibble` entry (capped at 256 KiB) and never prints file contents, environment secrets, or API keys.
- **Baked sprites only:** Ember's art is embedded at compile time from `scripts/bake_sprites.py` as an exact 1:1 native `53×41` pixel grid (preserving every 1-px outline, eye glint, `Z`, sparkle, and `?`), plus half-block fallback grids (Standard `40×32` px = `40×16` cells; Compact `28×22` px = `28×11` cells). There is zero runtime PNG/image loading or runtime `?`/`!`/`Z`/sparkle stamping. `WAITING_INPUT` and `ERROR` share the baked `waiting_input` frames.
- **Hook safety:** `termibble emit` exits `0` on hook runtime outcomes and prints no stdout by default so coding-agent hooks never hang or trigger retry loops.

## Development & Verification

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Test suites cover the pure state machine and 150 s timer, crisp native-grid and fallback sprite snapshots/integrity, Sixel/Kitty/iTerm2 encoder validity and integer scaling, graphics-protocol detection, graphics-aware dock layouts, loopback TCP + JSONL IPC, Codex/Gemini hook fixtures, PTY spawn/resize/input/exit-code propagation, Windows `KeyEventKind::Release` filtering, terminal restore, and `doctor` diagnostics.
