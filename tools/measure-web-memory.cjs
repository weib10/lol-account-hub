// Synthetic state-lifetime probe, using the production browser merge code.
// Run: node --expose-gc tools/measure-web-memory.cjs
// Add --check to fail when completed operations retain historical account IDs.
// Does not measure a browser's DOM, renderer, images, or network buffers.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

assert.equal(typeof global.gc, "function", "Run with node --expose-gc");
let response = [];
const context = vm.createContext({
  addEventListener() {}, document: { addEventListener() {} },
  window: { setTimeout, clearTimeout }, setTimeout, clearTimeout,
  fetch: async () => ({ status: 200, ok: true, json: async () => response }),
});
const source = fs.readFileSync(path.join(__dirname, "../lam/web/app.js"), "utf8");
vm.runInContext(source.replace(/\ninit\(\);\s*$/, "\n"), context);
const page = vm.runInContext("({putAccount, dropAccount, loadAccounts, counts: () => ({accounts: S.accounts.size, writes: accountWrites.size, deletions: accountDeletions.size})})", context);

function sample(stage) {
  global.gc();
  console.log(JSON.stringify({ stage, heap_used_bytes: process.memoryUsage().heapUsed, ...page.counts() }));
}

(async () => {
  sample("baseline");
  for (let n = 0; n < 30000; n++) {
    page.putAccount({ id: "synthetic-fixed", notes: "synthetic", updated_at: n });
  }
  response = [];
  await page.loadAccounts(false);
  sample("updated_same_account_30000");
  const baseline = page.counts();
  for (let batch = 0; batch < 3; batch++) {
    for (let n = 0; n < 10000; n++) {
      const id = `synthetic-${batch}-${n}`;
      page.putAccount({ id, notes: "synthetic", updated_at: 1 });
      page.dropAccount(id);
    }
    response = [];
    // Complete a fresh list read with no requests left in flight.
    await page.loadAccounts(false);
    assert.equal(page.counts().accounts, 0);
    sample(`deleted_${(batch + 1) * 10000}`);
  }
  if (process.argv.includes("--check")) {
    assert.deepEqual(page.counts(), baseline, "completed create/delete cycles retain historical account IDs");
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });
