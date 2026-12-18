// hoster's terminal page script (ADR-0076 §9, ADR-0060): hoster's own script, no build step,
// loaded only on the terminal page, after the vendored xterm.js and its fit and WebGL addons
// (globals `Terminal`, `FitAddon` and `WebglAddon`).
//
// The page's form is disabled in the markup; this script enables it. Open POSTs the form with
// `fetch` and the session's CSRF token, gets a single-use ticket and opens the WebSocket it
// names. The socket's first frame is the terminal's size (hoster creates the exec with it), then
// binary frames carry keys and output and text frames carry control messages: `resize` from
// here, `exit`, `closed` and `warning` from hoster (architecture §14 "Frames"). After the
// session ends the page says why and Open becomes Reopen, which asks for a fresh ticket.
//
// Renderer: xterm's WebGL addon, loaded before `open()` where the browser has WebGL2; the DOM
// renderer without it and after a WebGL context loss. xterm would fall back silently, so the
// check is done here. The terminal page alone allows inline styles, which xterm's injected
// `<style>` elements and its DOM renderer need (ADR-0076 §9).
//
// Theme: the Catppuccin custom properties of hoster.css (Mocha or Latte), with the 16 ANSI
// colours from its `--ansi-*` properties, set again when the colour scheme changes.
//
// CSP (ADR-0054): no inline scripts, no eval, no style= attributes, no markup parsed from text
// (a test in src/web/assets.rs checks this).
//
// The pure parts are exported for `node --test assets/` (terminal.test.mjs); the DOM wiring at
// the bottom runs only where a `document` exists.

/** The terminal's font size, in CSS pixels. */
export const FONT_SIZE = 14;

/** The eight ANSI colour names, in palette order; `--ansi-0` … `--ansi-15` hold them. */
export const ANSI = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];

/** The first frame and every later size change: `{"resize":{"cols":c,"rows":r}}`. */
export function encodeResize(cols, rows) {
  return JSON.stringify({ resize: { cols, rows } });
}

/**
 * A control message from hoster as `{kind, …}`: `exit` with `code`, `closed` with `reason`,
 * `warning` with `text`, or `unknown` for anything else (never throws).
 */
export function decodeControl(text) {
  let message;
  try {
    message = JSON.parse(text);
  } catch {
    return { kind: "unknown" };
  }
  if (message === null || typeof message !== "object") return { kind: "unknown" };
  if (Number.isInteger(message.exit)) return { kind: "exit", code: message.exit };
  if (typeof message.closed === "string") return { kind: "closed", reason: message.closed };
  if (typeof message.warning === "string") return { kind: "warning", text: message.warning };
  return { kind: "unknown" };
}

/** `text` as a sentence: capitalised, with one full stop. */
function sentence(text) {
  const trimmed = text.trim().replace(/\.$/, "");
  return trimmed.charAt(0).toUpperCase() + trimmed.slice(1) + ".";
}

/**
 * What the page says when the socket has closed: `ending` is the `exit` or `closed` message
 * hoster sent before it (or null), `code` the close code, `opened` whether the socket ever
 * opened and `byUser` whether End session closed it. Returns `{text, kind}`, where `kind` is
 * `info` or `error`.
 */
export function endMessage({ ending = null, code = 1006, opened = true, byUser = false } = {}) {
  if (ending?.kind === "exit") {
    return {
      text: `The command exited with code ${ending.code}.`,
      kind: ending.code === 0 ? "info" : "error",
    };
  }
  if (ending?.kind === "closed") {
    const kind = ending.reason.startsWith("error") ? "error" : "info";
    return { text: `The session ended: ${sentence(ending.reason)}`, kind };
  }
  if (byUser) return { text: "You ended the session.", kind: "info" };
  if (!opened) {
    return { text: "The terminal could not connect. Open it again for a fresh ticket.", kind: "error" };
  }
  if (code === 1001) return { text: "hoster is stopping, so the session ended.", kind: "error" };
  return { text: "The connection was lost, so the session ended.", kind: "error" };
}

