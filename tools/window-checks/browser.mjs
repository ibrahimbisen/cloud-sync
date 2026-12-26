// The shared page in a headless Edge or Chrome, with a stand-in for the app on the other side of the bridge: WebView2's
// (Windows) or WKWebView's (Mac). The page's files come from the disk through the browser's debugging interface, with
// the app's own content policy; nothing is asked from the network. The browser has a temporary profile.
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
export const ORIGIN = "https://cloudsync.invalid";
const root = join(import.meta.dirname, "..", "..");
const POLICY = readFileSync(join(root, "App", "WindowPage.swift"), "utf8").match(/static let policy = "([^"]*)"\s*\+ "([^"]*)"/).slice(1).join("");

const PROGRAMS = [process.env.BROWSER, "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe", "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/usr/bin/google-chrome", "/usr/bin/chromium"];

export async function start() {
  const exe = PROGRAMS.find((p) => p && existsSync(p));
  if (!exe) throw new Error("No Edge or Chrome found. Set BROWSER to its path.");
  const profile = mkdtempSync(join(tmpdir(), "cloudsync-window-checks-"));
  const child = spawn(exe, ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", "--no-default-browser-check",
    "--disable-extensions", "--disable-sync", "--disable-background-networking", "--disable-component-update", "--hide-scrollbars=false", "about:blank"], { stdio: "ignore" });
  const file = join(profile, "DevToolsActivePort");
  for (let i = 0; i < 600 && !existsSync(file); i++) await sleep(100);
  let port, path;
  for (let i = 0; i < 50 && !path; i++) { [port, path] = readFileSync(file, "utf8").split("\n"); await sleep(50); }
  const ws = new WebSocket(`ws://127.0.0.1:${port}${path}`);
  await new Promise((ok, no) => { ws.onopen = ok; ws.onerror = no; });
  let next = 1;
  const waits = new Map();
  const ears = new Map();
  ws.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (m.id) { const w = waits.get(m.id); if (!w) return; waits.delete(m.id); clearTimeout(w.late); m.error ? w.no(new Error(`${w.method}: ${m.error.message}`)) : w.ok(m.result); }
    else Promise.resolve(ears.get(m.sessionId)?.(m.method, m.params)).catch(() => {}); // (the next step says what is wrong)
  };
  // (A browser that no longer answers ends the checks: they must not wait for ever.)
  const send = (method, params = {}, sessionId) => new Promise((ok, no) => {
    const id = next++;
    const late = setTimeout(() => { waits.delete(id); no(new Error(`${method}: no answer from the browser in 90 s`)); }, 90000);
    late.unref();
    waits.set(id, { ok, no, method, late });
    ws.send(JSON.stringify({ id, method, params, sessionId }));
  });
  return {
    send, ears,
    async stop() {
      const gone = new Promise((r) => child.once("exit", r));
      await Promise.race([send("Browser.close").catch(() => {}), sleep(2000)]);
      await Promise.race([gone, sleep(5000)]);
      if (child.exitCode === null) child.kill();
      for (let i = 0; i < 20; i++) { try { rmSync(profile, { recursive: true, force: true }); break; } catch { await sleep(300); } }
    },
  };
}

