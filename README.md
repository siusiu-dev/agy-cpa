# agy-cpa

Run agy's native Orchestrator with planner and executor models served by
[CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI).

The launcher resolves and validates native hook sites in your installed `agy.exe`,
applies them in memory, and relays its Gemini API requests to CPA. Both roles can use the same
model or different models. The executable on disk is not modified.

This is an unofficial integration. It does not bundle agy, sign into an agy
account, or convert an agy account's OAuth credentials into an API.

## Requirements

- Windows x64.
- Python 3.11 (tested).
- A compatible agy CLI Windows x64 executable. Tested with **1.5.24 and 1.5.25**.
- A running CPA server exposing Gemini-compatible API routes.
- Models that support the tool calls and instructions required by agy.

The launcher reads agy's Go function table and checks the required native
instructions and configuration fields before starting it. Compatible updates can
move functions and the subagent context field without needing new fixed offsets
or a hash allowlist. The suspended process is checked again before applying any
patches. Missing symbols, ambiguous matches or changed code shapes are refused.

This handles compatible updates; a future release that changes the native ABI,
model IDs or planner/executor protocol may still need a launcher update. Automatic
updates are disabled for the process started by this launcher; a separate native
agy process can still update the installed binary.

## Install

From this directory in CMD:

```cmd
py -3.11 -m venv .venv
.venv\Scripts\python.exe -m pip install -r requirements.txt
```

The default agy location is `%LOCALAPPDATA%\agy\bin\agy.exe`. Use
`--agy "C:\path\to\agy.exe"` if yours is elsewhere.

## Run

Start CPA first, then replace the example model IDs with IDs it serves:

```cmd
.venv\Scripts\python.exe agy_cpa.py --planner planner-model --executor executor-model
```

CPA defaults to `http://127.0.0.1:8317`. No API key is required when your CPA
server has authentication disabled.

To work in another project, keep the launcher in its own directory and use its
absolute path. agy retains the current working directory:

```cmd
cd /d "D:\projects\my-project"
"C:\path\to\agy-cpa\.venv\Scripts\python.exe" "C:\path\to\agy-cpa\agy_cpa.py" --planner planner-model --executor executor-model
```

### Resume and permissions

The launcher uses the existing agy profile; it does not create a separate API
profile. Native history, configuration and conversation IDs remain available.

Resume the latest conversation and automatically approve tool permission prompts:

```cmd
.venv\Scripts\python.exe agy_cpa.py --planner planner-model --executor executor-model --dangerously-skip-permissions -c
```

`--dangerously-skip-permissions` lets agy run tools without asking for approval.
Omit it to retain the native permission prompts. To select a specific conversation,
replace `-c` with `--conversation=CONVERSATION_ID`. Omit both to start a new one.

Press **Esc** to cancel a running response. **Ctrl+C** follows agy's native
behavior: it can interrupt a task, and pressing it twice at the prompt exits.
When agy disconnects a cancelled request, the relay closes its upstream connection.

### API endpoints and optional authentication

For another CPA instance:

```cmd
.venv\Scripts\python.exe agy_cpa.py --base-url https://cpa.example.com --planner planner-model --executor executor-model
```

Use the API root, without `/v1/chat/completions` or a model-specific route. Remote
endpoints must use HTTPS. Credentials, query strings and fragments are rejected
in `--base-url`.

The request path is `agy -> Gemini API -> CPA -> upstream provider`. CPA performs
the format conversion, including OpenAI Chat Completions tool calls. The launcher
itself does **not** translate Gemini requests into OpenAI Chat Completions or
Responses requests, so an OpenAI-only endpoint cannot be used directly. A different
Gemini-compatible gateway may work, but is not covered by the CPA integration test.

Both roles share one endpoint and, if needed, one endpoint key. Only set this
variable if that endpoint actually requires authentication:

```cmd
set "CPA_API_KEY=your-endpoint-key"
```

Clear it for a keyless endpoint:

```cmd
set "CPA_API_KEY="
```

When unset, the relay sends neither `Authorization` nor `x-goog-api-key` to CPA.
When set, it sends the key in both headers. The launcher does not save this key to
the agy profile. Configure upstream provider credentials in CPA itself.

### Reasoning effort

```cmd
.venv\Scripts\python.exe agy_cpa.py --planner planner-model --executor executor-model --effort xhigh
```

Supported option values: `low`, `medium`, `high`, `xhigh`, `max`. This requests the
same effort for both roles using CPA's model suffix, for example
`planner-model(xhigh)`. Whether an effort is accepted depends on CPA and the
upstream model. Without `--effort`, the launcher leaves agy's reasoning request
unchanged.