/**
 * The open's answer: `{ok: true, ticket, socket, container, generation}`, or `{ok: false,
 * message, sessions}` with `sessions` the link to the open sessions when the cap was reached.
 * `body` is the answer's text, JSON when hoster wrote it.
 */
export function openReply(status, body) {
  let reply = null;
  try {
    reply = JSON.parse(body);
  } catch {
    // A refusal from the guard (CSRF, a lost login) is plain text.
  }
  if (status >= 200 && status < 300 && typeof reply?.socket === "string") {
    return {
      ok: true,
      ticket: reply.ticket,
      socket: reply.socket,
      container: String(reply.container ?? ""),
      generation: reply.generation,
    };
  }
  const message =
    typeof reply?.error === "string"
      ? reply.error
      : status === 403
        ? "hoster refused the request: sign in again and reload the page."
        : `hoster answered ${status}.`;
  return { ok: false, message, sessions: typeof reply?.sessions === "string" ? reply.sessions : null };
}

/** The socket's URL for its `path`, on the page's own origin (`connect-src 'self'`). */
export function socketUrl(path, location) {
  // TLS pages get `wss:`, plain ones (the loopback dev listener) `ws:`.
  const scheme = location.protocol.endsWith("s:") ? "wss:" : "ws:";
  return `${scheme}//${location.host}${path}`;
}

/** The CSRF token from the body's `hx-headers:inherited` JSON, or "" without one. */
export function csrfToken(headers) {
  try {
    return JSON.parse(headers)["X-CSRF-Token"] ?? "";
  } catch {
    return "";
  }
}

/** How long a session has been open, as hoster's events write it: `45s`, `12m 04s`, `1h 02m`. */
export function formatElapsed(ms) {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(seconds / 3600);
  const m = Math.floor((seconds % 3600) / 60);
  const s = seconds % 60;
  const pad = (n) => String(n).padStart(2, "0");
  if (h > 0) return `${h}h ${pad(m)}m`;
  if (m > 0) return `${m}m ${pad(s)}s`;
  return `${s}s`;
}

