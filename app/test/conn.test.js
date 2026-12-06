import test from "node:test";
import assert from "node:assert/strict";
import { hostOf, isInsecureServerUrl, isLoopbackHost, serverUrl } from "../src/lib/conn.js";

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
