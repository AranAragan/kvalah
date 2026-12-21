import assert from "node:assert/strict";
import {test} from "node:test";
import {VerifiedRows} from "./verified-rows.mjs";

const row = sequence => ({run:"a".repeat(16), data:Buffer.alloc(3072), sequence});
const keys = ["a","b","c"].map(c=>c.repeat(64));

test("retains the verified receipt and evicts the oldest accessed row",()=>{
  const cache = new VerifiedRows(2);
  cache.put(keys[0], row(10));
  cache.put(keys[1], row(11));
  assert.equal(cache.get(keys[0]).sequence, 10);
  cache.put(keys[2], row(12));
  assert.equal(cache.get(keys[1]), undefined);
  assert.equal(cache.get(keys[2]).run, "a".repeat(16));
});

test("disabled, returned peers and revoked sessions cannot share cached rows",()=>{
  const disabled = new VerifiedRows(0);
  disabled.put(keys[0], row(1));
  assert.equal(disabled.get(keys[0]), undefined);
  const first = new VerifiedRows(1), second = new VerifiedRows(1);
  first.put(keys[0], row(1));
  assert.equal(second.get(keys[0]), undefined);
  first.clear();
  assert.equal(first.get(keys[0]), undefined);
  assert.throws(()=>second.put(keys[0], {...row(1), sequence:65536}));
  assert.throws(()=>new VerifiedRows(513));
});
