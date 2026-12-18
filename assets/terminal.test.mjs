// Tests for the pure parts of terminal.js (ADR-0060, ADR-0076 §9). Run with `node --test assets/`;
// no install.

import assert from "node:assert/strict";
import { test } from "node:test";

import {
  ANSI,
  csrfToken,
  decodeControl,
  encodeResize,
  endMessage,
  formatElapsed,
  hasWebgl2,
  openReply,
  socketUrl,
  themeFrom,
  withAlpha,
} from "./terminal.js";

test("the resize frame is the JSON hoster expects", () => {
  assert.equal(encodeResize(120, 40), '{"resize":{"cols":120,"rows":40}}');
  assert.deepEqual(JSON.parse(encodeResize(80, 24)), { resize: { cols: 80, rows: 24 } });
});

test("control messages from hoster are decoded", () => {
  assert.deepEqual(decodeControl('{"exit":0}'), { kind: "exit", code: 0 });
  assert.deepEqual(decodeControl('{"exit":130}'), { kind: "exit", code: 130 });
  assert.deepEqual(decodeControl('{"closed":"idle"}'), { kind: "closed", reason: "idle" });
  assert.deepEqual(decodeControl('{"warning":"Idle: ends in 2 minutes."}'), {
    kind: "warning",
    text: "Idle: ends in 2 minutes.",
  });
});

test("anything else is unknown and never throws", () => {
  for (const text of ["", "not json", "null", "42", '"exit"', "[]", '{"exit":"0"}', '{"exit":1.5}', "{}"]) {
    assert.deepEqual(decodeControl(text), { kind: "unknown" }, text);
  }
});

test("the end of a session is said by its cause", () => {
  assert.deepEqual(endMessage({ ending: { kind: "exit", code: 0 }, code: 1000 }), {
    text: "The command exited with code 0.",
    kind: "info",
  });
  assert.equal(endMessage({ ending: { kind: "exit", code: 2 } }).kind, "error");
  assert.deepEqual(endMessage({ ending: { kind: "closed", reason: "container stopped" }, code: 1000 }), {
    text: "The session ended: Container stopped.",
    kind: "info",
  });
  assert.deepEqual(endMessage({ ending: { kind: "closed", reason: "error: podman failed" } }), {
    text: "The session ended: Error: podman failed.",
    kind: "error",
  });
  assert.equal(endMessage({ byUser: true, code: 1000 }).text, "You ended the session.");
  assert.match(endMessage({ opened: false, code: 1006 }).text, /could not connect/);
  assert.match(endMessage({ code: 1001 }).text, /hoster is stopping/);
  assert.match(endMessage({ code: 1006 }).text, /connection was lost/);
  // hoster's own message wins over the close code.
  assert.match(endMessage({ ending: { kind: "closed", reason: "hoster stopping" }, code: 1001 }).text, /ended: Hoster stopping\./);
});

test("the open's answer gives the socket or the refusal", () => {
  const ok = openReply(
    200,
    '{"ticket":"ab","socket":"/terminal/sessions/ab/socket","container":"notes-api-g2","generation":2}',
  );
  assert.deepEqual(ok, {
    ok: true,
    ticket: "ab",
    socket: "/terminal/sessions/ab/socket",
    container: "notes-api-g2",
    generation: 2,
  });
  const full = openReply(
    409,
    '{"error":"4 terminals are already open. End one on the System page first.","sessions":"/system#terminals"}',
  );
  assert.deepEqual(full, {
    ok: false,
    message: "4 terminals are already open. End one on the System page first.",
    sessions: "/system#terminals",
  });
  assert.deepEqual(openReply(422, '{"error":"This image has no `sh`.","sessions":null}'), {
    ok: false,
    message: "This image has no `sh`.",
    sessions: null,
  });
  assert.match(openReply(403, "cross-site request refused\n").message, /sign in again/);
  assert.equal(openReply(502, "Bad Gateway").message, "hoster answered 502.");
  // A 200 without a socket is no success.
  assert.equal(openReply(200, "{}").ok, false);
});

test("the socket is on the page's own origin", () => {
  const path = "/terminal/sessions/ab/socket";
  assert.equal(socketUrl(path, { protocol: "https:", host: "hoster.example.com" }), `wss://hoster.example.com${path}`);
  assert.equal(socketUrl(path, { protocol: "http:", host: "127.0.0.1:8080" }), `ws://127.0.0.1:8080${path}`);
});

test("the CSRF token comes from the body's hx-headers", () => {
  assert.equal(csrfToken('{"X-CSRF-Token": "c0ffee"}'), "c0ffee");
  assert.equal(csrfToken(null), "");
  assert.equal(csrfToken("{"), "");
  assert.equal(csrfToken("{}"), "");
});

test("elapsed time is written as the events write it", () => {
  assert.equal(formatElapsed(0), "0s");
  assert.equal(formatElapsed(45_400), "45s");
  assert.equal(formatElapsed((12 * 60 + 4) * 1000), "12m 04s");
  assert.equal(formatElapsed((3600 + 2 * 60 + 3) * 1000), "1h 02m");
  assert.equal(formatElapsed(-5), "0s");
});

test("alpha is appended to hex colours only", () => {
  assert.equal(withAlpha("#9399b2", 0.4), "#9399b266");
  assert.equal(withAlpha("#000000", 1), "#000000ff");
  assert.equal(withAlpha("#000000", 0), "#00000000");
  assert.equal(withAlpha("rgb(1, 2, 3)", 0.5), "rgb(1, 2, 3)");
  assert.equal(withAlpha("", 0.5), "");
});

test("the theme maps hoster's custom properties and all 16 ANSI colours", () => {
  const properties = {
    "--inset": "#11111b",
    "--text": "#cdd6f4",
    "--accent": "#cba6f7",
    "--muted": "#9399b2",
    "--term-selection": "#585b70",
  };
  for (let i = 0; i < 16; i += 1) properties[`--ansi-${i}`] = `#0000${String(i).padStart(2, "0")}`;
  const read = (name) => {
    assert.ok(name in properties, `reads ${name}`);
    return properties[name];
  };
  const theme = themeFrom(read);
  assert.equal(theme.background, "#11111b");
  assert.equal(theme.foreground, "#cdd6f4");
  assert.equal(theme.cursor, "#cba6f7");
  assert.equal(theme.cursorAccent, "#11111b");
  assert.equal(theme.selectionBackground, "#585b70");
  assert.equal(theme.scrollbarSliderBackground, "#9399b259");
  assert.equal(theme.black, "#000000");
  assert.equal(theme.white, "#000007");
  assert.equal(theme.brightBlack, "#000008");
  assert.equal(theme.brightMagenta, "#000013");
  assert.equal(theme.brightWhite, "#000015");
  assert.equal(ANSI.length, 8);
  for (const name of ANSI) {
    const bright = `bright${name[0].toUpperCase()}${name.slice(1)}`;
    assert.ok(theme[name] && theme[bright], name);
  }
});

test("WebGL2 is detected, and its probe context let go", () => {
  let lost = 0;
  const doc = (context) => ({ createElement: () => ({ getContext: () => context }) });
  const gl = { getExtension: () => ({ loseContext: () => (lost += 1) }) };
  assert.equal(hasWebgl2(doc(gl)), true);
  assert.equal(lost, 1);
  assert.equal(hasWebgl2(doc(null)), false);
  assert.equal(hasWebgl2(doc({ getExtension: () => null })), true);
  const throwing = { createElement: () => ({ getContext: () => { throw new Error("blocked"); } }) };
  assert.equal(hasWebgl2(throwing), false);
});