The Gemini names, effort labels and context window shown by native `/model` are
agy metadata. They do not confirm the actual CPA model's effort or context limit.

## Planning and skills

The native Orchestrator starts in the planner. It can call `exit_plan_mode` with
a plan to hand off to the executor; the executor can call `enter_plan_mode` with
a reason to return to planning. A review or explanation may finish in the planner.
No extra `--mode plan` flag is needed to enable this handoff.

Native subagents can also use this planner/executor handoff. With the default
`Model: "inherit"`, each new subagent starts in the planner and uses the same
`--planner` / `--executor` pair, including when its parent is currently executing.
Its phase changes are independent of the parent and sibling subagents. The model
still decides when to plan, execute or delegate; the hook does not force a plan
for every response. No additional launcher flag or profile is needed.

Restart the launcher to load an updated hook. Existing running processes keep
their previous hook; `-c` continues your current conversation after restarting.

The launcher adds existing skill directories to
`~/.gemini/config/skills.json`, preserving current entries. It checks:

- `~/.gemini/config/skills`, `~/.gemini/skills`, `~/.gemini/antigravity-cli/skills`.
- `~/.agents/skills`, `~/.codex/skills`, `~/.codex/skills/.system`, `~/.claude/skills`.
- `~/.gemini/config/plugins/*/skills`.

Project skills continue to use agy's native discovery. Add other directories
containing skill bundles with repeatable `--skills-dir` options:

```cmd
.venv\Scripts\python.exe agy_cpa.py --planner planner-model --executor executor-model --skills-dir "D:\my-skills"
```

Discovering a skill does not install its dependencies or provide tools from other
clients. Skills that require unavailable MCP servers, credentials or client-specific
features still need those dependencies. Not every skill or model has been tested.

## Options

| Launcher option | Purpose |
| --- | --- |
| `--agy PATH` | Select the installed, supported agy executable. |
| `--base-url URL` | CPA API root; defaults to `http://127.0.0.1:8317`. |
| `--planner MODEL` | Required CPA model ID for the planner. |
| `--executor MODEL` | Required CPA model ID for the executor. |
| `--effort LEVEL` | Request reasoning effort for both roles. |
| `--skills-dir PATH` | Add a skill directory; repeatable. |
| `--debug` | Print per-request model routing diagnostics. |
| `-h`, `--help` | Show launcher help. |

Other arguments are forwarded to agy. A `--` separator is supported. Native
`--model` and `--settings` overrides are rejected because the launcher manages
those values. Routing diagnostics are silent by default to keep the TUI readable.

## Tests

The integration tests use the real supported agy executable, temporary profiles
and local mock model servers. They do not call a paid external model endpoint.
The cancellation test also requires a Windows console session.

To include the OpenAI conversion test, set `CPA_BINARY` to a CLIProxyAPI executable
(tested with CPA 8.0.67), or place `cli-proxy-api.exe` beside the tests. This test
starts its own CPA instance with a temporary configuration. If the executable is
absent, only that test is skipped.

```cmd
set "CPA_BINARY=C:\path\to\cli-proxy-api.exe"
.venv\Scripts\python.exe -m unittest discover -s . -p "test_*.py" -v
```

Coverage includes shared-profile resume, permission forwarding, skill discovery,
planner/executor handoffs in the main agent and native subagents (including
independent siblings and delegation from executor mode), OpenAI tool-call
conversion and `xhigh` propagation,
keyless requests, binary compatibility/override guards, and Esc/Ctrl+C cancellation.

## Troubleshooting

- **Unsupported binary:** the error identifies the symbol or code shape that changed.
  Use a tested build until the resolver is updated; do not remove the checks.
- **401/403:** check CPA's endpoint authentication and its upstream configuration.
- **404:** check the API root, Gemini-compatible routes and exact CPA model IDs.
- **Tool/handoff failures:** verify the model supports tool calls and follows agy's
  planning instructions. Selecting an ID does not guarantee those capabilities.
- **Routing messages interrupt the TUI:** omit `--debug`.
- **agy updated:** restart the launcher so it inspects the installed executable.
  Compatible code shapes are resolved automatically; incompatible ones report an error.

## Publishing

Publish only this source directory. Do not include CPA installation files, private
configuration, credentials, conversation databases or old `.state` profiles.
Runtime files, local environments and binaries are excluded by `.gitignore`.

## License

[MIT](LICENSE). agy and other dependencies retain their own licenses and terms.
