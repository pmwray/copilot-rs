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

## OpenAI-compatible API

While the app runs it serves a local API so other programs can use Copilot with any
OpenAI client. It listens on loopback only.

| Endpoint | Notes |
| --- | --- |
| `GET /v1/models` | Lists one model, `copilot` |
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

* **Each API session gets its own hidden copilot.com tab**, and tabs run in parallel
  (each one runs a request at a time). All tabs share one sign-in. A request goes to:
  1. the tab for its **session key**, sent as an `X-Session-Id` header or a
     `session_id` field, when there is one;
  2. otherwise, when it names a **conversation** (`X-Conversation-Id` header or
     `conversation_id` field), the tab on that conversation, opening it if needed;
  3. otherwise, a tab whose last exchange its earlier messages repeat (ordinary
     OpenAI clients resend the whole history), which **continues that chat** and
     sends only the new message;
  4. otherwise, a **new tab** and a new chat, with system messages and earlier turns
     folded into the first prompt.
* Responses carry the Copilot `conversation_id` (in every stream chunk once known, and
  in the JSON reply), so a client can continue a chat later or rename and delete it.
* At most `COPILOT_API_TABS` tabs are open (default 3); past that, an idle tab is
  taken over, or the request waits. Tabs close after `COPILOT_API_IDLE_MINUTES` idle
  (default 10).
* **Expired sessions are retried quietly.** If a send fails, the turn errors before any
  text arrives, or the page drops to signed-out, that tab is reloaded (copilot.com
  signs in again silently) and the request is retried once. The window's own sends do
  the same.
* `image_url` parts given as `data:` URLs are uploaded as attachments; remote image
  URLs are ignored. Tools/function calling, `temperature`, `max_tokens` and similar
  parameters are accepted but ignored: Copilot doesn't support them. Token usage is
  reported as 0.
* If Copilot shows a "verify you are human" check, that tab's window pops up and the
  request waits until you tick it.
* **Watching the API tabs:** the sidebar lists each open API tab with its session, what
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
| `COPILOT_API_PORT` | Port to listen on (default `4141`) |
| `COPILOT_API_KEY` | Require `Authorization: Bearer <key>` |
| `COPILOT_API=0` | Don't start the API |
| `COPILOT_API_TABS` | Most API tabs open at once (default `3`) |
| `COPILOT_API_IDLE_MINUTES` | Close an idle API tab after this long (default `10`) |

## Sign-in and storage

Everything lives under `%LOCALAPPDATA%\copilot-rs\copilot\data`: the WebView2 profile
(`webview2\EBWebView\Default`, with cookies and site storage), `settings.json` and
`themes\`. Your Microsoft account sign-in persists there. copilot.com's own session
cookie only lasts as long as the browser process, so on start the page lands signed
out; the app then presses copilot.com's **Sign in** button itself and the account
sign-in completes without input. The window only appears if Microsoft actually asks
you for something. On exit the pages are closed cleanly so WebView2 saves its cookies.

## Themes

The default theme is **Slate** (slate grey, white text, orange accent); **Slate Light**
and gpui-component's defaults are built in too. The sidebar's *Theme* button cycles
through them and remembers the choice; `COPILOT_THEME=<name>` overrides it for a run.
Drop gpui-component theme files (see `copilot-slate.json` in the themes folder for the
format) into `%LOCALAPPDATA%\copilot-rs\copilot\data\themes` to add your own: they load
live.

## Icon

The app icon (slate tile, orange chat bubble, white sparkle) is drawn in
`crates/app/assets/icon.svg`; `icon.ico` is built from it and embedded as icon
resource 1 by `crates/app/build.rs`, which the window, the taskbar and Explorer use.
The copilot.com page windows use the same icon.

## Status

Early prototype: streaming replies, markdown, new chat, conversation history,
attachments, rename/delete, themes, local OpenAI-compatible API with per-session tabs.
Not yet: model picker, citations, image output.
Unofficial — not affiliated with Microsoft.