/** `#rrggbb` with `alpha` (0 to 1) as `#rrggbbaa`; any other colour is returned as it is. */
export function withAlpha(colour, alpha) {
  if (!/^#[0-9a-fA-F]{6}$/.test(colour)) return colour;
  const byte = Math.round(Math.min(1, Math.max(0, alpha)) * 255);
  return colour + byte.toString(16).padStart(2, "0");
}

/**
 * xterm's theme from hoster.css: `read(name)` gives a custom property's value. Background and
 * text are the log panels' (`--inset`, `--text`), the cursor is the accent, and the 16 ANSI
 * colours are `--ansi-0` … `--ansi-15`.
 */
export function themeFrom(read) {
  const theme = {
    background: read("--inset"),
    foreground: read("--text"),
    cursor: read("--accent"),
    cursorAccent: read("--inset"),
    selectionBackground: read("--term-selection"),
    scrollbarSliderBackground: withAlpha(read("--muted"), 0.35),
    scrollbarSliderHoverBackground: withAlpha(read("--muted"), 0.55),
    scrollbarSliderActiveBackground: withAlpha(read("--muted"), 0.7),
  };
  ANSI.forEach((name, i) => {
    theme[name] = read(`--ansi-${i}`);
    theme[`bright${name[0].toUpperCase()}${name.slice(1)}`] = read(`--ansi-${i + 8}`);
  });
  return theme;
}

/** Whether `doc`'s browser can make a WebGL2 context; the probe's context is let go again. */
export function hasWebgl2(doc) {
  try {
    const gl = doc.createElement("canvas").getContext("webgl2");
    if (!gl) return false;
    gl.getExtension("WEBGL_lose_context")?.loseContext();
    return true;
  } catch {
    return false;
  }
}

// ---- The page ----------------------------------------------------------------------------------

/** The page's elements, by their `data-terminal-*` hooks. */
function elements(root) {
  const field = (name) => root.querySelector(`[data-terminal-field="${name}"]`);
  return {
    form: root.querySelector("[data-terminal-form]"),
    fields: root.querySelector("[data-terminal-form] fieldset"),
    message: root.querySelector("[data-terminal-message]"),
    screen: root.querySelector("[data-terminal-screen]"),
    status: root.querySelector("[data-terminal-status]"),
    open: root.querySelector("[data-terminal-open]"),
    end: root.querySelector("[data-terminal-end]"),
    container: field("container"),
    generation: field("generation"),
    user: field("user"),
    command: field("command"),
    elapsed: field("elapsed"),
  };
}

/** The value of the custom property `name` on the page. */
function readProperty(name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

/** One terminal page: its form, its xterm instance and at most one session at a time. */
class TerminalPage {
  constructor(root) {
    this.root = root;
    this.el = elements(root);
    this.term = null;
    this.fit = null;
    this.socket = null;
    this.timer = null;
    this.encoder = new TextEncoder();
  }

  /** Enables the form, unless the service has no running generation (the page says so). */
  start() {
    const { form, fields } = this.el;
    if (typeof globalThis.Terminal !== "function" || typeof globalThis.FitAddon !== "object") {
      this.say("The terminal's scripts did not load. Reload the page.", "error");
      return;
    }
    if (form.elements.generation.options.length === 0) return;
    fields.disabled = false;
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      this.open();
    });
    this.el.end.addEventListener("click", () => this.endSession());
  }

  /**
   * Locks the form's fields and Open while a session opens or runs, and unlocks them after.
   * End session stays usable: it is not locked, and the fieldset itself stays enabled.
   */
  lock(locked) {
    for (const control of this.el.form.elements) {
      if (control !== this.el.end && control !== this.el.fields) control.disabled = locked;
    }
  }

  /** Says `text` in the message line, as `kind` (`info`, `warning` or `error`). */
  say(text, kind = "info", link = null) {
    const { message } = this.el;
    message.replaceChildren(text);
    message.classList.toggle("is-error", kind === "error");
    message.classList.toggle("is-warning", kind === "warning");
    if (link) {
      const a = document.createElement("a");
      a.href = link.href;
      a.textContent = link.text;
      message.append(" ", a);
    }
  }

  /** POSTs the form for a ticket, then opens the socket. */
  async open() {
    if (this.socket) return;
    const { form } = this.el;
    // Read before the fields are locked: disabled controls are left out of a form's data.
    const data = new FormData(form);
    const values = { user: String(data.get("user") ?? "").trim(), command: String(data.get("command") ?? "").trim() };
    this.lock(true);
    this.say("Opening…");
    let reply;
    try {
      const response = await fetch(form.action, {
        method: "POST",
        credentials: "same-origin",
        headers: { "X-CSRF-Token": csrfToken(document.body.getAttribute("hx-headers:inherited")) },
        body: new URLSearchParams(data),
      });
      reply = openReply(response.status, await response.text());
    } catch {
      reply = { ok: false, message: "Cannot reach hoster.", sessions: null };
    }
    if (!reply.ok) {
      this.lock(false);
      const link = reply.sessions ? { href: reply.sessions, text: "Open sessions" } : null;
      this.say(reply.message, "error", link);
      return;
    }
    await this.ensureTerminal();
    this.term.reset();
    this.term.options.disableStdin = false;
    this.fit.fit();
    this.connect(reply, values);
  }

  /** Creates the xterm instance once: fonts first, the renderer before `open()`. */
  async ensureTerminal() {
    if (this.term) return;
    // The WebGL renderer measures its glyph atlas at open, so the face has to be there by then.
    try {
      await Promise.all([
        document.fonts.load(`400 ${FONT_SIZE}px "JetBrains Mono"`),
        document.fonts.load(`600 ${FONT_SIZE}px "JetBrains Mono"`),
      ]);
    } catch {
      // The fallback monospace font then.
    }
    const term = new globalThis.Terminal({
      fontFamily: readProperty("--mono"),
      fontSize: FONT_SIZE,
      theme: themeFrom(readProperty),
      cursorBlink: true,
      scrollback: 5000,
      disableStdin: true,
    });
    this.fit = new globalThis.FitAddon.FitAddon();
    term.loadAddon(this.fit);
    this.root.dataset.renderer = this.loadWebgl(term) ? "webgl" : "dom";
    term.open(this.el.screen);
    this.term = term;
    term.onData((text) => {
      if (this.el.message.classList.contains("is-warning")) this.say("");
      this.send(this.encoder.encode(text));
    });
    term.onBinary((text) => this.send(Uint8Array.from(text, (c) => c.charCodeAt(0) & 0xff)));
    term.onResize(({ cols, rows }) => this.send(encodeResize(cols, rows)));
    new ResizeObserver(() => this.fit.fit()).observe(this.el.screen);
    matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
      term.options.theme = themeFrom(readProperty);
    });
  }

  /** Loads the WebGL addon where WebGL2 works; on a context loss xterm goes back to DOM. */
  loadWebgl(term) {
    if (typeof globalThis.WebglAddon !== "object" || !hasWebgl2(document)) return false;
    try {
      const webgl = new globalThis.WebglAddon.WebglAddon();
      webgl.onContextLoss(() => {
        webgl.dispose();
        this.root.dataset.renderer = "dom";
      });
      term.loadAddon(webgl);
      return true;
    } catch {
      return false;
    }
  }

  /** Sends a frame while the socket is open. */
  send(frame) {
    if (this.socket?.readyState === WebSocket.OPEN) this.socket.send(frame);
  }

  /** Opens the socket for `reply` (the open's answer); `values` are the form's user and command. */
  connect(reply, values) {
    const socket = new WebSocket(socketUrl(reply.socket, location));
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    const session = { ending: null, opened: false, byUser: false };
    this.session = session;
    socket.addEventListener("open", () => {
      session.opened = true;
      // The first frame: hoster creates the exec with this size.
      socket.send(encodeResize(this.term.cols, this.term.rows));
      this.showStatus(reply, values);
      this.el.open.hidden = true;
      this.el.end.hidden = false;
      this.say("");
      this.term.focus();
    });
    socket.addEventListener("message", (event) => {
      if (typeof event.data !== "string") {
        this.term.write(new Uint8Array(event.data));
        return;
      }
      const message = decodeControl(event.data);
      if (message.kind === "warning") this.say(message.text, "warning");
      else if (message.kind === "exit" || message.kind === "closed") session.ending = message;
    });
    socket.addEventListener("close", (event) => {
      this.socket = null;
      clearInterval(this.timer);
      this.term.options.disableStdin = true;
      this.el.end.hidden = true;
      this.el.open.hidden = false;
      this.lock(false);
      this.el.open.lastChild.textContent = "Reopen";
      const { text, kind } = endMessage({ ...session, code: event.code });
      this.say(text, kind);
    });
  }

  /** Ends the session: hoster ends the exec when its socket closes. */
  endSession() {
    if (!this.socket) return;
    this.session.byUser = true;
    this.socket.close(1000);
  }

  /** Fills in the status line and starts its clock. */
  showStatus(reply, values) {
    const { status, container, generation, user, command, elapsed } = this.el;
    container.textContent = reply.container;
    generation.textContent = `g${reply.generation}`;
    user.textContent = values.user ? `as ${values.user}` : "as the container's user";
    command.textContent = values.command || "bash, or sh";
    const since = Date.now();
    elapsed.textContent = formatElapsed(0);
    clearInterval(this.timer);
    this.timer = setInterval(() => {
      elapsed.textContent = formatElapsed(Date.now() - since);
    }, 1000);
    status.hidden = false;
  }
}

if (typeof document !== "undefined") {
  const root = document.querySelector("[data-terminal]");
  if (root) new TerminalPage(root).start();
}
