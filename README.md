# copilot

A native Microsoft Copilot (consumer, copilot.com) desktop client written in Rust with
[GPUI](https://gpui.rs) and [gpui-component](https://gpui-kit.com), in the spirit of
[rusty-teams](https://github.com/danieldaeschle/rusty-teams).

## How it works

```
┌──────────────────────────┐   page events (IPC)   ┌─────────────────────────────┐
│ GPUI app (crates/app)    │ ◀──────────────────── │ hidden WebView2             │
│  chat transcript, input  │                       │ (crates/webview)            │
│  markdown rendering      │ ── send / new chat ─▶ │  copilot.com + bridge.js    │
└────────────┬─────────────┘                       └──────────────┬──────────────┘
             │ raw hub frames                                     │ SignalR (JSON)
┌────────────▼─────────────┐                       wss://substrate.office.com/
│ crates/protocol          │                         m365Copilot/Chathub/…
│  SignalR record parser,  │
│  streamed-turn assembler │
└──────────────────────────┘
```

* **Sign-in** happens inside a real copilot.com page running in WebView2, so Windows
  SSO and your Microsoft account work as they do in Edge. The profile is kept in
  `%LOCALAPPDATA%\copilot-rs\copilot\data\webview2`, so you sign in once.
* The page window stays **hidden** and only appears when you need to act: to sign in,
  or to tick Copilot's Cloudflare "Verify you are human" check. Copilot attaches that
  check's proof to each chat request, so the app never builds requests itself.
* `bridge.js` is injected before the page's scripts. It taps the ChatHub WebSocket
  (read-only), watches the DOM for sign-in / ready / verification state, and drives
  the page's composer to send what you type in the native UI.
* `crates/protocol` turns SignalR records into `BotText` / `Progress` /
  `TurnCompleted` events and copes with both cumulative and delta streaming.
* **History**: the page fills its nav pane through a TanStack server function
  (`/_serverFn/…`, action `RefreshNavPane`). The bridge decodes that seroval response,
  sends the chat list to the sidebar, and replays the request when you hit Refresh or
  a reply finishes. Opening a chat navigates the page to it and converts the rendered
  messages back to Markdown.
* **Attachments**: pick files with **Attach** or drop them on the window. They are
  handed to the page's own upload control (`#upload-file-button`), so Copilot uploads
  them exactly as the website would. Free accounts have a daily file allowance.
* **Response mode**: the picker beside Attach chooses Copilot's mode: **Auto** (decides
  how long to think), **Quick Response** or **Think Deeper**. The choice is saved, and the
  page's own picker (`gptSubMenuModelTrigger-Magic` / `-Chat` / `-Reasoning`) is set to
  it before each message. If a mode isn't available, the message goes with the page's
  current mode and a note says so.
* **Stop**: while Copilot answers, Send becomes **Stop** (or press Esc). It presses the
  page's "Stop generating" button, and the partial reply stays in the transcript.
* **Pictures in replies**: pictures Copilot creates, and ones its code draws, show in
  the reply where the page has them (small pixel art at 2×). Click one to open it in
  your picture viewer. Opening a long conversation loads all of its earlier turns.
* **Copy, Try again, Edit**: under each message. Copy takes a reply as Markdown. Try
  again presses Copilot's own Try Again on the last reply (it uses a message), and the
  new answer replaces the old. Edit puts one of your messages back in the box to
  change and send again (Copilot's page can't edit a sent message in place).
* **Code blocks**: syntax-highlighted, with the language, a copy button and **Lines**
  (line numbers on or off for every block; the choice is remembered) above each one.
  Long lines scroll sideways rather than wrap.
* **Suggested follow-ups**: the follow-ups Copilot suggests after a reply show as
  buttons under it; click one to send it.
* **Long documents in parts**: when pasted documents don't fit in one message, they go
  in several, cut at line breaks so table rows and bullets stay whole. Each part but
  the last asks Copilot only to confirm it ("Received part 1 of 3"); the last carries
  your question. Pictures and other files that can't be pasted go with the last part.
* **Documents as text**: when Copilot's upload is unavailable (the control is missing
  or disabled), or when **Settings → Paste documents into the message as text** is on,
  documents are pasted into the message as Markdown instead, between
  `--- Start of document: name ---` and `--- End of document: name ---` lines.
  Word (.docx), PowerPoint (.pptx) and Excel (.xlsx) keep their headings, bullet and
  numbered lists (with nesting), bold/italic, links and tables. Every sheet becomes a
  table, up to 2,000 rows by 60 columns. PDFs give their text only, and text and code
  files pass through as they are. Copilot's composer takes at most 128,000 characters
  (the bridge reads the live limit), so long documents are cut at a line break with a
  note saying how much was included. Images, and old .doc/.xls/.ppt files, still need
  the upload.

