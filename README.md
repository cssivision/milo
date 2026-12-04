# milo

`milo` is a channel-agnostic agent runtime powered by a
[Rig](https://rig.rs/) Agent and an OpenAI Chat Completions compatible model
API. Included Gateways are WeCom Bot WebSocket and an authenticated HTTP SSE
endpoint.

```text
WeCom ↔ WeCom Gateway ↔ Gateway Runtime ↔ Rig Agent ↔ Model API
```

The Gateway owns channel protocol, reconnects, access policies, and conversion
between WeCom frames and normalized messages. The Agent owns model inference
and conversation history. They communicate through an in-process, channel
independent interface, so a future HTTP or WebSocket Agent client can replace
the Rig implementation without changing the WeCom adapter.

## Configure

Create a WeCom intelligent Bot and obtain its `bot_id` and `secret`. Copy the
example configuration and fill in every placeholder:

```sh
cp config.toml.example config.toml
```

`config.toml` is the sole source of configuration, including credentials, and
is ignored by Git. Configure channels with `[[gateway]]` entries. A
`type = "wecom"` entry supports `open`, `allowlist`, and `disabled` access
policies for direct messages and group messages. An `allowlist` policy requires
its matching `*_allow_from` list to contain one or more WeCom user IDs.

A `type = "http"` entry requires `listen_addr` and `bearer_token`. Its
`listen_addr` may use any IP address and port, such as `127.0.0.1:3000` or
`0.0.0.0:8080`.

The `[model]` endpoint must implement OpenAI's Chat Completions API
(`POST /v1/chat/completions`). Set `base_url` to the API's versioned base URL,
for example `https://api.openai.com/v1`.

Optional `[[mcp]]` entries connect to Streamable HTTP MCP servers during
startup. Their tools are made available to the model as
`<server-name>__<tool-name>`:

```toml
[[mcp]]
name = "github"
url = "https://mcp.example.com/mcp"

[mcp.headers]
Authorization = "Bearer replace_with_a_token"
```

`[agent]` controls the system prompt, profile seeds, shared skills, built-in
toolsets, and execution limits. All file paths in this section, as well as
`storage_dir` and `profile_dir`, are resolved relative to `config.toml`.
`disabled_toolsets` can disable `current_time`, `profile`, `file`, `terminal`,
`todo`, `skills`, or a configured MCP server such as `mcp:github`.

Set `[log].level` to `off`, `error`, `warn`, `info`, `debug`, or `trace`.
The application records lifecycle, connection, authentication, and error events
but does not log credentials or message content.

## Run

```sh
cargo run --release -- -c config.toml
```

## Gateways

Each `[[gateway]]` entry starts one Gateway instance. All Gateway instances
share the same Agent Runtime but preserve their own channel protocol,
credentials, and access policy.

### WeCom Gateway

Create an intelligent Bot in the WeCom management console, enable API long
connection mode, then copy its `bot_id` and `secret` into a
`type = "wecom"` Gateway entry:

```toml
[[gateway]]
type = "wecom"
bot_id = "your_bot_id"
secret = "your_bot_secret"
websocket_url = "wss://openws.work.weixin.qq.com"
dm_policy = "open"
group_policy = "open"
```

Start `milo`, then send the Bot a direct message or mention it in a group. It
authenticates with `aibot_subscribe`, receives `aibot_msg_callback` frames, and
returns incremental responses through `aibot_respond_msg` stream frames. Each
reply reuses one stream ID until its final frame sets `finish` to `true`.
Connection failures are retried with an exponential backoff capped at 30
seconds.

### HTTP SSE Gateway

The HTTP Gateway exposes `GET /health` and an authenticated
`POST /v1/chat/stream` endpoint. Use `curl -N` to avoid buffering the SSE
response:

```sh
curl -N http://127.0.0.1:3000/v1/chat/stream \
  -H 'Authorization: Bearer replace_with_a_long_random_token' \
  -H 'Content-Type: application/json' \
  -d '{"message":"你好","session_id":"demo","profile_id":"alice"}'
```

`profile_id` is required. Provide a stable value to isolate sessions and
profile files between HTTP users. `session_id` is optional and is generated
when absent.

Requests can carry media through `attachments`. Each attachment accepts
`content_type`, optional `file_name` and metadata, plus exactly one of:

- `data`: Base64-encoded bytes.
- `uri`: an HTTP(S) URL. Milo permits only public resolved IPs, follows at
  most three redirects, limits each attachment to 20 MiB, and limits the
  request total to 50 MiB.

```json
{
  "message": "Describe this image",
  "profile_id": "alice",
  "session_id": "demo",
  "attachments": [
    {
      "content_type": "image/png",
      "file_name": "diagram.png",
      "data": "iVBORw0KGgoAAAANSUhEUg..."
    }
  ]
}
```

Images, supported audio and video formats, PDFs, and UTF-8 text documents are
converted to Rig multimodal user content. The selected provider/model must
support the supplied modality; unsupported MIME types fail the agent request.

It emits `text_delta`, `reasoning_delta`, `tool_call`, `tool_result`,
`completion_call`, `retried`, `completed`, and `error` SSE events. Every SSE
data payload is a normalized outbound message with `chat_id`, `text`,
`msg_type`, optional `reply_to_message_id`, and event-specific `metadata`.
Tool calls and results are streamed as incremental events, followed by an event
whose `completed` field is `true`. The final `completed` event contains the
complete response text.

### Persistent Conversations

Rig's filesystem-backed conversation memory persists each
`channel + profile_id + session_id` under `.milo/sessions/`. Session-local
todo lists are stored separately under `.milo/todos/` using a hash of that same
session identity. Per-user profiles remain in
`.milo/profile/<user-hash>/user.md` and `soul.md`.

`user.md` and `soul.md` are loaded into the system prompt for every request.
The agent can selectively update its current user's `user.md` through the
`profile` tool; it cannot modify `soul.md`.

On first access, `[agent].profile_path` can seed missing profile files from
`SOUL.md` and `USER.md`. Existing per-user profile files are never replaced.

### Built-in Tools, Skills, and Sandbox

Milo registers `current_time`, `profile`, `todo_list`, skill, file, and
terminal toolsets by default. `todo_list` reads the current checklist when
called without `todos`; otherwise it replaces the checklist, or merges
updates by ID when `merge` is true. Todo items support `pending`,
`in_progress`, `completed`, and `cancelled` states and are isolated to the
current session.

The skills toolset exposes `skills_list`, `skill_view`, and `skill_manage`.
Shared skills from `[agent].shared_skills_dir` are copied to
`.milo/skills/global` at startup. Personal skills are profile-scoped, override
shared skills with the same name, and are stored beneath
`.milo/skills/profiles/`. A skill directory must contain a `SKILL.md`; viewing
a skill mirrors its files into the session sandbox under `.milo/skills/<name>/`.

`read_file`, `write_file`, `patch`, `search_files`, and `terminal` use the
optional `[sandbox]` configuration. File paths are relative to the sandbox
workspace; absolute, traversing, and known binary-file paths are rejected.
`read_file` provides numbered output, an `offset` and `limit` (up to 2,000
lines), and continuation markers near 100K characters. `write_file`
atomically replaces a text file. `patch` applies a complete structured
multi-file patch such as:

```text
*** Begin Patch
*** Update File: src/main.rs
@@
-old
+new
*** End Patch
```

It supports `Add File`, `Update File`, `Delete File`, and `Move to`. Milo
validates every operation and hunk before writing; individual file writes are
atomic, but a later commit failure can leave earlier operations applied.
`search_files` searches text or file names with capped results.

`agent.max_turns`, `agent.max_parallel_tool_calls`, and
`agent.run_timeout_seconds` bound each agent run. Runs for the same user and
conversation are serialized; separate sessions can run concurrently. Within a
run, tools that Rig permits to overlap can execute concurrently in the local
sandbox. Tools with overlapping workspace footprints remain ordered by Rig.
The terminal tool declares the whole workspace as writable because arbitrary
commands may modify any project path.

Select the sandbox backend with `sandbox.backend`; local settings belong under
`[sandbox.local]`. The `terminal` tool accepts a shell command string and an
optional timeout in seconds. It does not apply a terminal-level command policy
or allowlist; the selected sandbox backend controls execution.

`sandbox.backend = "local"` selects Milo's built-in Linux local backend. The
backend registry permits applications embedding Milo to register additional
implementations under their own names; an unregistered backend fails during
startup rather than falling back to local execution.

The sandbox starts a sibling `milo-sandbox` helper binary. For local
development, build both binaries before enabling it:

```sh
cargo build --bins
```

`workspace_root` is the real project directory used by the local sandbox. When
omitted, it defaults to Milo's process working directory.
Terminal and file tools modify it directly, so use normal Git workflows such
as `git diff` and `git commit` to inspect and retain changes. Milo does not
create a per-conversation overlay workspace or automatically discard project
changes at shutdown.

The HTTP gateway may provide an absolute existing `workspace_dir` in a chat
request. That request's tools use the specified directory instead of
`workspace_root`; requests without it use the configured fallback. This field
is intended only for trusted local orchestration clients because it selects a
host filesystem directory.

When enabled on Linux, each execution starts in user, mount, PID, IPC, and UTS
namespaces. It uses Landlock for filesystem restrictions, seccomp for dangerous
syscall denial, and a timeout. Commands retain the host network; use normal
network controls when access must be restricted. The sandbox applies CPU,
address-space, process-count, and output-size limits. If a required kernel
feature or setup step fails, execution fails rather than running on the host.

### WeCom Media

WeCom long connections accept text, mixed text/image, voice transcription,
image, file, and video callbacks. Image, file, and video payloads are
downloaded and decrypted with their per-message AES key before they reach the
agent. WeCom constrains ordinary image, voice, file, and video messages to
direct messages. Outbound image, file, voice, and video messages require a
platform `media_id`; Milo does not generate or upload media IDs itself.

The application uses Tokio for the Bot WebSocket, reconnect and heartbeat
tasks, and Rig's HTTP model requests.
