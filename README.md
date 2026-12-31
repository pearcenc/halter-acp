# halter-acp

Run [Halter](https://github.com/pearcenc/halter) as a coding agent in
[Paseo](https://paseo.sh/). Paseo starts one Rust process per session and
speaks ACP v1 over standard input and output. The process embeds Halter,
runs tools in the workspace and streams the OpenAI Responses API from oMLX.

Halter can chain requests using `previous_response_id`. The server may
store prompts, tool results and replies. Check its retention settings
before sending private workspace data. When the server reports that the
previous response is missing, Halter clears the saved ID and retries that
request once with local history, including completed tool calls and results.
This also works after loading a session from SQLite.

Our setup serves **NemoChonk Nano 95B** (`NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp`)
with oMLX on a MacBook Pro with an M5 Max and 128 GB of unified memory.

## Requirements

- Cargo uses the [personal branch of pearcenc/halter](https://github.com/pearcenc/halter/tree/personal).
  This adapter uses [Responses request extensions](https://github.com/pearcenc/halter/tree/feat/responses-extra-body),
  [embedded model registries](https://github.com/pearcenc/halter/tree/feat/model-registry)
  and [tool approval checks](https://github.com/pearcenc/halter/tree/feat/sdk-tool-approvals).
  The committed `Cargo.lock` selects the tested revision for `--locked`
  builds. No sibling checkout or Halter CLI is needed.
- Rust and Cargo, Git, and a running Paseo daemon. Tested with Rust 1.101
  and Paseo 0.21.2 on macOS.
- An oMLX server that supports streaming Responses and tool calls. Use the
  exact model ID returned by its `/v1/models` endpoint.

## Build and install

From the root of this repository on the Mac running Paseo, run

```sh
cargo build --release --locked
mkdir -p "$HOME/.local/bin" "$HOME/.config/omlx"
install -m 700 target/release/halter-acp "$HOME/.local/bin/halter-acp"
install -m 700 bin/paseo-halter "$HOME/.local/bin/paseo-halter"
```

Save the oMLX API key as a single line in `~/.config/omlx/api-key` and run
`chmod 600 ~/.config/omlx/api-key`. The [launcher](bin/paseo-halter) reads
it at startup. Keep the key out of the launcher and Paseo configuration.

## Configure Paseo

Merge the `halter` entry below into `agents.providers` in
`~/.paseo/config.json`. Keep your existing providers. Replace
`/Users/YOUR_NAME` with your absolute home directory. If oMLX runs on
another Mac, replace the loopback URL with its HTTPS base URL, including
`/v1` (for example, `https://mac.example.com:8999/v1`). The adapter normalizes
the base URL so Halter sends requests to `/v1/responses`.

```json
{
  "agents": {
    "providers": {
      "halter": {
        "extends": "acp",
        "label": "Halter",
        "command": ["/Users/YOUR_NAME/.local/bin/paseo-halter"],
        "env": {
          "OMLX_BASE_URL": "http://127.0.0.1:8000/v1",
          "OMLX_MODEL": "NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp"
        },
        "options": {
          "supportsMcpServers": false,
          "auto_accept": false
        }
      }
    }
  }
}
```

To offer other installed models in the picker, add `OMLX_ALTERNATIVES`
to `env`. Our value is `Qwen4-35B-A3B-6bit,Qwen4-35B-A3B-abliterated-MLX-43GB`.

```sh
paseo reload
paseo provider diagnostic halter
paseo provider models halter
```

Look for **Ready** and the expected models. Start a new **Halter** agent in
a trusted workspace. Ask it to read a known file and summarize it to check
inference and tool execution. The diagnostic checks the ACP connection.
The first model request also tests the URL, key and model ID.

## Paseo reasoning presets

Select **Thinking** in Paseo or pass `--thinking deep` to `paseo run --provider halter`.
Balanced is the default on all models. Each choice sets all three fields
together for every inference request, including tool follow-ups.

| Preset | `reasoning.effort` | `thinking_budget` | `max_output_tokens` |
| --- | --- | ---: | ---: |
| Fast | low | 512 | 4096 |
| Balanced | high | 2048 | 8192 |
| Deep | max | 4096 | 12288 |
| Extended | max | 8192 | 16384 |

The total output limit includes reasoning. ACP clients can change the
`reasoning_preset` config option between turns using the lowercase preset ID.
The selection persists across model changes and session reloads. The former
Mode budget selector has been removed. On loading a 0.2 session, an exact
effort and budget match selects that preset. Other combinations use Balanced.
Already running processes keep their old controls until relaunched.

ACP clients can query `session/options` before starting or loading a
session. Supply `cwd` and optionally `sessionId` to inspect restored
settings without replaying history. On `session/new` and `session/load`,
duplicate initial option IDs are rejected and unsupported selections are
ignored. An explicit `session/set_config_option` rejects invalid choices.

## Permissions and context

- Halter uses the stock coding prompt. A regular UTF-8 AGENTS.md up to
  64 KiB in the supplied working directory is appended on session creation.
  Project skills are discovered under .agents/skills. A tree containing
  symlinks or other special files is skipped. Ancestor and global files
  are not scanned.
- File tools are rooted in the canonical working directory with Halter’s
  sensitive-path rules. Read, grep, glob and skill lookup run without
  confirmation. File contents and tool results can enter model requests.
- Write, edit and shell each request a single ACP permission. Rejection,
  cancellation, transport failure and a 180-second timeout deny the call.
  Leave Auto Accept off to review each request. An approved shell command
  runs with the account's privileges and can access files outside the
  workspace and the network. Review the full arguments before allowing it.
- Session data, including tool results, is stored locally in SQLite under
  ~/.local/state/halter-acp. Protect this directory as private data.
  ACP session/load checks the workspace and launcher default, restores
  Halter history and the selected model, and replays user and assistant
  text. The original prompt snapshot is retained on resume.
- Live text comes from the provider stream. Halter commits its delta events
  after assembly, so the adapter ignores those copies. Reasoning deltas
  and internal compaction messages remain private. Session replay skips
  harness-authored user messages. Truncated and refused replies return
  `max_tokens` and `refusal` respectively. Tool starts and results are
  sent as ACP updates.
- Paseo’s context meter receives ACP `usage_update` events as the window
  changes and one snapshot on session load. Halter uses the latest
  provider count (input plus output) and estimates changes between
  responses. Compaction replaces that count with an estimate of the new
  window until the next provider report.

## Configuration

The executable reads OMLX_BASE_URL (including /v1), OMLX_MODEL, optional
OMLX_ALTERNATIVES (comma separated) and optional OMLX_API_KEY. HTTPS is
required outside loopback. Models share a 262144 token context setting.
OMLX_STREAM_IDLE_SECS sets the maximum gap between streamed provider events.
It defaults to 180 seconds for local inference queues and accepts values from
1 through 3600 seconds. This overrides only the stream-idle timer; request
setup and compaction retain Halter's standard timeouts.
HALTER_SYSTEM_PROMPT replaces the base prompt.
HALTER_ACP_STATE selects a private, absolute state directory.
OMLX_EXTRA_BODY accepts a JSON object of extra request fields. For example,
`{"temperature":0.2,"chat_template_kwargs":{"enable_thinking":true}}`
preserves the template option while the preset sets effort and token limits.
The adapter ignores legacy `max_tokens`, `reasoning_effort` (including the
template field) and `max_output_tokens` overrides. Halter rejects overrides
of protected fields such as `model`, `input`, `messages`, `tools`, `stream`,
`store`, `reasoning` and `previous_response_id`.

The adapter supports text prompts, one foreground turn at a time, and
the coding tools above. It does not expose MCP, browser or PTY tools,
background jobs, subagent delegation, attachments, per-turn JSON overrides,
or ACP session listing. Model choices come from the launcher.

## Development checks

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 tests/smoke.py
python3 tests/coding.py
python3 tests/protocol.py
python3 tests/recovery.py
```

The Python tests start an ACP subprocess and a loopback HTTP server with
dummy credentials. They cover streaming, cancellation, tool permissions,
workspace limits, model switching, session resume, option discovery,
refusals, truncation and automatic compaction. The recovery fixture checks
expired response IDs, retry and process restart with one approved file append.
It also kills its test adapter during replay and checks that the next prompt
receives its own reply after the session reopens.

To test the installed Paseo provider against a loopback capture server,
run `node tests/paseo-controls.mjs /absolute/path/to/generic-acp-agent.js`
after the debug build. The module is in Paseo's server agent providers.