### Tools in the chat

Click **Tools off** beside the mode picker (or tick **Settings → Let Copilot use tools**)
and Copilot can work on your PC. Its tools are described in your first message; when
it asks for one, the call shows as a card under its reply with **Allow**, **Always
allow this tool** and **Deny**. The result shows in the card and goes back to Copilot
by itself, round after round, until Copilot answers without calling a tool (at most 20
rounds per message from you; **Stop** ends it). If Copilot says it can't run tools, the
app tells it once that it only has to write the call for the app to run.

Built in:

| Tool | Does |
| --- | --- |
| `run_script` | Runs a PowerShell, cmd or bash (Git for Windows) script; gives the exit code, output and errors. Stops it after `timeout_seconds` (default 120, at most 600). |
| `read_file` | Reads a text file with line numbers, all of it or a line range. |
| `write_file` | Creates a file or replaces its contents. |
| `edit_lines` | Replaces a range of lines (or deletes them, or inserts before a line). Keeps the file's line endings. |
| `replace_text` | Replaces exact text, which must appear once (or every time, with `replace_all`). |
| `list_directory` | Lists a folder. |

More tools come from `tools.json` in the app's data folder (**Settings → Open
tools.json**; **Reload tools** after editing):

```json
{
  "workspace": "C:\\Users\\me\\projects\\game",
  "builtin": true,
  "alwaysAllow": ["read_file", "list_directory"],
  "mcpServers": {
    "filesystem": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "C:\\Users\\me\\projects"] }
  },
  "commands": [
    { "name": "git_log", "description": "Recent commits", "command": "git", "args": ["log", "--oneline", "-n", "{count}"] }
  ]
}
```

* `workspace`: where relative paths start and scripts run (default: your user folder).
* `mcpServers`: local MCP servers, in the format Claude, VS Code and Cursor use
  (`command`, `args`, `env`, `cwd`, `disabled`). Their tools are named
  `<server>__<tool>`. Each server runs while the app does.
* `commands`: programs offered as tools. `{name}` placeholders in `args` become the
  tool's arguments (strings unless you give a `parameters` JSON Schema); an argument
  that is only a placeholder is left out when Copilot doesn't give it. The program is
  started directly, never through a shell, so values can't add commands.
* `alwaysAllow`: tools that run without asking. **Always allow this tool** adds to it.

Everything a tool reads or prints goes to Copilot (Microsoft), so allow calls with care.

## Build & run (Windows)

Requires Rust 1.90+ and the WebView2 runtime (preinstalled on Windows 11).

```powershell
cargo run --release -p copilot-app
```

Useful environment variables:

| Variable | Effect |
| --- | --- |
| `RUST_LOG=debug` | Log every page event |
| `COPILOT_DUMP_FRAMES=1` | Log raw ChatHub frames (handy when the protocol changes) |

### Building with Docker