/** One window. `app.state` is what the app says, `app.answer(cmd)` gives { value } or { error }. */
export async function open(browser, { platform, view, folder = join(root, "windows", "ui"), width = 880, height = 608, dark = false }) {
  const { targetId } = await browser.send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await browser.send("Target.attachToTarget", { targetId, flatten: true });
  const dev = (method, params) => browser.send(method, params, sessionId);
  const url = `${ORIGIN}/index.html?view=${view}`;
  const w = { said: [], ui: [], bad: [], errors: [], asked: [], open: 0, state: null, answer: () => ({}), dev, silent: false };
  const toPage = (m) => {
    const text = JSON.stringify(JSON.stringify(m));
    return dev("Runtime.evaluate", { expression: platform === "mac" ? `window.cloudSync.receive(${text})` : `window.fakeWebView.dispatchEvent(new MessageEvent("message",{data:JSON.parse(${text})}))` });
  };
  browser.ears.set(sessionId, async (method, p) => {
    if (method === "Fetch.requestPaused") {
      w.asked.push(p.request.url);
      const type = { [url]: ["index.html", "text/html; charset=utf-8"], [`${ORIGIN}/app.js`]: ["app.js", "text/javascript; charset=utf-8"], [`${ORIGIN}/app.css`]: ["app.css", "text/css; charset=utf-8"] }[p.request.url];
      if (!type) return dev("Fetch.failRequest", { requestId: p.requestId, errorReason: "BlockedByClient" });
      return dev("Fetch.fulfillRequest", { requestId: p.requestId, responseCode: 200, body: readFileSync(join(folder, type[0])).toString("base64"),
        responseHeaders: Object.entries({ "Content-Type": type[1], "Content-Security-Policy": POLICY, "X-Content-Type-Options": "nosniff" }).map(([name, value]) => ({ name, value })) });
    }
    if (method === "Runtime.exceptionThrown") w.errors.push(p.exceptionDetails.exception?.description || p.exceptionDetails.text);
    if (method === "Runtime.bindingCalled") {
      const { kind, body } = JSON.parse(p.payload);
      // The Mac takes text only, Windows objects only.
      if (kind !== (platform === "mac" ? "string" : "object")) return w.bad.push(p.payload);
      const m = typeof body === "string" ? JSON.parse(body) : body;
      if (m.ui) {
        w.ui.push(m);
        if (m.ui === "ready") w.ready?.();
        if (m.ui === "rendered") w.rendered?.();
      } else {
        w.said.push(m.cmd);
        if (w.silent) return;
        const a = w.answer(m.cmd) || {};
        w.open++;
        try {
          await toPage({ type: "state", state: w.state });
          await toPage(a.error ? { type: "reply", id: m.id, ok: false, error: a.error } : { type: "reply", id: m.id, ok: true, value: a.value ?? null });
        } finally { w.open--; }
      }
    }
  });
  const bridge = `(() => { const say = (body) => window.toApp(JSON.stringify({ kind: typeof body, body }));` + (platform === "mac"
    ? `Object.defineProperty(window, "webkit", { value: { messageHandlers: { cloudsync: { postMessage: say } } } }); })()`
    : `const v = new EventTarget(); v.postMessage = say; window.fakeWebView = v; window.chrome = window.chrome || {}; Object.defineProperty(window.chrome, "webview", { value: v }); })()`);
  await dev("Page.enable");
  await dev("Runtime.enable");
  await dev("Runtime.addBinding", { name: "toApp" });
  await dev("Page.addScriptToEvaluateOnNewDocument", { source: bridge });
  await dev("Fetch.enable", { patterns: [{ urlPattern: "*" }] });
  await dev("Emulation.setFocusEmulationEnabled", { enabled: true });
  w.size = (width, height) => dev("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: false });
  w.look = (dark, more = []) => dev("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: dark ? "dark" : "light" }, { name: "prefers-reduced-motion", value: "reduce" }, ...more] });
  await w.size(width, height);
  await w.look(dark);
  w.load = async () => {
    const ready = new Promise((r) => (w.ready = r));
    await dev("Page.navigate", { url });
    await Promise.race([ready, sleep(90000).then(() => { throw new Error("the page did not say that it is ready: " + w.errors.join("; ")); })]);
  };
  w.tell = async (state = w.state) => { w.state = state; await toPage({ type: "state", state }); };
  w.show = async (page = null) => {
    const done = new Promise((r) => (w.rendered = r));
    await toPage({ type: "show", page });
    await Promise.race([done, sleep(90000).then(() => { throw new Error("the page did not draw itself: " + w.errors.join("; ")); })]);
  };
  w.scene = async (state, page = null) => { await w.tell(state); await w.show(page); w.said.length = w.ui.length = 0; };
  w.eval = async (js) => {
    const r = await dev("Runtime.evaluate", { expression: js, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text);
    return r.result.value;
  };
  /** Until every command has its answer. (What the page has said is heard before the result of an `eval`.) */
  w.quiet = async () => { do { await sleep(20); await w.eval("0"); } while (w.open); };
  w.click = async (label) => {
    const hit = await w.eval(`(()=>{const l=${JSON.stringify(label)};const b=[...document.querySelectorAll('dialog button, #app button')].find(b=>(b.getAttribute('aria-label')||b.textContent)===l);if(!b)return false;b.focus();b.click();return true})()`);
    if (!hit) throw new Error(`no button "${label}"`);
    await w.quiet();
  };
  w.key = async (key, code) => {
    for (const type of ["rawKeyDown", "keyUp"]) await dev("Input.dispatchKeyEvent", { type: key === "Enter" && type === "rawKeyDown" ? "keyDown" : type, key, code: key, windowsVirtualKeyCode: code, ...(key === "Enter" && type === "rawKeyDown" && { text: "\r" }) });
    await w.quiet();
  };
  w.picture = async () => Buffer.from((await dev("Page.captureScreenshot", { format: "png" })).data, "base64");
  w.close = async () => { browser.ears.delete(sessionId); await browser.send("Target.closeTarget", { targetId }); };
  await w.load();
  return w;
}
