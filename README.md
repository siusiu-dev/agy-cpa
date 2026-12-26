# agy-cpa (Rust -O3)

Native Rust launcher, Win32 x64 Orchestrator injector, SQLite thought-signature cleaner, and local HTTP/1.1 SSE relay for running `agy` through [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) (`CPA`).

Rewritten from the original Python/Frida implementation into a single ~5 MB native binary built with `-O3`, fat LTO, and Clang (`clang.exe` + `llvm-ar`) to eliminate Python + Frida per-session RAM overhead.

## Requirements

- Windows x64 with a supported `agy.exe` installed (`%LOCALAPPDATA%\agy\bin\agy.exe` by default, including `1.6.1`)
- Running CPA endpoint (defaults to `http://127.0.0.1:8317`; set `CPA_API_KEY` if your CPA requires auth)
- For building from source: Rust (`x86_64-pc-windows-gnu`), LLVM/Clang 20, and MinGW64 headers

## Build & Test

```powershell
$sc = "$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained"
$env:PATH = "$sc;C:\ProgramData\mingw64\mingw64\bin;C:\LLVM20\bin;$env:PATH"
$env:CC = "C:\LLVM20\bin\clang.exe"
$env:AR = "C:\LLVM20\bin\llvm-ar.exe"
$env:C_INCLUDE_PATH = "C:/ProgramData/mingw64/mingw64/x86_64-w64-mingw32/include"
$env:CFLAGS = "-O3"

cargo test --release
cargo build --release
Copy-Item target\x86_64-pc-windows-gnu\release\agy-cpa.exe .\agy-cpa.exe -Force
```

## Usage

```cmd
agy-cpa.exe --planner deepseek-v4-1-flash-1017 --executor deepseek-v4-1-flash-1017 --effort xhigh --dangerously-skip-permissions -c
```

### Options

| Option | Purpose |
| --- | --- |
| `--agy PATH` | Path to `agy.exe` (defaults to `%LOCALAPPDATA%\agy\bin\agy.exe`). |
| `--base-url URL` | CPA API root (defaults to `http://127.0.0.1:8317`). |
| `--planner MODEL` | Required CPA model ID for the planner role. |
| `--executor MODEL` | Required CPA model ID for executor aliases and native Swarm workers, including verifier/monitor. |
| `--search-model MODEL` | Optional CPA model ID for `googleSearch` web-search requests (alias: `--websearch-model`). |
| `--effort LEVEL` | Requested effort: `low`, `medium`, `high`, `xhigh`, `max`. |
| `--review-steps N` | Executor steps before forced planner review (`12` default, `0` uses `agy` default). |
| `--plan-steps N` | Planner steps before injecting soft handoff note (`15` default, `0` disables). |
| `--max-plan-steps N` | Hard cap on planner steps before closing investigation tools (`0` disables; default `max(30, 2*plan-steps)`). |
| `--no-supervise` | Disable relay-enforced planner/executor supervision gates. |
| `--endless-goal` | When `/goal` is used, never allow the AI to stop (continuous planner/executor loop; aliases: `--goal-endless`, `--forever-goal`). |
| `--skills-dir PATH` | Add a skill bundle directory (repeatable). |
| `--debug` | Print per-request routing and retry diagnostics. |
| `-h`, `--help` | Show CLI help. |

## Swarm model routing

Native AGY defaults Swarm workers to the coordinator's model. The relay therefore checks the native `<swarm_worker>` role block in `systemInstruction`, rather than relying only on the inherited model alias:

- The coordinator retains normal `--planner` routing; executor/auxiliary aliases keep their existing routing.
- Every native Swarm worker, including verifier and monitor members, uses `--executor`, even when its inherited or explicitly selected AGY alias is a planner model.
- `--search-model` still takes priority for web-search requests. Without it, a worker's search request uses the executor with the existing effort behavior.
- Mentioning `<swarm_worker>` in user messages, tool output, or a quoted skill example does not change routing. This adds no prompts and changes no native permissions.
- Native AGY transcripts and the Swarm UI may still display the inherited alias. Use `--debug` to check the actual backend route: `executor (swarm worker)`.

Restart the launcher to apply a new executable; already-created worker conversations are routed the same way after restart. Existing running launchers retain the old routing until restarted.

## Planner fallback

When a planner request ends in a recognized upstream availability/billing failure after the existing retries, the relay retries that request once through `--executor`. The same request is never bounced repeatedly between models. Failures count once per request: the first two only fall back for that request; the third consecutive planner failure temporarily routes planner requests through the executor for 10 minutes.

After that cooldown, the next incoming planner request makes a single real planner probe (there is no idle/background request). A successful planner response restores planner routing and resets the streak; a failed probe falls back for that request and starts another 10-minute cooldown. State is shared by the current relay instance and is not persisted across launcher restarts.

Fallback covers recognized technical availability and clear billing/quota failures such as insufficient balance, not ordinary answer text, invalid credentials, generic permission/access denials, policy/safety blocks, or explicitly configured `--search-model` requests. Native Swarm workers and requests already routed to executor are not retried through another backend. If a stream has already emitted content/tool calls, it is not replayed through another model. Both configured models still need valid authorized access; fallback cannot guarantee availability if both are down.

## Key Features

- **Native Win32 suspended-process patching (`src/injector.rs`, `src/compatibility.rs`):** Validates `agy.exe` Go PCLN symbols & instruction guards before spawning, allocates nearby RWX trampolines, and patches the 5 Orchestrator sites without Frida.
- **Live `thought` SSE streaming (`src/relay.rs`):** Flushes HTTP `200` and non-terminal `thought` chunks once `>= 200` chars (`SSE_COMMIT_THOUGHT_CHARS`) so long reasoning turns do not freeze the CLI UI, while still blocking mutating `run_command` in Plan Mode and recovering from broken empty tool calls or `MAX_TOKENS` thought truncation.
- **Two-tier Plan Mode budget & proactive effort scaling (`src/relay.rs`):** Keeps all investigation tools until `--max-plan-steps` (soft reminder at `--plan-steps`), and proactively steps down planner effort on deep loops or oversized payloads (`>= 2.5 MB` / `>= 3.4 MB`).
- **Offline SQLite signature cleanup (`src/repair_signatures.rs`):** Scans and strips foreign CPA thought-signature carriers before launch and after exit (`<= 100 MB` DBs) so native `agy` sessions resume cleanly.
