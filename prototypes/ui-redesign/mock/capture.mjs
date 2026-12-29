#!/usr/bin/env node
/** Headless Chrome screenshots via DevTools Protocol. */
import { spawn } from "node:child_process";
import { mkdir, writeFile } from "node:fs/promises";
import { setTimeout as sleep } from "node:timers/promises";

const chrome = process.env.CHROME || "google-chrome";
const port = Number(process.env.CDP_PORT || 9223);
const outDir = process.argv[2];
const jobs = JSON.parse(process.argv[3] || "[]");

if (!outDir || !jobs.length) {
  console.error("usage: capture.mjs <outdir> '<json jobs>'");
  process.exit(1);
}

await mkdir(outDir, { recursive: true });

const proc = spawn(chrome, [
  "--headless=new",
  "--disable-gpu",
  "--no-sandbox",
  "--hide-scrollbars",
  `--remote-debugging-port=${port}`,
  "--user-data-dir=/tmp/lam-ui-chrome",
  "about:blank",
], { stdio: "ignore" });

async function waitCdp() {
  for (let i = 0; i < 50; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/json/version`);
      if (r.ok) return r.json();
    } catch {}
    await sleep(100);
  }
  throw new Error("chrome cdp not ready");
}

const version = await waitCdp();
const ws = new WebSocket(version.webSocketDebuggerUrl);
await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });

let nextId = 0;
const pending = new Map();
ws.onmessage = (ev) => {
  const msg = JSON.parse(ev.data);
  if (msg.id && pending.has(msg.id)) {
    const { res, rej } = pending.get(msg.id);
    pending.delete(msg.id);
    if (msg.error) rej(new Error(JSON.stringify(msg.error)));
    else res(msg.result);
  }
};

function send(method, params = {}, sessionId) {
  const id = ++nextId;
  ws.send(JSON.stringify({ id, method, params, sessionId }));
  return new Promise((res, rej) => pending.set(id, { res, rej }));
}

const { targetId } = await send("Target.createTarget", { url: "about:blank" });
const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
await send("Page.enable", {}, sessionId);
await send("Runtime.enable", {}, sessionId);

async function evaluate(expression) {
  const r = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true }, sessionId);
  if (r.exceptionDetails) throw new Error(r.exceptionDetails.text || "eval failed");
  return r.result?.value;
}

for (const job of jobs) {
  const { url, file, width, height, theme, wait = 800, script } = job;
  await send("Emulation.setDeviceMetricsOverride", {
    width, height, deviceScaleFactor: 1, mobile: width <= 430,
  }, sessionId);
  await send("Emulation.setEmulatedMedia", {
    features: [{ name: "prefers-color-scheme", value: theme === "dark" ? "dark" : "light" }],
  }, sessionId);
  await send("Page.navigate", { url }, sessionId);
  await sleep(wait);
  if (theme) {
    await evaluate(`(() => { try { localStorage.setItem("theme", ${JSON.stringify(theme)}); } catch {} document.documentElement.dataset.theme = ${JSON.stringify(theme)}; })()`);
    await send("Page.reload", {}, sessionId);
    await sleep(wait);
  }
  if (script) {
    await evaluate(script);
    await sleep(job.after || 500);
  }
  const shot = await send("Page.captureScreenshot", { format: "png", fromSurface: true }, sessionId);
  await writeFile(`${outDir}/${file}`, Buffer.from(shot.data, "base64"));
  console.log("wrote", file);
}

ws.close();
proc.kill("SIGTERM");
