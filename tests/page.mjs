// Opens the page in many real browser windows at once and clicks through the whole walk in each,
// as a visitor does. Times every wait: from a click until the page shows the next thing to do.
// Leaves a picture of each finished page in OUT_DIR. Fails if any wait is over 45 seconds.
//
// Needs Node 22 or later and Chrome, which CHROME can point to.
// Usage: node tests/page.mjs PAGE_URL VISITORS ROUNDS OUT_DIR
import { spawn } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const [url, visitors, rounds, out] = [process.argv[2], +process.argv[3], +process.argv[4], process.argv[5]];
const LIMIT = 45;       // seconds: the longest any visitor may wait
const PATIENCE = 240;   // seconds before a wait counts as stuck
mkdirSync(out, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const chrome = spawn(process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", [
  "--headless=new", "--remote-debugging-port=0", `--user-data-dir=${mkdtempSync(join(tmpdir(), "bridge-ui-"))}`,
  "--no-first-run", "--disable-background-timer-throttling", "--disable-renderer-backgrounding",
  "--disable-backgrounding-occluded-windows", "about:blank"], { stdio: ["ignore", "ignore", "pipe"] });
const endpoint = await new Promise((resolve, reject) => {
  let text = "";
  chrome.stderr.on("data", (d) => { text += d; const m = text.match(/ws:\/\/\S+/); if (m) resolve(m[0]); });
  chrome.on("exit", () => reject(new Error("the browser stopped: " + text)));
});
const ws = new WebSocket(endpoint);
await new Promise((r) => { ws.onopen = r; });
let last = 0;
const open = new Map(), pages = new Map();
ws.onmessage = ({ data }) => {
  const m = JSON.parse(data);
  if (m.id) {
    const { resolve, reject } = open.get(m.id); open.delete(m.id);
    return m.error ? reject(new Error(m.error.message)) : resolve(m.result);
  }
  pages.get(m.sessionId)?.(m);
};
const call = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
  open.set(++last, { resolve, reject });
  ws.send(JSON.stringify({ id: last, method, params, sessionId }));
});

const waits = [], problems = [];
// What a visitor sees: the button that can be pressed now, the error text and how much is done.
const LOOK = `(() => {
  const seen = (n) => n && n.offsetParent !== null && !n.disabled;
  const buttons = [...document.querySelectorAll("#start, .do button.act, #again")].filter(seen);
  return { button: buttons[0]?.textContent ?? null, error: document.getElementById("error").textContent,
    bad: document.querySelector(".do:not([hidden]) p.bad")?.textContent ?? "",
    results: document.querySelectorAll(".result").length, hidden: document.hidden,
    note: document.querySelector(".progress li.now")?.textContent ?? "" };
})()`;
const PRESS = `(() => { const b = [...document.querySelectorAll("#start, .do button.act, #again")]
  .find((n) => n.offsetParent !== null && !n.disabled); b.scrollIntoView(); b.click(); return b.textContent; })()`;

