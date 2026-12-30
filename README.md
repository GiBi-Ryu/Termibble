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
- For `termibble run codex`: OpenAI Codex CLI with `codex app-server`
- For Gemini CLI integration: Gemini CLI with synchronous hooks

## Build

```powershell
cargo build --release
.\target\release\termibble.exe --help
```

```bash
cargo build --release
./target/release/termibble --help
```

Optionally install locally with `cargo install --path .` or copy the single release binary (`termibble.exe` on Windows) into a directory on your `PATH`.

## Quickstart

### Option Alpha frontend: `termibble run codex`

```powershell
termibble run codex
termibble run --session my-codex --runtime-dir C:\temp\termibble-sessions codex
```

```bash
termibble run codex
termibble run --session my-codex --runtime-dir /tmp/termibble-sessions codex
```

`run codex` starts `codex app-server`, provides the three-band layout (transcript → Ember → input bar), and injects `TERMIBBLE_SESSION` and `TERMIBBLE_RUNTIME_DIR` into the child so hooks/emits target this exact Termibble instance. Extra arguments after `codex` are forwarded to `codex app-server`. User quit exits 0; a child exit propagates the child's exit code.

`run` keys:

- Type in the input bar; `Enter` submits a prompt; `Backspace` / `Delete` / `Left` / `Right` / `Home` / `End` edit
- `Up` / `Down` navigate prompt history
- `PageUp` / `PageDown` (or mouse wheel) scroll the transcript; `Ctrl+Home` / `Ctrl+End` jump
- When an approval prompt appears: `Y` approves, `N` or `Esc` denies
- `Esc` clears a non-empty draft, then quits when empty
- `Ctrl+C` / `Ctrl+Q` quit and restore the terminal

### Hook-driven companion strip: `termibble watch`

```powershell
termibble watch --agent gemini
termibble watch --agent any --session gemini-pane
```

```bash
termibble watch --agent gemini
termibble watch --agent codex --runtime-dir /tmp/termibble-sessions
```

`watch` opens the lightweight Ember viewer strip and listens on the dual IPC bus. It writes this session's `session.json` and updates `latest.json`, so `termibble emit` calls from hooks resolve the live instance automatically. Press `q`, `Esc`, or `Ctrl+C` to exit; owned session descriptors and `latest.json` are removed on clean shutdown.

Both `watch` and `run` require an interactive terminal. If stdout is piped/non-TTY they exit cleanly with code `1` and a concise stderr message instead of emitting terminal escape sequences.

## CLI Reference

### Global flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--name <string>` | `Ember` | Mascot name stored in configuration/metadata (UI remains sprite-only) |
| `--completion-duration <seconds>` | `150` | Seconds COMPLETED holds before returning to IDLE |
| `--color <auto\|truecolor\|256\|16\|none>` | `auto` | Force color tier or auto-detect (`NO_COLOR` / `TERM=dumb` honored) |
| `--compact` | false | Force the compact 3-row Ember tier |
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
- Baked sprite integrity (frame counts, `20x10`/`12x6` grids, minimal badges, shared `WAITING_INPUT`/`ERROR` frames, no runtime indicator overlay)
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
| `TERMIBBLE_DEBUG` | emit | When set to a non-empty value other than `0`, writes safe diagnostics to stderr (never raw payloads/secrets). |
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

### Codex CLI (`~/.codex/hooks.json` / `.codex/hooks.json` / `config.toml`)

Locations:

- Project: `.codex/hooks.json` or `.codex/config.toml`
- User global: `~/.codex/hooks.json` or `~/.codex/config.toml` — PowerShell: `$HOME\.codex\`

Termibble's Codex hook translator accepts `hook_event_name`/`event`/`type` names and fields such as `thread-id`/`thread_id`, `seq`, and `error`, covering `session-start`, `user-prompt-submit`, `pre-tool-use`, `post-tool-use`, `exec-approval-requested`, `exec-approval-resolved`, `subagent-start`, `subagent-stop`, `agent-turn-complete`, `stop-failure`, `turn-cancelled`, and `session-end`. Adapt the outer wrapper to your installed Codex CLI version and merge non-destructively:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ],
    "UserPromptSubmit": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ],
    "PreToolUse": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ],
    "PostToolUse": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ],
    "Notification": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ],
    "Stop": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ],
    "StopFailure": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ],
    "SessionEnd": [
      {
        "name": "termibble-ember",
        "type": "command",
        "command": "termibble emit --agent codex"
      }
    ]
  }
}
```

Codex CLI additionally supports a `notify`/hook command in `config.toml`; point that command at `termibble emit --agent codex` while preserving your existing `config.toml` entries. Run `termibble watch --agent codex` alongside Codex CLI to display the state.

When using `termibble run codex`, hooks invoked by the child automatically receive `TERMIBBLE_SESSION` and `TERMIBBLE_RUNTIME_DIR`, so `termibble emit` targets that exact running instance without needing an extra wrapper.

## Privacy & Local-Only Guarantees

- **Loopback only:** IPC binds `127.0.0.1:0` and accepts only loopback peers; JSONL files live under the current user's runtime directory. No `0.0.0.0` binding, no external network access.
- **No telemetry or cloud:** no analytics, remote logging, sync, or background update checks.
- **No raw payload persistence:** hook normalization filters raw payloads into a tiny validated event envelope (`v`, `session_id`, `seq`, `agent`, `event`, optional alert/subagent). Prompts, assistant responses, tool inputs, API keys, and stderr contents are never written to session files, emitted events, or debug stderr.
- **In-memory transcript only:** `run codex` transcript lines exist only in RAM, are capped by a bounded ring buffer, and are sanitized before rendering. Nothing is persisted to disk.
- **Safe doctor diagnostics:** `doctor` reads hook config files only to detect a `termibble` entry (capped at 256 KiB) and never prints file contents, environment secrets, or API keys.
- **Baked sprites only:** Ember's art is embedded at compile time from `scripts/bake_sprites.py`; there is zero runtime PNG/image loading or runtime `?`/`!`/`Z`/sparkle stamping. `WAITING_INPUT` and `ERROR` share the baked `waiting_input` frames.
- **Hook safety:** `termibble emit` exits `0` on hook runtime outcomes and prints no stdout by default so coding-agent hooks never hang or trigger retry loops.

## Development & Verification

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Test suites cover the pure state machine and 150 s timer, baked sprite snapshots across all tiers, loopback TCP + JSONL IPC, Codex/Gemini hook and RPC fixtures, the `tui_shell` layout/rendering/terminal-restore behavior, and `doctor` diagnostics.
