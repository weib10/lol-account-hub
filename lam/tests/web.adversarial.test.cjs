// Adversarial repro tests for the web UI. These assert the intended safe behaviour
// and are expected to fail on 7d4f0a4. Synthetic URLs only.
const assert = require("node:assert/strict");
const path = require("node:path");
const test = require("node:test");
const { pathToFileURL } = require("node:url");

const shared = () => import(pathToFileURL(path.join(__dirname, "../web/shared.js")).href);

const CONFUSING = [
  "https://op.gg:@evil.example/x",
  "https://user:pass@evil.example/",
  "https://legit.example:443@evil.example/",
];

test("webUrl rejects http(s) URLs whose userinfo hides a different host", async () => {
  const { webUrl } = await shared();
  for (const value of CONFUSING) {
    const parsed = new URL(value);
    assert.notEqual(parsed.hostname, "op.gg");
    assert.equal(webUrl(value), false, `${value} is treated as a safe link but navigates to ${parsed.hostname}`);
  }
});

test("fieldAction does not offer Open for userinfo host-confusion URLs", async () => {
  const { fieldAction } = await shared();
  for (const value of CONFUSING) {
    assert.equal(fieldAction(value), null, value);
  }
});

test("ordinary https URLs without userinfo still count as links", async () => {
  const { webUrl, fieldAction } = await shared();
  assert.equal(webUrl("https://example.com/inbox?x=1"), true);
  assert.deepEqual(fieldAction("https://example.com/inbox?x=1"), { kind: "url", value: "https://example.com/inbox?x=1" });
});
