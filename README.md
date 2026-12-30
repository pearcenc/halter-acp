# halter-acp

Run [Halter](https://github.com/pearcenc/halter) as a coding agent in
[Paseo](https://paseo.sh/). Paseo starts one Rust process per session and
speaks ACP v1 over standard input and output. The process embeds Halter,
runs tools in the workspace and streams Chat Completions from oMLX.

Our setup serves **NemoChonk Nano 95B** (`NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp`)
with oMLX on a MacBook Pro with an M5 Max and 128 GB of unified memory.

## Requirements

- **The [pearcenc/halter fork on feat/chat-completions](https://github.com/pearcenc/halter/tree/feat/chat-completions) is required.**
  It provides the embedded model registry, streaming Chat Completions with
  tool calls and JSON extensions, and opt-in approval checks that block
  execution when the permission hook fails. Cargo fetches the exact [tested revision](https://github.com/pearcenc/halter/commit/2556737fc053c1d498c1c302d6e46cc0953bcbc8)
  (`2556737fc053c1d498c1c302d6e46cc0953bcbc8`) automatically. No sibling
  checkout or Halter CLI is needed.
- Rust and Cargo, Git, and a running Paseo daemon. Tested with Rust 1.101
  and Paseo 0.21.2 on macOS.
- An oMLX server with a model that supports streaming tool calls. Use the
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
`/v1` (for example, `https://mac.example.com:8999/v1`). The adapter appends
`/chat/completions`.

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

| Preset | `chat_template_kwargs.reasoning_effort` | `thinking_budget` | `max_tokens` |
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

## Configuration

The executable reads OMLX_BASE_URL (including /v1), OMLX_MODEL, optional
OMLX_ALTERNATIVES (comma separated) and optional OMLX_API_KEY. HTTPS is
required outside loopback. Models share a 262144 token context setting.
HALTER_SYSTEM_PROMPT replaces the base prompt.
HALTER_ACP_STATE selects a private, absolute state directory.
OMLX_EXTRA_BODY supplies additional JSON fields. Presets take precedence
over the three settings in the table while preserving unrelated template
options. Model, messages, stream, tools, tool_choice, n and max_completion_tokens
are reserved.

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
```

The Python tests start an ACP subprocess and a loopback HTTP server with
dummy credentials. They cover streaming, cancellation, tool permissions,
workspace limits, model switching, session resume, option discovery,
refusals, truncation and automatic compaction.

To test the installed Paseo provider against a loopback capture server,
run `node tests/paseo-controls.mjs /absolute/path/to/generic-acp-agent.js`
after the debug build. The module is in Paseo's server agent providers.
