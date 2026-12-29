// Injected into every document the hidden WebView2 loads, before page scripts run.
// It reports to Rust through window.ipc.postMessage(JSON) and exposes
// window.__copilotBridge for Rust to call via evaluate_script.
//
// It never touches tokens or the Turnstile challenge: the page keeps doing its own
// auth and request signing. We only tap what the ChatHub socket receives, watch
// the DOM for state changes, and drive the composer like a user would.
(() => {
  if (window.__copilotBridge) return;

  const post = (msg) => {
    try {
      window.ipc.postMessage(JSON.stringify(msg));
    } catch (_) {}
  };

  const host = location.hostname;
  const isLogin = /(^|\.)login\.(live|microsoftonline)\.com$|^account\.live\.com$/.test(host);
  if (isLogin) {
    // Only signal from the top frame; the app shows the window so the user can sign in.
    // Silent sign-in passes through these pages in a blink; only ask for the
    // window if the page is still here after a moment (the user must act).
    if (window.top === window) {
      setTimeout(() => post({ kind: "auth_required", url: location.origin }), 2500);
    }
    return;
  }
  // The app says which Copilot it is using (Settings → Copilot service).
  const SITE = window.__copilotSite === "m365" ? "m365" : "consumer";
  const CAPTURE = !!window.__copilotCapture;
  const isConsumerHost = /(^|\.)copilot\.(com|microsoft\.com)$/.test(host);
  // Microsoft 365 Copilot (work accounts). Experimental: built without access to it.
  // m365.cloud.microsoft/chat now redirects to copilot.cloud.microsoft/home.
  const isM365Host = /(^|\.)(copilot\.cloud\.microsoft|m365\.cloud\.microsoft|microsoft365\.com)$/.test(host);
  if (!(SITE === "m365" ? isM365Host : isConsumerHost)) return;

  // ---- Capture (M365 diagnostics) -------------------------------------------
  // With capture on, socket addresses and messages and request addresses are
  // written to a log file, so the M365 protocol can be worked out later. Anything
  // that looks like a token or key is removed here (and again in Rust).
  const SECRET_KEY = /token|auth|key|secret|password|signature|sig$|cookie|code$|assertion|proof/i;
  const redactText = (text) =>
    String(text)
      .replace(/eyJ[\w-]{10,}\.[\w-]{10,}(\.[\w-]*)?/g, "[jwt]")
      .replace(/(bearer|mbi_ssl)\s+[\w.~+\/=-]+/gi, "$1 [redacted]")
      .replace(/([?&;](?:[\w.-]*(?:token|auth|key|secret|sig|signature|code|assertion)[\w.-]*))=[^&#\s"']*/gi, "$1=[redacted]");
  const redactJson = (value, depth = 0) => {
    if (depth > 30 || value === null || typeof value !== "object") {
      return typeof value === "string" ? redactText(value) : value;
    }
    if (Array.isArray(value)) return value.map((v) => redactJson(v, depth + 1));
    const out = {};
    for (const [k, v] of Object.entries(value)) {
      out[k] = SECRET_KEY.test(k) && typeof v === "string" ? "[redacted]" : redactJson(v, depth + 1);
    }
    return out;
  };
  // A socket message: SignalR records (JSON ended by 0x1E), plain JSON, or text.
  const redactMessage = (data) => {
    if (typeof data !== "string") return `[${(data && (data.byteLength || data.size)) || 0} binary bytes]`;
    return data
      .split("\u001e")
      .map((part) => {
        if (!part.trim()) return part;
        try {
          return JSON.stringify(redactJson(JSON.parse(part)));
        } catch (_) {
          return redactText(part);
        }
      })
      .join("\u001e");
  };
  let captured = 0;
  const CAPTURE_LIMIT = 1500;
  const capture = (what, url, data) => {
    if (!CAPTURE || captured >= CAPTURE_LIMIT) return;
    captured++;
    const entry = { what, url: url ? redactText(url) : undefined };
    if (data !== undefined) {
      const text = redactMessage(data);
      entry.data = text.length > 20000 ? text.slice(0, 20000) + `… [${text.length} characters]` : text;
    }
    if (captured === CAPTURE_LIMIT) entry.note = "capture limit reached";
    post({ kind: "capture", entry });
  };

  // ---- ChatHub socket tap -------------------------------------------------
  const NativeWebSocket = window.WebSocket;
  const isHub = (url) => /\/m365Copilot\/Chathub\//i.test(String(url)) || (SITE === "m365" && /chathub/i.test(String(url)));
  // Hub messages seen since the last send (the M365 page-reading fallback waits for none).
  let hubMessages = 0;

  class TappedWebSocket extends NativeWebSocket {
    constructor(url, protocols) {
      super(url, protocols);
      const address = String(url);
      if (CAPTURE) {
        capture("socket open", address);
        this.addEventListener("message", (event) => capture("socket receive", address, event.data));
        this.addEventListener("close", (event) => capture("socket close", address, `code ${event.code}`));
      }
      if (!isHub(url)) return;
      let conversationId = null;
      try {
        const params = new URL(url).searchParams;
        conversationId = params.get("ConversationId") || params.get("conversationId");
      } catch (_) {}
      post({ kind: "hub_open", conversationId });
      this.addEventListener("message", (event) => {
        if (typeof event.data === "string") {
          hubMessages++;
          post({ kind: "frame", data: event.data });
        }
      });
      this.addEventListener("close", (event) =>
        post({ kind: "hub_closed", code: event.code })
      );
    }
    send(data) {
      if (CAPTURE) capture("socket send", this.url, data);
      return super.send(data);
    }
  }
  window.WebSocket = TappedWebSocket;
  // Server-sent events, in case M365 streams replies that way.
  if (CAPTURE && window.EventSource) {
    const NativeEventSource = window.EventSource;
    window.EventSource = class extends NativeEventSource {
      constructor(url, config) {
        super(url, config);
        capture("event source open", String(url));
        this.addEventListener("message", (event) => capture("event source message", String(url), event.data));
      }
    };
  }

  // ---- DOM state ----------------------------------------------------------
  const composer = () =>
    document.querySelector('[role="textbox"][data-lexical-editor="true"]') ||
    document.querySelector("#m365-chat-editor-target-element") ||
    document.querySelector('[role="textbox"][contenteditable="true"]') ||
    (SITE === "m365" ? document.querySelector('[contenteditable="true"][aria-label*="message" i]') : null);
  const sendButton = () => document.querySelector('button[aria-label="Send"]');
  // Shown in place of Send while Copilot is answering ("Stop generating").
  const stopButton = () =>
    [...document.querySelectorAll("button")].find((b) => /^stop\b/i.test(b.getAttribute("aria-label") || ""));

  // ---- Response mode (the composer's model picker) ------------------------------
  // The picker button reads "Auto, Model Selector"; its menu items carry test ids
  // gptSubMenuModelTrigger-Magic / -Chat / -Reasoning.
  const MODE_LABELS = { Magic: "Auto", Chat: "Quick Response", Reasoning: "Think Deeper" };
  const modeButton = () =>
    [...document.querySelectorAll("button")].find((b) => /model selector/i.test(b.getAttribute("aria-label") || ""));
  const currentMode = () => {
    const button = modeButton();
    return button ? (button.getAttribute("aria-label") || "").split(",")[0].trim() : null;
  };
  const closeMenus = () => {
    for (const target of [document.activeElement, document.body, document]) {
      if (target) target.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", code: "Escape", bubbles: true }));
    }
  };
  // Pick a mode before sending. Problems are reported but don't stop the send.
  const setMode = async (key) => {
    const wanted = MODE_LABELS[key];
    if (!wanted) return;
    const button = await waitFor(modeButton, 3000);
    if (!button) {
      post({ kind: "log", message: "mode: no model picker on the page" });
      return;
    }
    if (currentMode() === wanted) return;
    button.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    button.click();
    const item = await waitFor(() => document.querySelector(`[data-testid="gptSubMenuModelTrigger-${key}"]`), 2000);
    if (!item || item.getAttribute("aria-disabled") === "true") {
      closeMenus();
      post({ kind: "notice", message: `${wanted} isn't available right now, so this was sent with ${currentMode() || "the current mode"}.` });
      return;
    }
    item.click();
    if (!(await waitFor(() => currentMode() === wanted, 2000))) {
      closeMenus();
      post({ kind: "log", message: `mode: picked ${wanted} but the page shows ${currentMode()}` });
    } else {
      post({ kind: "log", message: `mode: ${wanted}` });
    }
  };
  // The sidebar's "New" link (it was labelled "New chat" in older builds).
  const newChatButton = () =>
    document.querySelector('a[aria-label="New" i], button[aria-label="New" i]') ||
    document.querySelector('a[aria-label^="New chat" i], button[aria-label^="New chat" i]') ||
    document.querySelector('a[href="/home"], a[href^="/home?"]') ||
    [...document.querySelectorAll("a,button")].find((el) => /^\s*new chat\s*$/i.test(el.innerText || ""));
  const HOME_PATH = "/home";

  const challengeVisible = () => {
    if (document.querySelector('iframe[src*="challenges.cloudflare.com"]')) {
      const frame = document.querySelector('iframe[src*="challenges.cloudflare.com"]');
      const rect = frame.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0) return true;
    }
    for (const dialog of document.querySelectorAll('[role="dialog"],[role="alertdialog"]')) {
      if (/verification required|verify you are human/i.test(dialog.innerText || "")) return true;
    }
    return false;
  };

  let lastReady = null;
  let historyLoaded = false;
  let lastChallenge = null;
  let lastSignedOut = null;
  const check = () => {
    const ready = !!composer();
    if (ready !== lastReady) {
      lastReady = ready;
      post({ kind: "ready", ready });
      // A freshly loaded page has the list built into its HTML, which can't be
      // tapped: ask for it once the page is up (and so signed in).
      if (ready && !historyLoaded) {
        historyLoaded = true;
        setTimeout(() => loadHistory(), 500);
      }
    }
    const challenge = challengeVisible();
    if (challenge !== lastChallenge) {
      lastChallenge = challenge;
      post({ kind: "challenge", visible: challenge });
    }
    // The signed-out marketing page has a "Sign in" call to action and no composer.
    const signedOut =
      !ready && /sign in/i.test(document.title || "") && !!document.querySelector("a,button");
    if (signedOut !== lastSignedOut) {
      lastSignedOut = signedOut;
      post({ kind: "signed_out", signedOut });
    }
  };
  let scheduled = false;
  const schedule = () => {
    if (scheduled) return;
    scheduled = true;
    setTimeout(() => {
      scheduled = false;
      check();
    }, 150);
  };
  const startObserver = () => {
    new MutationObserver(schedule).observe(document.documentElement, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["aria-label", "src", "style", "class"],
    });
    check();
  };
  if (document.documentElement) startObserver();
  else document.addEventListener("DOMContentLoaded", startObserver);
  setInterval(check, 2000);

  // ---- Commands from Rust --------------------------------------------------
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const waitFor = async (fn, timeoutMs) => {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      const value = fn();
      if (value) return value;
      await sleep(100);
    }
    return null;
  };

  // ---- Conversation history (nav pane server function) ----------------------
  // The nav pane is filled by a TanStack server function (/_serverFn/<hash>,
  // action "RefreshNavPane") whose response is seroval-encoded. We decode it and
  // pick out conversationPageHistoryList.chats. The last such request is kept so
  // Rust can ask for a refresh by replaying it.
  const CONSTANTS = [null, undefined, true, false, -0, Infinity, -Infinity, NaN];
  // seroval stores strings JS-escaped inside the JSON.
  const UNESCAPE = { '\\\\': "\\", '\\"': '"', "\\n": "\n", "\\r": "\r", "\\b": "\b", "\\t": "\t", "\\f": "\f", "\\x3C": "<", "\\u2028": "\u2028", "\\u2029": "\u2029" };
  const deserializeString = (str) =>
    String(str).replace(/\\\\|\\"|\\n|\\r|\\b|\\t|\\f|\\x3C|\\u2028|\\u2029/g, (m) => UNESCAPE[m]);
  const ESCAPE = { '"': '\\"', "\\": "\\\\", "\n": "\\n", "\r": "\\r", "\b": "\\b", "\t": "\\t", "\f": "\\f", "<": "\\x3C", "\u2028": "\\u2028", "\u2029": "\\u2029" };
  const serializeString = (str) => String(str).replace(/["\\\n\r\b\t\f<\u2028\u2029]/g, (c) => ESCAPE[c]);
  const decodeSeroval = (root) => {
    const refs = new Map();
    const walk = (node) => {
      if (!node || typeof node !== "object") return node;
      switch (node.t) {
        case 0: return Number(node.s);
        case 1: return deserializeString(node.s);
        case 2: return CONSTANTS[node.s];
        case 4: return refs.get(node.i);
        case 5: return node.s;
        case 9: {
          const out = [];
          if (node.i !== undefined) refs.set(node.i, out);
          for (const item of node.a || []) out.push(walk(item));
          return out;
        }
        case 10:
        case 11: {
          const out = {};
          if (node.i !== undefined) refs.set(node.i, out);
          const keys = (node.p && node.p.k) || [];
          const values = (node.p && node.p.v) || [];
          keys.forEach((key, index) => {
            out[key] = walk(values[index]);
          });
          return out;
        }
        default: return undefined;
      }
    };
    return walk(root);
  };
  const findKey = (value, key, depth = 0) => {
    if (!value || typeof value !== "object" || depth > 12) return undefined;
    if (Object.prototype.hasOwnProperty.call(value, key)) return value[key];
    for (const child of Object.values(value)) {
      const found = findKey(child, key, depth + 1);
      if (found !== undefined) return found;
    }
    return undefined;
  };
  let lastHistoryRequest = null;
  // A RefreshNavPane request asks for the whole list only when it has no
  // conversationHistoryFilter; after a turn the page sends filtered ones that
  // return just a few conversations.
  const isFullHistoryRequest = (body) => {
    try {
      const parsed = JSON.parse(body);
      const decoded = decodeSeroval(parsed && typeof parsed.t === "object" ? parsed.t : parsed);
      const filter = findKey(decoded, "conversationHistoryFilter");
      return filter === null || filter === undefined;
    } catch (_) {
      return false;
    }
  };
  const reportHistory = (text, partial) => {
    try {
      reportHistoryList(findKey(decodeSeroval(JSON.parse(text)), "conversationPageHistoryList"), partial);
    } catch (error) {
      post({ kind: "log", message: "history decode failed: " + error });
    }
  };
  // Copilot now sends the list as plain JSON in its route data (GET /home with
  // accept: application/json and x-route-id: root), under the GetSections query,
  // and builds it into the HTML of a freshly loaded page.
  const HISTORY_HEADERS = { accept: "application/json", "x-route-id": "root" };
  const historyFromRouteData = (data) => {
    const queries = (data && data.__queryState && data.__queryState.queries) || [];
    for (const query of queries) {
      const list = query && query.state && query.state.data && query.state.data.conversationPageHistoryList;
      if (list) return list;
    }
    return findKey(data, "conversationPageHistoryList");
  };
  const loadHistory = async () => {
    try {
      const response = await nativeFetch(HOME_PATH, { headers: HISTORY_HEADERS, credentials: "include" });
      if (!response.ok) throw new Error("answered " + response.status);
      const list = historyFromRouteData(await response.json());
      if (!list) throw new Error("no conversation list in the route data");
      reportHistoryList(list, false);
      return true;
    } catch (error) {
      post({ kind: "log", message: "history load failed: " + error });
      return false;
    }
  };
  const reportHistoryList = (list, partial) => {
    try {
      const chats = list && Array.isArray(list.chats) ? list.chats : null;
      if (!chats) return;
      post({
        kind: "history",
        partial: !!partial,
        chats: chats
          .filter((c) => c && c.conversationId && !c.isMessageless)
          .map((c) => ({
            id: String(c.conversationId),
            title: String(c.chatName || "Untitled chat"),
            updated: Number(c.updateTimeUtc || c.createTimeUtc || 0),
          })),
      });
    } catch (error) {
      post({ kind: "log", message: "history decode failed: " + error });
    }
  };
  // ---- Usage allowances ----------------------------------------------------------
  // The page asks UsageStatus for its allowances (daily quota, file uploads, ...).
  let lastUsageRequest = null;
  const reportUsage = (response) =>
    response
      .json()
      .then((data) => {
        if (data && data.meteringInformation) post({ kind: "usage", data });
        else post({ kind: "log", message: "usage: unexpected reply " + JSON.stringify(data).slice(0, 200) });
      })
      .catch((error) => post({ kind: "log", message: "usage: " + error }));
  const nativeFetch = window.fetch;
  window.fetch = async function (input, init) {
    const response = await nativeFetch.apply(this, arguments);
    try {
      // A string, a URL object or a Request.
      const url = input instanceof Request ? input.url : input ? String(input) : "";
      if (CAPTURE && url) {
        const method = (init && init.method) || (input instanceof Request ? input.method : "GET");
        // Bodies only for chat-looking requests: they may carry the message format.
        const body = init && typeof init.body === "string" && /chat|conversation|copilot|turn|message/i.test(url) ? init.body : undefined;
        capture(`request ${method} -> ${response.status}`, url, body);
      }
      if (url && /\/m365Copilot\/UsageStatus/i.test(url)) {
        // Keep the page's own request so it can be asked again after each turn.
        lastUsageRequest = {
          input: input instanceof Request ? input.clone() : url,
          init: init ? { ...init, signal: undefined } : undefined,
        };
        reportUsage(response.clone());
      }
      // The page's own route-data requests carry the list too.
      const accept = init && init.headers ? new Headers(init.headers).get("accept") : null;
      if (url && !url.includes("/_serverFn/") && accept === "application/json" && response.ok) {
        response
          .clone()
          .text()
          .then((text) => {
            if (!text.includes("conversationPageHistoryList")) return;
            const list = historyFromRouteData(JSON.parse(text));
            if (list) reportHistoryList(list, false);
          })
          .catch(() => {});
      }
      if (url && url.includes("/_serverFn/")) {
        response
          .clone()
          .text()
          .then((text) => {
            if (!text.includes("conversationPageHistoryList")) return;
            const body = init && typeof init.body === "string" ? init.body : null;
            const full = body !== null && isFullHistoryRequest(body);
            if (full) lastHistoryRequest = { url, init: { ...init, signal: undefined } };
            else post({ kind: "log", message: "filtered history refresh: " + (body ? body.length : 0) + " byte request" });
            reportHistory(text, !full);
          })
          .catch(() => {});
      }
    } catch (_) {}
    return response;
  };

  // ---- Transcript of an opened conversation --------------------------------
  // Converts the page's rendered reply HTML back to Markdown for the native view.
  // Copilot's highlighted code blocks are a virtualized editor: one <div> per
  // line, and only the visible lines exist. React holds the whole code, so read
  // it from there and fall back to the lines on screen.
  const codeBlockToMarkdown = (block) => {
    let code = null;
    const key = Object.keys(block).find((k) => k.startsWith("__reactFiber"));
    for (let fiber = key && block[key], depth = 0; fiber && depth < 8 && code === null; fiber = fiber.return, depth++) {
      const props = fiber.memoizedProps || {};
      for (const value of Object.values(props)) {
        if (value && typeof value === "object" && typeof value.originalCode === "string") {
          code = value.originalCode;
          break;
        }
      }
    }
    if (code === null) {
      code = [...block.querySelectorAll("[data-line-index]")]
        .map((line) => (line.getAttribute("data-line-empty") === "true" ? "" : line.textContent))
        .join("\n");
    }
    const label = block.querySelector('[data-testid="one-copilot-code-identity"] span');
    let lang = label ? label.textContent.trim().toLowerCase() : "";
    // Copilot's labels, spelled as code-fence names the highlighter knows.
    const FENCE_NAMES = {
      "plain text": "", text: "", shell: "bash", "shell script": "bash", sh: "bash",
      "c#": "cs", csharp: "cs", "c++": "cpp", "objective-c": "objc", "f#": "fs",
      "visual basic": "vb", vba: "vb", batch: "bat", dockerfile: "dockerfile",
    };
    if (lang in FENCE_NAMES) lang = FENCE_NAMES[lang];
    lang = lang.replace(/\s+/g, "-");
    const fence = code.includes("```") ? "````" : "```";
    return "\n\n" + fence + lang + "\n" + code.replace(/\n$/, "") + "\n" + fence + "\n\n";
  };

  // Pictures are reported by a short key; the page keeps the real address
  // (a data: URL can be megabytes long, a blob: URL only works in the page).
  const imageSources = new Map();
  const imageKeys = new Map();
  const imageKey = (src) => {
    if (!imageKeys.has(src)) {
      const key = "img-" + (imageKeys.size + 1);
      imageKeys.set(src, key);
      imageSources.set(key, src);
    }
    return imageKeys.get(src);
  };
  // Pictures in Copilot's part of a turn: ones it made or drew with code, not
  // the user's uploads, source icons or avatars.
  const replyImages = (turn) =>
    [...turn.querySelectorAll("img")]
      .filter((img) => {
        if (img.closest(".fai-UserMessage, [data-testid=foot-note-div], [data-testid=sources-button-testid]")) return false;
        if (img.closest(".fai-CopilotMessage__avatar")) return false;
        const src = img.currentSrc || img.src || "";
        if (!src || /favicon/i.test(src)) return false;
        return img.naturalWidth >= 48 || img.naturalHeight >= 48 || img.alt === "Generated image";
      })
      .map((img) => ({ src: imageKey(img.currentSrc || img.src), alt: img.alt || "" }));

  const toMarkdown = (root) => {
    const inline = (node, depth) => {
      let out = "";
      for (const child of node.childNodes) out += convert(child, depth);
      return out;
    };
    const convert = (node, depth) => {
      if (node.nodeType === Node.TEXT_NODE) return node.textContent;
      if (node.nodeType !== Node.ELEMENT_NODE) return "";
      const tag = node.tagName.toLowerCase();
      if (node.getAttribute("aria-hidden") === "true" || tag === "button" || tag === "svg") return "";
      // A code block is a hidden <span> holding the code, followed by the
      // highlighted block, which renders a while after the page loads (until
      // then the sibling is empty or missing). The span speaks for both.
      const isCodeSpan = (el) => el && el.tagName === "SPAN" && el.hidden && el.textContent.trim() !== "";
      if (isCodeSpan(node)) {
        const next = node.nextElementSibling;
        const block = next && next.querySelector(".scriptor-component-code-block");
        if (block) return codeBlockToMarkdown(block);
        if (next && next.textContent.trim()) return ""; // some other hidden copy
        const code = node.textContent;
        const fence = code.includes("```") ? "````" : "```";
        return "\n\n" + fence + "\n" + code.replace(/\n$/, "") + "\n" + fence + "\n\n";
      }
      if (isCodeSpan(node.previousElementSibling) && (node.querySelector(".scriptor-component-code-block") || !node.textContent.trim())) {
        return "";
      }
      // Other hidden copies. Only the attribute: while the page loads, whole
      // replies are briefly display:none.
      if (node.hidden) return "";
      if (node.classList.contains("scriptor-component-code-block")) return codeBlockToMarkdown(node);
      switch (tag) {
        case "h1": case "h2": case "h3": case "h4": case "h5": case "h6":
          return "\n\n" + "#".repeat(Number(tag[1])) + " " + inline(node, depth).trim() + "\n\n";
        case "p": return "\n\n" + inline(node, depth).trim() + "\n\n";
        case "br": return "\n";
        case "hr": return "\n\n---\n\n";
        case "strong": case "b": return "**" + inline(node, depth) + "**";
        case "em": case "i": return "*" + inline(node, depth) + "*";
        case "code":
          return node.closest("pre") ? node.textContent : "`" + node.textContent + "`";
        case "pre": {
          const code = node.querySelector("code");
          const lang = ((code && code.className) || "").match(/language-([\w+-]+)/);
          return "\n\n```" + (lang ? lang[1] : "") + "\n" + node.textContent.replace(/\n$/, "") + "\n```\n\n";
        }
        case "a": {
          const text = inline(node, depth).trim();
          const href = node.getAttribute("href");
          return href && /^https?:/.test(href) ? `[${text || href}](${href})` : text;
        }
        // A marker where the picture sits; the app draws it there (see replyImages).
        case "img": {
          const src = node.currentSrc || node.src || "";
          const big = node.naturalWidth >= 48 || node.naturalHeight >= 48;
          if (!src || /favicon/i.test(src) || !big) return "";
          return `\n\n[[copilot-image:${imageKey(src)}]]\n\n`;
        }
        case "blockquote":
          return "\n\n" + inline(node, depth).trim().split("\n").map((l) => "> " + l).join("\n") + "\n\n";
        case "ul": case "ol": {
          let index = 1;
          let out = "\n";
          for (const li of node.children) {
            if (li.tagName.toLowerCase() !== "li") continue;
            const bullet = tag === "ol" ? `${index++}. ` : "- ";
            let body = "";
            for (const child of li.childNodes) {
              const t = child.nodeType === Node.ELEMENT_NODE ? child.tagName.toLowerCase() : "";
              body += t === "ul" || t === "ol" ? convert(child, depth + 1) : convert(child, depth);
            }
            out += "  ".repeat(depth) + bullet + body.trim().replace(/\n{2,}/g, "\n") + "\n";
          }
          return out + "\n";
        }
        case "table": {
          const rows = [...node.querySelectorAll("tr")].map((tr) =>
            [...tr.children].map((cell) =>
              inline(cell, depth).trim().replace(/\|/g, "\\|").replace(/\n/g, " ")
            )
          );
          if (!rows.length) return "";
          const head = rows[0];
          const lines = ["| " + head.join(" | ") + " |", "|" + head.map(() => " --- ").join("|") + "|"];
          for (const row of rows.slice(1)) lines.push("| " + row.join(" | ") + " |");
          return "\n\n" + lines.join("\n") + "\n\n";
        }
        default: return inline(node, depth);
      }
    };
    return convert(root, 0).replace(/\n{3,}/g, "\n\n").trim();
  };
  const conversationIdFromPath = () => {
    const match = location.pathname.match(/\/chat\/conversation\/([0-9a-f-]{36})/i);
    return match ? match[1] : null;
  };
  const readTranscript = () => {
    const turns = [];
    for (const turn of document.querySelectorAll('[data-testid="m365-chat-llm-web-ui-chat-message"]')) {
      const user = turn.querySelector(".fai-UserMessage__message");
      if (user && user.innerText.trim()) turns.push({ role: "user", text: user.innerText.trim() });
      let answered = false;
      for (const reply of turn.querySelectorAll('[data-testid="markdown-reply"]')) {
        const text = toMarkdown(reply);
        if (text) {
          turns.push({ role: "assistant", text, images: [] });
          answered = true;
        }
      }
      const images = replyImages(turn);
      if (images.length) {
        if (answered) turns[turns.length - 1].images = images;
        else turns.push({ role: "assistant", text: "", images });
      }
    }
    return turns;
  };
  // ---- M365: reading the reply from the page ------------------------------------
  // Until M365's socket messages are known, the reply is read from the page as
  // Markdown and reported as it grows; it is done once Stop has gone and the text
  // has stopped changing. The app ignores this when the chat hub gave the answer.
  const lastReplyElement = () => {
    const replies = document.querySelectorAll('[data-testid="markdown-reply"]');
    if (replies.length) return replies[replies.length - 1];
    const containers = [...document.querySelectorAll('[id^="chatMessageContainer"]')].filter((el) =>
      /copilot said:/i.test(el.innerText || "")
    );
    return containers.length ? containers[containers.length - 1] : null;
  };
  const replyMarkdown = (el) => {
    let text = toMarkdown(el);
    const said = text.search(/copilot said:/i);
    if (said >= 0) text = text.slice(said + "Copilot said:".length);
    return text.trim();
  };
  let domWatch = 0;
  const watchDomReply = async (before) => {
    const watch = ++domWatch;
    const start = Date.now();
    let last = "";
    let changedAt = 0;
    await sleep(1000);
    while (watch === domWatch && Date.now() - start < 600000) {
      const el = lastReplyElement();
      const text = el ? replyMarkdown(el) : "";
      const fresh = text && !(el === before.el && text === before.text);
      if (fresh && text !== last) {
        last = text;
        changedAt = Date.now();
        post({ kind: "dom_reply", text, done: false });
      } else if (fresh && !stopButton() && Date.now() - changedAt > 2500) {
        post({ kind: "dom_reply", text, done: true });
        return;
      }
      await sleep(500);
    }
    if (watch === domWatch) {
      post({ kind: "dom_reply", text: last, done: true, error: last ? null : "No reply appeared on the M365 page within 10 minutes" });
    }
  };
  // Once a conversation page has loaded, wait for its messages to stop changing, then report.
  const reportTranscriptWhenStable = async () => {
    const id = conversationIdFromPath();
    if (!id) return;
    let previous = "";
    let stableFor = 0;
    let loadedOlder = false;
    const start = Date.now();
    const turnCount = () => document.querySelectorAll('[data-testid="m365-chat-llm-web-ui-chat-message"]').length;
    // Long conversations open on their latest turns; older ones load as the
    // first is scrolled into view. Keep going until no more arrive.
    const loadOlder = async () => {
      for (let i = 0; i < 40 && conversationIdFromPath() === id; i++) {
        const first = document.querySelector('[data-testid="m365-chat-llm-web-ui-chat-message"]');
        if (!first) return;
        const count = turnCount();
        first.scrollIntoView({ block: "start" });
        // Older turns load only once the list is right at its top.
        let box = first.parentElement;
        while (box && !(box.scrollHeight > box.clientHeight + 10 && /(auto|scroll)/.test(getComputedStyle(box).overflowY))) {
          box = box.parentElement;
        }
        if (box) {
          box.scrollTop = 0;
          box.scrollBy(0, -5000);
          box.dispatchEvent(new Event("scroll"));
          // The page listens for the wheel to ask for more.
          box.dispatchEvent(new WheelEvent("wheel", { deltaY: -2000, bubbles: true, cancelable: true }));
        }
        if (!(await waitFor(() => turnCount() > count, 3000))) {
          post({ kind: "log", message: `no older turns (${count} loaded)` });
          return;
        }
        post({ kind: "log", message: `loaded older turns: ${count} -> ${turnCount()}` });
      }
    };
    while (Date.now() - start < 60000 && conversationIdFromPath() === id) {
      if (!loadedOlder && turnCount() > 0) {
        loadedOlder = true;
        await loadOlder();
      }
      const signature = JSON.stringify(readTranscript());
      if (signature !== "[]" && signature === previous) {
        stableFor += 300;
        if (stableFor >= 900) break;
      } else {
        stableFor = 0;
        previous = signature;
      }
      await sleep(300);
    }
    post({ kind: "transcript", conversationId: id, turns: previous ? JSON.parse(previous) : [] });
  };
  const OPEN_KEY = "__copilotBridgeOpen";
  if (sessionStorage.getItem(OPEN_KEY) && sessionStorage.getItem(OPEN_KEY) === conversationIdFromPath()) {
    sessionStorage.removeItem(OPEN_KEY);
    setTimeout(reportTranscriptWhenStable, 500);
  }

  // Report which conversation the page is on whenever the address changes.
  let lastPathConversation;
  setInterval(() => {
    const id = conversationIdFromPath();
    if (id !== lastPathConversation) {
      lastPathConversation = id;
      post({ kind: "conversation", conversationId: id });
    }
  }, 500);

  // ---- Silent sign-in ----------------------------------------------------------
  // copilot.com's own session cookie only lives as long as the browser process,
  // while the Microsoft account sign-in is remembered. So when the page comes up
  // signed out, press its own "Sign in" button: the account sign-in completes
  // without any input. (At most once a minute, so a real problem can't loop.)
  const SIGN_IN_KEY = "__copilotBridgeSignIn";
  let signedOutSince = null;
  setInterval(() => {
    if (!lastSignedOut || composer()) {
      signedOutSince = null;
      return;
    }
    signedOutSince = signedOutSince || Date.now();
    if (Date.now() - signedOutSince < 2500) return;
    const last = Number(localStorage.getItem(SIGN_IN_KEY) || 0);
    if (Date.now() - last < 60000) return;
    const button = [...document.querySelectorAll("a,button")].find((el) =>
      /^\s*sign in\s*$/i.test(el.innerText || el.getAttribute("aria-label") || "")
    );
    if (!button) return;
    localStorage.setItem(SIGN_IN_KEY, String(Date.now()));
    post({ kind: "log", message: "signed out: pressing Sign in" });
    button.click();
  }, 1000);

  // ---- Attachments -----------------------------------------------------------
  // Files go through the page's own upload control, so Copilot uploads them as usual.
  const fileInput = () => document.getElementById("upload-file-button");
  const toFile = ({ name, mime, data }) => {
    const bytes = Uint8Array.from(atob(data), (c) => c.charCodeAt(0));
    return new File([bytes], name, { type: mime || "application/octet-stream" });
  };
  const attach = async (files) => {
    const input = await waitFor(fileInput, 10000);
    if (!input) throw new Error("Copilot's file upload control was not found");
    const transfer = new DataTransfer();
    for (const file of files) transfer.items.add(toFile(file));
    input.files = transfer.files;
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const uploadsBusy = () =>
    !!document.querySelector('[role="progressbar"], [class*="ttachment" i] [aria-busy="true"]');
  // Copilot can turn uploads off (signed out, plan limits, some chat modes): the
  // input goes away or the "Add attachments" button is disabled.
  const uploadAvailable = () => {
    const input = fileInput();
    if (!input || input.disabled) return false;
    const button = [...document.querySelectorAll("button")].find((b) =>
      /add attachments|upload/i.test(b.getAttribute("aria-label") || "")
    );
    return !(button && (button.disabled || button.getAttribute("aria-disabled") === "true"));
  };
  // The composer's character limit, read from its React props (128,000 today).
  const composerLimit = () => {
    const el = composer();
    const key = el && Object.keys(el).find((k) => k.startsWith("__reactFiber$"));
    for (let fiber = key ? el[key] : null, depth = 0; fiber && depth < 60; fiber = fiber.return, depth++) {
      const limit = fiber.memoizedProps && fiber.memoizedProps.maxLength;
      if (typeof limit === "number" && limit > 1000) return limit;
    }
    return 128000;
  };
  // The message with documents pasted in after it, as Markdown, cut to fit the
  // composer's limit. Returns the text and notes for the user.
  const withDocuments = (text, docs, limit) => {
    const notes = [];
    const head = (doc) => `\n\n--- Start of document: ${doc.name} ---\n`;
    const tail = (doc) => `\n--- End of document: ${doc.name} ---`;
    const cutNote = (doc, kept) =>
      `\n\n[The rest of ${doc.name} was left out: it has ${doc.text.length.toLocaleString()} characters and only ${kept.toLocaleString()} fit in one message.]`;
    // Keep a margin: the editor counts line breaks its own way.
    let budget = Math.floor(limit * 0.97) - text.length;
    for (const doc of docs) budget -= head(doc).length + tail(doc).length + 200;
    if (budget < docs.length * 500) {
      throw new Error("The message is too long to add the documents to it");
    }
    // Share the room fairly: short documents keep all of theirs and the rest is
    // split between the long ones.
    const allowance = new Map();
    let left = budget;
    const pending = [...docs].sort((a, b) => a.text.length - b.text.length);
    while (pending.length) {
      const share = Math.floor(left / pending.length);
      const doc = pending.shift();
      const take = Math.min(doc.text.length, share);
      allowance.set(doc, take);
      left -= take;
    }
    let out = text;
    for (const doc of docs) {
      const keep = allowance.get(doc);
      let body = doc.text;
      if (keep < body.length) {
        // Cut at a line break so a table row or bullet isn't split.
        const at = body.lastIndexOf("\n", keep);
        body = body.slice(0, at > keep * 0.8 ? at : keep) + cutNote(doc, keep);
        notes.push(
          `${doc.name} was too long for one message: about ${Math.round((100 * keep) / doc.text.length)}% of it was included.`
        );
      }
      out += head(doc) + body + tail(doc);
    }
    return { text: out.trim(), notes };
  };

  // ---- Rename / delete (nav pane actions) -------------------------------------
  // The page sends these as {data: {action, ...fields, state}} to the same server
  // function as RefreshNavPane. We reuse the captured RefreshNavPane request and
  // keep its "state" node (account info the server needs), swapping in our fields.
  const encodeValue = (value, nextId) => {
    if (value === null || value === undefined) return { t: 2, s: value === null ? 0 : 1 };
    if (value === true) return { t: 2, s: 2 };
    if (value === false) return { t: 2, s: 3 };
    if (typeof value === "number") return { t: 0, s: value };
    if (typeof value === "string") return { t: 1, s: serializeString(value) };
    if (Array.isArray(value)) return { t: 9, i: nextId(), a: value.map((v) => encodeValue(v, nextId)), o: 0 };
    const keys = Object.keys(value);
    return { t: 10, i: nextId(), p: { k: keys, v: keys.map((k) => encodeValue(value[k], nextId)) }, o: 0 };
  };
  const maxNodeId = (node) => {
    if (!node || typeof node !== "object") return -1;
    let max = typeof node.i === "number" ? node.i : -1;
    for (const child of Array.isArray(node) ? node : Object.values(node)) max = Math.max(max, maxNodeId(child));
    return max;
  };
  const navAction = async (action, fields) => {
    if (!lastHistoryRequest) throw new Error("Copilot's conversation list hasn't loaded yet");
    const envelope = JSON.parse(lastHistoryRequest.init.body);
    const outer = envelope.t;
    const dataIndex = outer.p.k.indexOf("data");
    const original = outer.p.v[dataIndex];
    const stateIndex = original.p.k.indexOf("state");
    if (stateIndex < 0) throw new Error("unexpected nav request shape");
    const state = JSON.parse(JSON.stringify(original.p.v[stateIndex]));
    for (const key of ["conversationPageHistoryList", "chatLandingPageHistoryList", "chatLandingPageFilteredHistoryList"]) {
      if (!state.p.k.includes(key)) {
        state.p.k.push(key);
        state.p.v.push({ t: 2, s: 0 });
      }
    }
    let next = maxNodeId(envelope) + 1;
    const nextId = () => next++;
    const keys = ["action", ...Object.keys(fields), "state"];
    const values = [encodeValue(action, nextId), ...Object.keys(fields).map((k) => encodeValue(fields[k], nextId)), state];
    const data = { t: 10, i: nextId(), p: { k: keys, v: values }, o: 0 };
    const v = outer.p.v.slice();
    v[dataIndex] = data;
    const body = JSON.stringify({ ...envelope, t: { ...outer, p: { k: outer.p.k, v } } });
    const response = await nativeFetch(lastHistoryRequest.url, { ...lastHistoryRequest.init, body });
    const text = await response.text();
    if (!response.ok) throw new Error("Copilot answered " + response.status);
    // Replies are a bare seroval node; requests wrap theirs as {t, f, m}.
    const parsed = JSON.parse(text);
    const decoded = decodeSeroval(parsed && typeof parsed.t === "object" ? parsed.t : parsed);
    if (text.includes("conversationPageHistoryList")) reportHistory(text);
    return { decoded, text };
  };
  const navError = (decoded) => {
    const error = findKey(decoded, "error") || findKey(decoded, "errorMessage");
    if (!error) return null;
    return typeof error === "string" ? error : JSON.stringify(error).slice(0, 300);
  };

  window.__copilotBridge = {
    async send(id, text, files, options) {
      files = files || [];
      options = options || {};
      let hasFiles = files.length > 0;
      try {
        if (options && options.newChat && conversationIdFromPath()) {
          // Start a fresh conversation and give the page a moment to switch to it.
          // (Already on a fresh page: nothing to do. Reloading here would lose the send.)
          const before = location.pathname;
          if (!newChatButton()) throw new Error("Copilot's New chat button not found");
          newChatButton().click();
          await waitFor(() => location.pathname !== before || !conversationIdFromPath(), 3000);
          await sleep(500);
        }
        const box = await waitFor(composer, 15000);
        if (!box) throw new Error("Copilot composer not found (are you signed in?)");
        if (options.mode) await setMode(options.mode);
        if (hasFiles) {
          // Documents go in as text when asked to, or when Copilot won't take uploads.
          const canUpload = uploadAvailable();
          const asText = files.filter((f) => typeof f.text === "string" && (options.filesAsText || !canUpload));
          const upload = files.filter((f) => !asText.includes(f));
          if (upload.length && !canUpload) {
            throw new Error(
              "Copilot's upload is unavailable right now, and " +
                upload.map((f) => f.name).join(", ") +
                " can't be pasted as text"
            );
          }
          if (asText.length && options.splitIfTooLong) {
            // Too long for one message: let the app send it in parts instead.
            const limit = composerLimit();
            const needed = text.length + asText.reduce((n, f) => n + f.text.length + f.name.length * 2 + 80, 0);
            if (needed > limit * 0.97) {
              post({ kind: "log", message: `documents need ${needed} characters, more than ${limit}; asking the app to split them` });
              post({ kind: "send_result", id, ok: false, tooLong: true, limit, error: "too long for one message" });
              return;
            }
          }
          if (asText.length) {
            const fitted = withDocuments(text, asText, composerLimit());
            text = fitted.text;
            post({
              kind: "log",
              message: `pasting ${asText.map((f) => f.name).join(", ")} as text (${canUpload ? "setting" : "upload unavailable"}); message is ${text.length} characters`,
            });
            if (!canUpload) post({ kind: "notice", message: "Copilot's upload is unavailable, so documents were pasted into the message as text." });
            for (const note of fitted.notes) post({ kind: "notice", message: note });
          }
          files = upload;
          hasFiles = files.length > 0;
        }
        if (hasFiles) {
          await attach(files);
          // Give the page a moment to start uploading, then wait for it to finish.
          await sleep(800);
          if (!(await waitFor(() => !uploadsBusy(), 120000))) {
            throw new Error("Attachment upload timed out");
          }
        }
        // Insert as a user would so Lexical updates its own state. A freshly
        // loaded page may not have wired up its editor yet and drop the text,
        // so check it landed and type it again if not.
        const enabled = () => {
          const b = sendButton();
          return b && !b.disabled && b.getAttribute("aria-disabled") !== "true" && !uploadsBusy()
            ? b
            : null;
        };
        // Compare ignoring whitespace: the editor renders line breaks its own way.
        const squash = (s) => String(s).replace(/[\u200b-\u200d\ufeff]/g, "").replace(/\s+/g, "");
        const boxText = () => {
          const el = composer();
          return el ? el.innerText : "";
        };
        // The editor rewrites some of what it is given (links, joined paragraphs,
        // markdown), so only ask that most of the text is there. A freshly loaded
        // editor that dropped it leaves the box empty.
        const wanted = squash(text);
        const typed = () => {
          const got = squash(boxText());
          // Too much means stale or doubled text: replace it.
          return got.length >= wanted.length * 0.8 && got.length <= wanted.length * 1.2 + 20;
        };
        const fill = async (el) => {
          el.focus();
          // Replace whatever is in the box (selecting just its contents).
          const range = document.createRange();
          range.selectNodeContents(el);
          const selection = window.getSelection();
          selection.removeAllRanges();
          selection.addRange(range);
          // Paste keeps line breaks (insertText flattens them into spaces).
          const data = new DataTransfer();
          data.setData("text/plain", text);
          const paste = new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true });
          el.dispatchEvent(paste);
          // The editor applies a paste a moment later: wait for it before falling
          // back, or the text ends up in the box twice.
          const pasted = paste.defaultPrevented && (await waitFor(() => squash(boxText()).length > 0, 1500));
          if (!pasted) {
            // The editor didn't take the paste: type it instead.
            range.selectNodeContents(el);
            selection.removeAllRanges();
            selection.addRange(range);
            document.execCommand("insertText", false, text);
          }
        };
        let button = null;
        const deadline = Date.now() + (hasFiles ? 60000 : 15000);
        for (let attempt = 0; !button && Date.now() < deadline; attempt++) {
          const el = composer() || box;
          if (attempt === 0 || !typed()) {
            if (attempt > 0) {
              const got = squash(boxText()).length;
              post({ kind: "log", message: `composer has ${got} of ${wanted.length} characters; typing it again` });
            }
            await fill(el);
          }
          button = await waitFor(() => (typed() ? enabled() : null), 2000);
        }
        if (!button) {
          throw new Error(
            hasFiles
              ? "Copilot didn't accept the attachment (open the web page to see why; free plans have a daily file limit). " +
                  "To send documents as text instead, tick \"Paste documents into the message as text\" in Settings."
              : "Send button did not become enabled"
          );
        }
        // Press Send and check it went (the box empties or the page moves to the
        // conversation); a page that is still settling can ignore the first click.
        const pathBefore = location.pathname;
        const replyBefore = { el: lastReplyElement(), text: "" };
        if (replyBefore.el) replyBefore.text = replyMarkdown(replyBefore.el);
        hubMessages = 0;
        const sent = () => squash(boxText()) === "" || location.pathname !== pathBefore;
        let ok = false;
        const pressEnter = () => {
          const el = composer();
          if (!el) return;
          el.focus();
          const init = { key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true };
          el.dispatchEvent(new KeyboardEvent("keydown", init));
          el.dispatchEvent(new KeyboardEvent("keyup", init));
        };
        // Click Send; if that doesn't take, press Enter in the box, and so on.
        for (let attempt = 0; attempt < 6 && !ok; attempt++) {
          if (attempt % 2 === 0) {
            if (attempt > 0) post({ kind: "log", message: "Send didn't take; clicking it again" });
            (enabled() || button).click();
          } else {
            post({ kind: "log", message: "Send didn't take; pressing Enter" });
            pressEnter();
          }
          ok = !!(await waitFor(sent, 3000));
        }
        if (!ok) throw new Error("Copilot didn't send the message (Send was pressed but nothing happened)");
        post({ kind: "send_result", id, ok: true, chars: text.length });
        if (SITE === "m365") watchDomReply(replyBefore);
      } catch (error) {
        post({ kind: "send_result", id, ok: false, error: String((error && error.message) || error) });
      }
    },

    newChat() {
      const button = newChatButton();
      domWatch++;
      if (button) button.click();
      else location.assign(HOME_PATH);
    },

    openConversation(id) {
      if (conversationIdFromPath() === id) {
        reportTranscriptWhenStable();
        return;
      }
      sessionStorage.setItem(OPEN_KEY, id);
      location.assign("/chat/conversation/" + encodeURIComponent(id));
    },

    async renameConversation(id, conversationId, newName) {
      try {
        const { decoded, text } = await navAction("RenameConversation", {
          conversationId,
          newName,
          traceId: crypto.randomUUID(),
        });
        const error = navError(decoded);
        if (error) throw new Error(error);
        const title = findKey(decoded, "chatName");
        if (typeof title !== "string") post({ kind: "log", message: "rename: no chatName in reply: " + text.slice(0, 300) });
        post({ kind: "nav_result", id, ok: true, title: typeof title === "string" ? title : newName });
      } catch (error) {
        post({ kind: "nav_result", id, ok: false, error: String((error && error.message) || error) });
      }
    },

    async deleteConversation(id, conversationId) {
      try {
        const { decoded, text } = await navAction("DeleteConversation", {
          conversationId,
          conversationHistoryFilter: null,
        });
        const error = navError(decoded);
        if (error) throw new Error(error);
        const deleted = findKey(decoded, "conversationIdsDeleted");
        if (Array.isArray(deleted) && !deleted.includes(conversationId)) {
          throw new Error("Copilot did not delete the conversation");
        }
        if (!Array.isArray(deleted)) post({ kind: "log", message: "delete: no id list in reply: " + text.slice(0, 300) });
        post({ kind: "nav_result", id, ok: true });
      } catch (error) {
        post({ kind: "nav_result", id, ok: false, error: String((error && error.message) || error) });
      }
    },

    // Press "Try Again" on the latest reply. In this page it opens a small menu
    // (try again, or with another mode); pick the plain retry.
    async regenerate() {
      try {
        const buttons = [...document.querySelectorAll("button")].filter((b) =>
          /^(try again|regenerate)/i.test(b.getAttribute("aria-label") || "")
        );
        const button = buttons[buttons.length - 1];
        if (!button) throw new Error("Copilot's Try Again button isn't showing for this reply");
        if (button.disabled || button.getAttribute("aria-disabled") === "true") {
          throw new Error("Copilot won't try this reply again");
        }
        button.click();
        if (button.getAttribute("aria-haspopup") === "menu") {
          const items = await waitFor(() => {
            const found = [...document.querySelectorAll("[role=menuitem], [role=menuitemradio]")];
            return found.length ? found : null;
          }, 3000);
          if (!items) throw new Error("Try Again's menu didn't open");
          const item =
            items.find((e) => /^(try again|regenerate)\b/i.test((e.innerText || "").trim())) ||
            items.find((e) => /\bauto\b/i.test(e.innerText || "")) ||
            items[0];
          post({ kind: "log", message: "try again: " + items.map((e) => (e.innerText || "").trim().replace(/\s+/g, " ")).join(" | ") + " -> " + (item.innerText || "").trim() });
          if (item.getAttribute("aria-disabled") === "true") throw new Error("Try Again isn't available right now");
          item.click();
        }
        post({ kind: "regenerate_result", ok: true });
      } catch (error) {
        closeMenus();
        post({ kind: "regenerate_result", ok: false, error: String((error && error.message) || error) });
      }
    },

    // After a reply, pictures can take a while to arrive; report each one found
    // in the latest turn for up to a minute.
    async watchReplyImages() {
      const seen = new Set();
      const start = Date.now();
      while (Date.now() - start < 60000) {
        const turns = document.querySelectorAll('[data-testid="m365-chat-llm-web-ui-chat-message"]');
        const last = turns[turns.length - 1];
        if (last) {
          const fresh = replyImages(last).filter((i) => !seen.has(i.src));
          for (const image of fresh) seen.add(image.src);
          if (fresh.length) post({ kind: "reply_images", images: fresh });
        }
        await sleep(1500);
      }
    },

    // Read a picture's bytes in the page (blob: URLs and signed images only work here).
    async loadImage(key) {
      const src = imageSources.get(key) || key;
      try {
        const response = await nativeFetch(src);
        if (!response.ok) throw new Error("answered " + response.status);
        const blob = await response.blob();
        const dataUrl = await new Promise((resolve, reject) => {
          const reader = new FileReader();
          reader.onload = () => resolve(reader.result);
          reader.onerror = () => reject(reader.error);
          reader.readAsDataURL(blob);
        });
        const comma = dataUrl.indexOf(",");
        let mime = blob.type || dataUrl.slice(5, dataUrl.indexOf(";"));
        // Some pictures come as octet-stream: sniff the common formats.
        if (!/^image\//.test(mime)) {
          const head = atob(dataUrl.slice(comma + 1, comma + 25));
          mime = head.startsWith("\x89PNG") ? "image/png"
            : head.startsWith("\xff\xd8") ? "image/jpeg"
            : head.startsWith("GIF8") ? "image/gif"
            : head.startsWith("RIFF") && head.slice(8, 12) === "WEBP" ? "image/webp"
            : mime;
        }
        post({ kind: "image_data", src: key, mime, data: dataUrl.slice(comma + 1) });
      } catch (error) {
        post({ kind: "image_data", src: key, error: String((error && error.message) || error) });
      }
    },

    // For inspection: what a transcript read would report right now.
    readTranscript() {
      return readTranscript();
    },

    async stop() {
      // The button appears a moment after sending; give it a little time.
      const button = await waitFor(stopButton, 3000);
      if (!button) {
        post({ kind: "stopped", ok: false, error: "Copilot's Stop generating button isn't showing" });
        return;
      }
      button.click();
      const gone = await waitFor(() => !stopButton(), 5000);
      domWatch++;
      post({ kind: "stopped", ok: true, error: gone ? null : "Stop was pressed but Copilot is still answering" });
    },
    async refreshUsage() {
      if (!lastUsageRequest) {
        post({ kind: "log", message: "usage: no request captured yet" });
        return;
      }
      try {
        const { input, init } = lastUsageRequest;
        const response = await nativeFetch(typeof input === "string" ? input : input.clone(), init);
        if (!response.ok) {
          // The page's sign-in has moved on; it asks again itself on its next load.
          post({ kind: "log", message: "usage refresh answered " + response.status });
          return;
        }
        reportUsage(response);
      } catch (error) {
        post({ kind: "log", message: "usage refresh failed: " + error });
      }
    },
    async refreshHistory() {
      if (!lastHistoryRequest) {
        // Current Copilot: ask for the route data that holds the list.
        await loadHistory();
        return;
      }
      try {
        const response = await nativeFetch(lastHistoryRequest.url, lastHistoryRequest.init);
        reportHistory(await response.text());
      } catch (error) {
        post({ kind: "log", message: "history refresh failed: " + error });
      }
    },
  };

  post({ kind: "bridge_loaded", url: location.origin + location.pathname });

  // With capture on, note which of the page parts the bridge relies on it found.
  // Only labels of controls around the composer are kept, not conversation text.
  if (CAPTURE) {
    setTimeout(() => {
      const box = composer();
      let area = box;
      for (let i = 0; area && i < 6; i++) area = area.parentElement;
      const labels = area
        ? [...area.querySelectorAll("button,[role=button]")]
            .map((b) => (b.getAttribute("aria-label") || b.getAttribute("data-testid") || "").slice(0, 60))
            .filter(Boolean)
        : [];
      capture("page parts", location.origin + location.pathname, JSON.stringify({
        composer: box ? `${box.tagName.toLowerCase()}#${box.id || ""} role=${box.getAttribute("role")} lexical=${box.getAttribute("data-lexical-editor")}` : null,
        sendButton: !!sendButton(),
        newChatButton: newChatButton() ? (newChatButton().getAttribute("aria-label") || newChatButton().innerText || "").trim().slice(0, 40) : null,
        modePicker: currentMode(),
        chatMessageTestIds: document.querySelectorAll('[data-testid="m365-chat-llm-web-ui-chat-message"]').length,
        markdownReplies: document.querySelectorAll('[data-testid="markdown-reply"]').length,
        chatMessageContainers: document.querySelectorAll('[id^="chatMessageContainer"]').length,
        uploadInput: !!fileInput(),
        controlsNearComposer: labels,
      }));
    }, 8000);
  }
})();
