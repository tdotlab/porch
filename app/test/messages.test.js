import test from "node:test";
import assert from "node:assert/strict";
import { place } from "../src/lib/messages.js";

const ids = (messages) => messages.map((m) => m.nonce ?? m.id);
const unsent = (nonce, state = "pending") => ({ id: -1, nonce, state });

test("messages are kept in id order, unsent ones last", () => {
  let list = [{ id: 1 }, { id: 4 }, unsent("a")];
  list = place(list, { id: 5 });
  list = place(list, { id: 3 });
  assert.deepEqual(ids(list), [1, 3, 4, 5, "a"]);
});

test("an echo replaces its unsent copy even when later messages came first", () => {
  const list = place([{ id: 1 }, { id: 7 }, unsent("a"), unsent("b", "failed")], { id: 6 }, "a");
  assert.deepEqual(ids(list), [1, 6, 7, "b"]);
});

test("a message that is already here is not shown twice", () => {
  assert.deepEqual(ids(place([{ id: 1 }, { id: 2 }], { id: 2 })), [1, 2]);
  assert.deepEqual(ids(place([{ id: 1 }, { id: 2 }, unsent("a", "failed")], { id: 2 }, "a")), [1, 2]);
});