The `Dockerfile` cross-compiles the Windows release build on Linux with
[cargo-xwin](https://github.com/rust-cross/cargo-xwin), so no Windows machine is
needed:

```powershell
docker build --output type=local,dest=dist .
```

That leaves `dist\copilot.exe`. cargo-xwin downloads the MSVC CRT and Windows SDK
libraries, which come under Microsoft's licence terms. GPUI compiles its Direct3D
shaders with `fxc.exe`, which only runs on Windows, so the compiled shaders are kept
in `build/shaders`. After changing the gpui version, refresh them on Windows with
`build\update-shaders.ps1`.

### Releases

`.github/workflows/release.yml` runs the Docker build on every push and pull request,
and keeps `copilot-windows-x64.zip` as a build artifact. Pushing a version tag
publishes it as a GitHub release:

```powershell
git tag v0.1.0
git push origin v0.1.0
```

## OpenAI-compatible API

While the app runs it serves a local API so other programs can use Copilot with any
OpenAI client. It listens on loopback only.

| Endpoint | Notes |
| --- | --- |
| `GET /v1/models` | Lists `copilot` (Auto), `copilot-quick` and `copilot-think-deeper`; the `model` you send picks Copilot's response mode (anything else is Auto) |
| `GET /v1/usage` | Copilot's usage allowances (see below) |
| `POST /v1/chat/completions` | `stream: true` (SSE chunks) or a single JSON response |
| `GET /v1/conversations` | The sidebar's conversations: `id`, `title`, `updated_at` (Unix seconds) |
| `GET /v1/conversations/{id}` | A conversation's `messages` (`role`, `content`) |
| `PATCH /v1/conversations/{id}` | Rename: body `{"title": "New name"}` |
| `DELETE /v1/conversations/{id}` | Delete (permanent, as in Copilot itself) |
| `GET /health` | Returns `ok` |

```powershell
curl.exe http://127.0.0.1:4141/v1/chat/completions -H "Content-Type: application/json" -d '{\"model\":\"copilot\",\"messages\":[{\"role\":\"user\",\"content\":\"Hello\"}]}'
```

```python
from openai import OpenAI
client = OpenAI(base_url="http://127.0.0.1:4141/v1", api_key="unused")
for chunk in client.chat.completions.create(
    model="copilot", stream=True,
    messages=[{"role": "user", "content": "Write a haiku about Rust"}],
):
    print(chunk.choices[0].delta.content or "", end="")
```

How requests map onto Copilot:

* **Each program gets its own hidden copilot.com tab**, and tabs run in parallel
  (each one runs a request at a time). All tabs share one sign-in. The API only
  listens on this computer, so it can tell which process sent a request: each app,
  and each VS Code window (Continue runs in that window's extension host), gets a tab
  of its own with nothing to configure. A request goes to:
  1. the tab for its **session key**, sent as an `X-Session-Id` header or a
     `session_id` field; without one, the program that sent it is the session;
  2. otherwise, when it names a **conversation** (`X-Conversation-Id` header or
     `conversation_id` field), the tab on that conversation, opening it if needed;
  3. otherwise, a tab whose last exchange its earlier messages repeat.

  Within its tab, a request whose earlier messages repeat the tab's last exchange
  (ordinary OpenAI clients resend the whole history) **continues that chat** and sends
  only the new message. One that carries on an earlier chat of the tab (another
  Continue thread, say) reopens that conversation. Anything else starts a new chat
  there, with system messages and earlier turns folded into the first prompt.
* A new tab opens only when no idle tab is free to reuse: tabs nobody owns, and tabs
  whose program has exited, are taken over first.
* Responses carry the Copilot `conversation_id` (in every stream chunk once known, and
  in the JSON reply), so a client can continue a chat later or rename and delete it.
* At most `COPILOT_API_TABS` tabs are open (default 4); past that, an idle tab is
  taken over, or the request waits. Tabs close after `COPILOT_API_IDLE_MINUTES` idle
  (default 10).
* **Expired sessions are retried quietly.** If a send fails, the turn errors before any
  text arrives, or the page drops to signed-out, that tab is reloaded (copilot.com
  signs in again silently) and the request is retried once. The window's own sends do
  the same.
* `image_url` parts given as `data:` URLs are uploaded as attachments; remote image
  URLs are ignored.
* Documents go in `file` parts, as in OpenAI's API:
  `{"type":"file","file":{"filename":"plan.docx","file_data":"data:<mime>;base64,…"}}`
  (Responses-style `{"type":"input_file","filename":…,"file_data":…}` works too, and
  `file_data` may be bare base64). Word, Excel, PowerPoint, PDF and text files are
  uploaded when Copilot takes uploads and pasted in as Markdown when it doesn't; too
  long for one message, they go in parts and only the final answer is returned.
  `file_id` isn't supported (there is no `/v1/files`). `temperature`, `max_tokens` and
  similar parameters are accepted but ignored: Copilot doesn't support them. Token usage
  is reported as 0.
* **Tools (function calling)** work as in OpenAI's API, by emulation. Send `tools`
  (and optionally `tool_choice`: `auto`, `none`, `required` or a named function); the
  answer comes back with `tool_calls` and `finish_reason: "tool_calls"` when Copilot
  wants one run. Your program runs it and sends the result as a `role: "tool"` message
  (with `tool_call_id`), and Copilot carries on. Behind the scenes the tools are
  described in the prompt and Copilot writes each call as a `tool_call` code block,
  which the API turns into `tool_calls`. If Copilot answers that it can't run tools,
  it is asked once more, told that it only has to format the call for the agent to
  run; that usually works, and only the second answer is returned. With tools on
  offer, a streamed answer arrives in one go at the end, since a call can't be told
  from prose until the reply is complete. Each round of tool results is another
  Copilot message.
* If Copilot shows a "verify you are human" check, that tab's window pops up and the
  request waits until you tick it.
* **Watching the API tabs:** the sidebar lists each open API tab with its owner (such
  as `Code (pid 1234)`, or the session key), what
  it is doing (signing in, waiting for Copilot, answering, idle…) and its conversation.
  Its **Show** button opens that tab's real copilot.com page in a window, so you can
  see exactly what Copilot is doing; **Hide** (or closing the window) puts it back.
  Each tab's log lines are prefixed `API tab <n>:`.

### Using it from Continue (VS Code)

Add a model to Continue's `config.yaml`:

```yaml
models:
  - name: Copilot (local)
    provider: openai
    model: copilot
    apiBase: http://127.0.0.1:4141/v1
    apiKey: unused
    roles: [chat, edit]
```

Use it for chat and edit only: the API has no `/v1/completions` endpoint for tab
autocomplete, and Copilot can't call Continue's tools.

| Variable | Effect |
| --- | --- |
| `COPILOT_API_PORT` | Port for this run, overriding the one saved in Settings |
| `COPILOT_API_KEY` | Require `Authorization: Bearer <key>` |
| `COPILOT_API=0` | Don't start the API |
| `COPILOT_API_TABS` | Most API tabs open at once (default `4`) |
| `COPILOT_API_IDLE_MINUTES` | Close an idle API tab after this long (default `10`) |

The port is set in **Settings**: the cog at the top of the sidebar, then *Settings…*
(default 4141). Saving moves the running server to the new port straight away and
remembers it in `settings.json`. The new port is opened before the old one closes, so
a port that's in use leaves the server where it was.

## Usage and context size

Copilot's page reads the account's allowances from `UsageStatus`
(`substrate.office.com/m365Copilot/UsageStatus`). The bridge passes on the page's own
reply, and asks again a few seconds after each answer.

* **Status bar** (under the chat): the daily allowance, messages today and file uploads.
  An allowance that is out or nearly out shows in red with its reset time. The right-hand
  side shows this chat's message count against its limit (from the `throttling` block in
  Copilot's replies) and an estimated context size. Click the left-hand side to open the
  usage page.
* **Usage page** (cog → **Usage…**): every allowance with a bar, what is left and when it
  resets, plus OneDrive storage, and the current conversation's figures.
* **API**: `GET /v1/usage` returns the same allowances as JSON (`resource`, `label`,
  `total`, `remaining`, `has_access`, `reset_at` in Unix seconds).

Copilot doesn't report tokens. The context figure counts the characters sent and received
in this window, including documents pasted as text, at about four characters a token. When
the daily allowance (`CostQuota`) runs out, Copilot stops answering until it resets. When
file uploads (`FileReference`) run out, Copilot disables its upload button, and documents
are pasted as text instead.

## Sign-in and storage

Everything lives under `%LOCALAPPDATA%\copilot-rs\copilot\data`: the WebView2 profile
(`webview2\EBWebView\Default`, with cookies and site storage), `settings.json` and
`themes\`. Your Microsoft account sign-in persists there. copilot.com's own session
cookie only lasts as long as the browser process, so on start the page lands signed
out; the app then presses copilot.com's **Sign in** button itself and the account
sign-in completes without input. The window only appears if Microsoft actually asks
you for something. On exit the pages are closed cleanly so WebView2 saves its cookies.

## Microsoft 365 Copilot (experimental)

**Settings → Use Microsoft 365 Copilot (work account)** (or `COPILOT_SITE=m365` for one
run) points the app at `copilot.cloud.microsoft`, where `m365.cloud.microsoft/chat`
now redirects. Restart the app after changing it, and sign in with your work account
when its page appears. That site serves the same web app as copilot.com (the same
pages, composer, Send and New buttons, mode picker and upload control), so sending
works the same way. It was built without a work account, though, so:

* Replies are read from the chat hub when it answers in copilot.com's format, and
  otherwise from the page itself (as Markdown, finished once **Stop** has gone and the
  text has settled). Read from the page, the window still shows the reply as it grows,
  but API clients get it in one go at the end.
* History, usage, rename/delete and opening saved conversations may not work.
* Check your organisation allows tools like this before using it at work.

**Record a capture** (Settings, or `COPILOT_CAPTURE=1` for one run) writes socket
addresses and messages, request addresses and a summary of the page parts the app
found to `capture.log` in the data folder, so the work protocol can be worked out.
Anything that looks like a token (JWTs, bearer values, secret-looking parameters and
fields) is removed. It still holds the text of messages sent while it records, so
record a harmless test chat only, read it before sharing it, and turn it off after.

## Tray and floating window

On Windows the app keeps an icon in the tray (next to the clock). Closing the
window hides it there and the app, and its API, keep running; click the icon for
a small always-on-top floating chat, or right-click it and choose **Quit** to
exit. **Float** (next to the cog) shrinks the full window to the floating one and
**Expand** brings it back; both sizes are remembered.

**Settings → Tray and floating window → Alt+Space** opens the floating window
from any app. It is off by default, because while it is on Alt+Space no longer
opens the window menu (move, size, close) in other apps.

## Themes

The default theme is **Slate** (slate grey, white text, orange accent); **Slate Light**
and gpui-component's defaults are built in too. Pick one from the *Theme* submenu of
the cog menu at the top of the sidebar (which also has *Show web page* and *Reload
session*); the choice is remembered; `COPILOT_THEME=<name>` overrides it for a run.
Drop gpui-component theme files (see `copilot-slate.json` in the themes folder for the
format) into `%LOCALAPPDATA%\copilot-rs\copilot\data\themes` to add your own: they load
live.

## Icon

The app icon (slate tile, orange chat bubble, white sparkle) is drawn in
`crates/app/assets/icon.svg`; `icon.ico` is built from it and embedded as icon
resource 1 (with version info, from `crates/app/assets/app.rc`) by
`crates/app/build.rs`, which the window, the taskbar and Explorer use.
The copilot.com page windows use the same icon.

## Status

Early prototype: streaming replies, markdown, new chat, conversation history,
attachments, rename/delete, themes, local OpenAI-compatible API with per-session tabs,
tools (built-in script and file tools, MCP servers, registered commands) in the chat
and tool calling through the API.
Not yet: citations, pictures in API replies, Deep Research.
Unofficial — not affiliated with Microsoft.