async function visit(name, phone) {
  const { browserContextId } = await call("Target.createBrowserContext");
  const { targetId } = await call("Target.createTarget", { url: "about:blank", browserContextId });
  const { sessionId } = await call("Target.attachToTarget", { targetId, flatten: true });
  const on = (method, params) => call(method, params, sessionId);
  const run = async (expression) => {
    const reply = await on("Runtime.evaluate", { expression, returnByValue: true });
    if (reply.exceptionDetails) throw new Error(reply.exceptionDetails.exception?.description ?? "script error");
    return reply.result.value;
  };
  pages.set(sessionId, (m) => {
    if (m.method === "Runtime.exceptionThrown") problems.push(`${name}: page error: ${m.params.exceptionDetails.exception?.description}`);
    if (m.method === "Log.entryAdded" && m.params.entry.level === "error") problems.push(`${name}: console: ${m.params.entry.text} ${m.params.entry.url ?? ""}`);
  });
  let doing = "open the page";
  const until = async (what, start, good) => {
    for (;;) {
      const view = await run(LOOK);
      if (view.hidden) throw new Error("the page thinks it is hidden");
      if (view.bad || view.error) throw new Error(view.bad || view.error);
      if (good(view)) { waits.push([what, (performance.now() - start) / 1000, name]); return view; }
      if (performance.now() - start > PATIENCE * 1000) throw new Error(`still waiting after ${PATIENCE} s: ${view.note}`);
      await sleep(200);
    }
  };
  try {
    await Promise.all([on("Page.enable"), on("Runtime.enable"), on("Log.enable")]);
    await on("Emulation.setDeviceMetricsOverride", phone
      ? { width: 390, height: 844, deviceScaleFactor: 2, mobile: true } : { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false });
    let start = performance.now();
    const loaded = new Promise((r) => { const before = pages.get(sessionId); pages.set(sessionId, (m) => { before(m); if (m.method === "Page.loadEventFired") r(); }); });
    await on("Page.navigate", { url });
    await loaded;
    await until("open the page", start, (v) => v.button === "Start");
    const press = async (what, expected, good) => {
      doing = what;
      await sleep(500 + Math.random() * 2500);   // reading
      const began = performance.now();
      const pressed = (await run(PRESS)).replaceAll("\u00a0", " ");
      if (!expected.test(pressed)) throw new Error(`expected ${expected}, the button says "${pressed}"`);
      return until(what, began, good);
    };
    await press("start", /^Start$/, (v) => /^Deposit/.test(v.button ?? ""));
    await press("deposit", /^Deposit/, (v) => v.results === 1 && v.button);
    await press("withdraw", /^Withdraw/, (v) => v.results === 2 && v.button);
    await press("withdraw, five offline", /^Switch five/, (v) => v.results === 3 && v.button);
    await press("stops at ten signatures", /^Switch a sixth/, (v) => /^Bring S\d+ back$/.test(v.button ?? ""));
    await press("finishes when one is back", /^Bring/, (v) => v.results === 4 && v.button);
    await press("replace two signers", /^Replace/, (v) => v.results === 5 && /^Start again/.test(v.button ?? ""));
    doing = "inspect a transaction";
    const began = performance.now();
    await run(`document.querySelector(".receipt summary").click()`);
    while (!(await run(`/Transaction ID/.test(document.querySelector(".receipt").textContent)`))) {
      if (performance.now() - began > PATIENCE * 1000) throw new Error("the transaction did not open");
      await sleep(200);
    }
    waits.push(["inspect a transaction", (performance.now() - began) / 1000, name]);
    const size = await run(`[document.documentElement.scrollWidth, innerWidth]`);
    if (size[0] > size[1]) problems.push(`${name}: the page is wider than the window (${size})`);
    return true;
  } catch (error) {
    problems.push(`${name}: ${doing}: ${error.message}`);
    return false;
  } finally {
    const shot = await on("Page.captureScreenshot", { captureBeyondViewport: true }).catch(() => null);
    if (shot) writeFileSync(join(out, `${name.replaceAll(" ", "-")}.png`), Buffer.from(shot.data, "base64"));
    pages.delete(sessionId);
    await call("Target.disposeBrowserContext", { browserContextId }).catch(() => {});
  }
}

for (let round = 1; round <= rounds; round++) {
  const start = performance.now(), from = waits.length;
  const done = await Promise.all(Array.from({ length: visitors }, (_, i) => visit(`round ${round} visitor ${i + 1}`, i % 4 === 3)));
  const slowest = waits.slice(from).sort((a, b) => b[1] - a[1])[0];
  console.log(`round ${round}: ${done.filter(Boolean).length} of ${visitors} visitors finished the whole page in ${((performance.now() - start) / 1000).toFixed(0)} s; `
    + `longest wait ${slowest?.[1].toFixed(1)} s (${slowest?.[0]})`);
}
const by = Map.groupBy(waits, ([what]) => what);
for (const [what, all] of by) {
  const t = all.map((w) => w[1]).sort((a, b) => a - b);
  console.log(`  ${what}: ${t.length} times, typically ${t[t.length >> 1].toFixed(1)} s, at most ${t.at(-1).toFixed(1)} s`);
}
const late = waits.filter((w) => w[1] > LIMIT);
for (const [what, time, who] of late) console.log(`  over ${LIMIT} s: ${who}: ${what}: ${time.toFixed(1)} s`);
for (const problem of new Set(problems)) console.log("  problem: " + problem.slice(0, 400));
const good = !problems.length && !late.length;
console.log(good ? "PASS" : "FAIL");
ws.close(); chrome.removeAllListeners("exit"); chrome.kill();
process.exit(good ? 0 : 1);
