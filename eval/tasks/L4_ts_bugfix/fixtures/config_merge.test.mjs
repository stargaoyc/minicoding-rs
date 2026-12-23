import test from "node:test";
import assert from "node:assert/strict";
import { deepMerge } from "./config_merge.mjs";

test("replaces arrays instead of turning them into indexed objects", () => {
  const merged = deepMerge(
    { retries: 3, tags: ["a", "b"], nested: { timeout: 10, debug: false } },
    { tags: ["c"], nested: { debug: true } },
  );
  assert.deepEqual(merged.tags, ["c"]);
  assert.equal(Array.isArray(merged.tags), true);
  assert.deepEqual(merged.nested, { timeout: 10, debug: true });
});

test("ignores prototype pollution keys", () => {
  const payload = JSON.parse('{"__proto__":{"polluted":true},"constructor":{"bad":1},"safe":42}');
  const merged = deepMerge({ safe: 1 }, payload);
  assert.equal(merged.safe, 42);
  assert.equal(({}).polluted, undefined);
  assert.equal(Object.hasOwn(merged, "__proto__"), false);
  assert.equal(Object.hasOwn(merged, "constructor"), false);
});
