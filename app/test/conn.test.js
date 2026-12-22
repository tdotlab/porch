import test from "node:test";
import assert from "node:assert/strict";
import { Connection, hostOf, isInsecureServerUrl, isLoopbackHost, serverUrl } from "../src/lib/conn.js";

test("isLoopbackHost matches only loopback hosts", () => {
  assert.equal(isLoopbackHost("localhost"), true);
  assert.equal(isLoopbackHost("127.0.0.1"), true);
  assert.equal(isLoopbackHost("127.0.1.1"), true);
  assert.equal(isLoopbackHost("::1"), true);
  assert.equal(isLoopbackHost("[::1]"), true);
  assert.equal(isLoopbackHost("192.168.1.10"), false);
  assert.equal(isLoopbackHost("10.0.0.5"), false);
  assert.equal(isLoopbackHost("porch.local"), false);
  assert.equal(isLoopbackHost("porch.example.com"), false);
});

test("serverUrl chooses ws for loopback and wss for non-loopback bare hosts", () => {
  assert.equal(serverUrl("localhost:7878"), "ws://localhost:7878/ws");
  assert.equal(serverUrl("127.0.0.1:7878"), "ws://127.0.0.1:7878/ws");
  assert.equal(serverUrl("[::1]:7878"), "ws://[::1]:7878/ws");
  assert.equal(serverUrl("porch.example.com"), "wss://porch.example.com/ws");
  assert.equal(serverUrl("192.168.1.20:7878"), "wss://192.168.1.20:7878/ws");
});

test("serverUrl supports subpaths and converts http/https schemes", () => {
  assert.equal(serverUrl("https://example.com/porch"), "wss://example.com/porch/ws");
  assert.equal(serverUrl("https://example.com/porch/ws"), "wss://example.com/porch/ws");
  assert.equal(serverUrl("http://192.168.1.20:7878"), "ws://192.168.1.20:7878/ws");
  assert.equal(hostOf("https://example.com/porch"), "example.com");
});

test("serverUrl rejects unsupported URL schemes", () => {
  assert.throws(() => serverUrl("ftp://example.com"));
  assert.throws(() => serverUrl("javascript:alert(1)"));
  assert.throws(() => serverUrl("file:///etc/passwd"));
});

test("isInsecureServerUrl flags non-loopback ws:// and allows loopback or wss://", () => {
  assert.equal(isInsecureServerUrl("localhost:7878"), false);
  assert.equal(isInsecureServerUrl("[::1]:7878"), false);
  assert.equal(isInsecureServerUrl("porch.example.com"), false);
  assert.equal(isInsecureServerUrl("wss://192.168.1.20:7878"), false);
  assert.equal(isInsecureServerUrl("ws://192.168.1.20:7878"), true);
  assert.equal(isInsecureServerUrl("http://porch.example.com"), true);
});

function fakeBrowser(t) {
  const sockets = [];
  class FakeSocket {
    static OPEN = 1;
    readyState = 0;
    sent = [];
    constructor() {
      sockets.push(this);
    }
    send(text) {
      this.sent.push(JSON.parse(text));
    }
    // Like a dead link: the close event never comes.
    close() {
      this.readyState = 2;
    }
    open() {
      this.readyState = 1;
      this.onopen();
    }
  }
  const target = { addEventListener() {}, removeEventListener() {} };
  Object.assign(globalThis, { WebSocket: FakeSocket, window: target, document: target });
  t.after(() => ["WebSocket", "window", "document"].forEach((name) => delete globalThis[name]));
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"] });
  return sockets;
}

test("a silent socket is replaced without waiting for its close event", (t) => {
  const sockets = fakeBrowser(t);
  const seen = [];
  const conn = new Connection("ws://x/ws", { open() {}, message() {}, status: (s) => seen.push(s) });
  conn.start();
  sockets[0].open();
  t.mock.timers.tick(75_000);
  assert.deepEqual(seen, ["connecting", "open", "closed"]);
  t.mock.timers.tick(1_000);
  assert.equal(sockets.length, 2);
  // The old one's late close must not touch the new one.
  sockets[0].onclose();
  assert.equal(conn.ws, sockets[1]);
  conn.stop();
});

test("a connection attempt that hangs is given up", (t) => {
  const sockets = fakeBrowser(t);
  const conn = new Connection("ws://x/ws", { open() {}, message() {}, status() {} });
  conn.start();
  t.mock.timers.tick(15_000);
  t.mock.timers.tick(1_000);
  assert.equal(sockets.length, 2);
  conn.stop();
  t.mock.timers.tick(60_000);
  assert.equal(sockets.length, 2);
});
