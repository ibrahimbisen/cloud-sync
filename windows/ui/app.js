// The page of the tray panel, the settings window and the sign-in window, for Windows (WebView2) and for the Mac
// (WKWebView, where the panel hangs from the menu bar). It gets the app's state from the app, draws it, and sends
// commands back. What one of the two apps can not do is said in `state.can`; how they look and speak is `mac` below.
// Nothing here loads anything. Names and error texts only ever become text nodes and attribute values, never HTML:
// they come from files and servers.
"use strict";

// The same messages on both sides. Windows takes objects; the Mac takes them as JSON text, and calls `cloudSync.receive`.
const edge = window.chrome && window.chrome.webview;
const kit = !edge && window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.cloudsync;
const mac = !!kit;
const host = edge || {
  postMessage: (m) => kit.postMessage(JSON.stringify(m)),
  addEventListener: (_, f) => { window.cloudSync = Object.freeze({ receive: (json) => f({ data: JSON.parse(json) }) }); },
};
const PC = mac ? "this Mac" : "this PC";
const FILES = mac ? "Finder" : "File Explorer";
if (mac) document.documentElement.classList.add("mac");
const view = new URLSearchParams(location.search).get("view"); // panel | settings | signIn
const app = document.getElementById("app");
const live = document.getElementById("live");

let S = null; // the state, as in the contract
let page = "attention"; // settings: the page shown
let menuOpen = false;
let dialog = null; // { kind: "signOut" | "removals" | "notYet" | "quit", ... }
let pattern = ""; // what is typed in the box of "Blocked files"
let lastStatus = "";
let nextId = 1;
const replies = new Map(); // id -> function
const busy = new Set(); // keys of the buttons whose command has no answer yet
const errors = new Map(); // key -> text
const notes = new Map(); // key -> what a command that worked has to say ("it goes on when you resume")
const wanted = new Map(); // setting -> { value, until }: shown until the state says the same

/** What this app can do. An app that says nothing about a thing can do it (the Windows app has no `can` at all). */
const can = (what) => !S.can || S.can[what] !== false;

// ---- Talking to the app

const ui = (what, more) => host.postMessage({ ui: what, ...more });

/** Runs one command of the contract. `key` names the place that shows "working" and the error. */
function run(key, cmd, done) {
  if (busy.has(key)) return;
  const id = nextId++;
  busy.add(key);
  errors.delete(key);
  notes.delete(key);
  replies.set(id, (r) => {
    busy.delete(key);
    if (!r.ok) errors.set(key, r.error || "That did not work.");
    else if (r.value && !done) notes.set(key, r.value);
    if (done) done(r);
    draw();
  });
  host.postMessage({ id, cmd });
  // Most answers come at once. Only a slow one is shown as "working".
  setTimeout(() => busy.has(key) && draw(), 150);
}

host.addEventListener("message", (e) => {
  const m = e.data;
  if (m.type === "state") {
    S = m.state;
    for (const [k, w] of wanted) if (Date.now() > w.until || setting(k) === w.value) wanted.delete(k);
    if (S.phase === "signedOut" && dialog && dialog.kind !== "quit") dialog = null;
    draw();
    announce();
  } else if (m.type === "show") {
    menuOpen = false;
    dialog = null;
    errors.clear();
    notes.clear();
    pattern = "";
    if (m.page) page = m.page;
    else if (S) page = S.problems.length ? "attention" : "general";
    draw();
    app.querySelectorAll(".scroll").forEach((x) => (x.scrollTop = 0));
    app.focus(); // Tab starts at the top
    ui("rendered");
  } else if (m.type === "reply") {
    const f = replies.get(m.id);
    replies.delete(m.id);
    if (f) f(m);
  }
});

/** Screen readers hear a new status, not every file that is counted down. */
function announce() {
  const now = S.phase + S.status + S.problems.length;
  if (lastStatus && now !== lastStatus) live.textContent = clean(S.title);
  lastStatus = now;
}

// ---- Drawing

const SVG = "http://www.w3.org/2000/svg";

/** One element. `on...` are handlers, `key` keeps it the same element between two drawings, everything else is an attribute. */
function h(tag, props, ...kids) {
  const [name, ...classes] = tag.split(".");
  const el = name === "svg" || name === "use" ? document.createElementNS(SVG, name) : document.createElement(name);
  if (classes.length) el.setAttribute("class", classes.join(" "));
  el.handlers = {};
  for (const [k, v] of Object.entries(props || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k.startsWith("on")) el.handlers[k] = v;
    else if (k === "key") el.key = String(v);
    else if (k === "class") el.setAttribute("class", [...classes, v].join(" "));
    else if (k === "value" || k === "checked") el[k] = v;
    else el.setAttribute(k, v === true ? "" : String(v));
  }
  if (name === "input" || name === "select") el.wants = "checked" in props ? { checked: props.checked } : { value: props.value };
  for (const kid of kids.flat(Infinity)) if (kid || kid === 0) el.append(kid.nodeType ? kid : document.createTextNode(clean(kid)));
  if (name === "select") el.value = props.value;
  for (const k of Object.keys(el.handlers)) el[k] = call;
  return el;
}
function call(e) {
  const f = this.handlers["on" + e.type];
  if (f) return f(e);
}

/** Changes `old` into `fresh` in place, so that the focus, the scroll position and an open list stay. */
function morph(old, fresh) {
  for (const a of [...old.attributes]) if (!fresh.hasAttribute(a.name) && a.name !== "open" && a.name !== "tabindex") old.removeAttribute(a.name);
  for (const a of fresh.attributes) if (old.getAttribute(a.name) !== a.value) old.setAttribute(a.name, a.value);
  for (const k of Object.keys(old.handlers || {})) if (!fresh.handlers[k]) old[k] = null;
  old.handlers = fresh.handlers;
  for (const k of Object.keys(old.handlers || {})) old[k] = call;
  children(old, [...fresh.childNodes]);
  for (const [k, v] of Object.entries(fresh.wants || {})) if (old[k] !== v) old[k] = v;
}
function children(parent, fresh) {
  const same = (a, b) => a.nodeType === b.nodeType && a.nodeName === b.nodeName && a.key === b.key;
  let at = parent.firstChild;
  for (const f of fresh) {
    let o = at;
    while (o && !same(o, f)) o = f.key === undefined ? null : o.nextSibling;
    if (o) {
      while (at !== o) { const gone = at; at = at.nextSibling; gone.remove(); }
      at = o.nextSibling;
      if (o.nodeType === 3) { if (o.data !== f.data) o.data = f.data; } else morph(o, f);
    } else parent.insertBefore(f, at);
  }
  while (at) { const gone = at; at = at.nextSibling; gone.remove(); }
}

/** The app does not quit for an update while something is typed or asked here. (The Mac has rules of its own.) */
let held = null; // (Said once in any case: the page may have been loaded anew.)
function tellHeld() {
  const now = !!dialog || pattern.trim() !== "";
  if (mac || now === held) return;
  held = now;
  ui("holds", { on: now });
}

function draw() {
  if (!S) return;
  tellHeld();
  const views = { panel, settings, signIn };
  const had = document.activeElement;
  children(app, [views[view](), dialogBox()].filter(Boolean));
  const d = app.querySelector("dialog");
  if (d && !d.open) {
    d.showModal();
    const first = d.querySelector("[data-first]");
    if (first) first.focus();
  }
  // What had the focus is gone (a dismissed item, a removed name): Tab goes on from the page, not from nowhere.
  if (had && had !== document.body && !had.isConnected && document.activeElement === document.body) {
    const main = app.querySelector("main");
    main.tabIndex = -1;
    main.focus();
  }
}

// ---- Small parts

/** Control and text-direction characters can make "exe.gpj" out of "gpj.exe": they are shown as a box instead. */
function clean(s) {
  return String(s).replace(/[\u0000-\u0009\u000b-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/g, "\ufffd");
}
function icon(name, size = 16, cls = "") {
  const use = h("use", { href: "#" + name });
  return h("svg.i", { class: cls, width: size, height: size, "aria-hidden": "true" }, use);
}
function fileName(name, path) {
  const c = Array.from(clean(name).replace(/\n/g, "\ufffd"));
  const dot = c.lastIndexOf(".");
  let tail = dot > 0 && c.length - dot <= 8 ? c.length - dot : 0;
  if (c.length > 34) tail = Math.max(tail, 10);
  // (A name written from right to left: only its ending stays apart, and it is cut where it ends, on the left.)
  const rtl = /[\u0590-\u08ff\ufb1d-\ufdff\ufe70-\ufefc]/.test(name);
  if (rtl) tail = dot > 0 && c.length - dot <= 8 ? c.length - dot : 0;
  while (tail && c[c.length - tail] === " ") tail--; // (a gap there would look like two names)
  const cut = c.length - tail;
  return h("span.fn", { title: clean(path || name) }, h("span", rtl && { dir: "auto" }, c.slice(0, cut).join("")), h("span", null, c.slice(cut).join("")));
}
function button(key, label, cmd, o = {}) {
  const working = busy.has(key);
  const off = o.off || working;
  return h("button.btn", {
    type: "button", key: o.key || key, class: o.cls || "", "aria-label": o.name, title: o.title, "data-first": o.first,
    "aria-disabled": off ? "true" : null, "aria-busy": working ? "true" : null, "aria-haspopup": o.popup, "aria-expanded": o.expanded,
    onclick: () => { if (!off) typeof cmd === "function" ? cmd() : run(key, cmd, o.done); },
  }, working ? icon("spin", 16, "spin") : o.icon && icon(o.icon), label);
}
function error(key) {
  if (errors.has(key)) return h("div.err", { role: "alert", key: "err-" + key }, icon("warn"), h("span.tx", null, errors.get(key)));
  return notes.has(key) && h("div.err.info", { role: "status", key: "note-" + key }, icon("check"), h("span.tx", null, notes.get(key)));
}
const plural = (n, one, many) => `${num(n)} ${n === 1 ? one : many || one + "s"}`;
const site = (url) => String(url).replace(/^https:\/\//, "");
const num = (n) => Number(n).toLocaleString("en-US");
function size(n) {
  const u = ["bytes", "KB", "MB", "GB", "TB"];
  let i = 0;
  for (; n >= 1000 && i < 4; i++) n /= mac ? 1000 : 1024; // (as the engine's texts have it, and Finder)
  return `${i && n < 10 ? n.toFixed(1).replace(/\.0$/, "") : Math.round(n)} ${u[i]}`;
}
const speed = (n) => (n ? size(n) + "/s" : "No limit");
function left(s) {
  if (s < 60) return "Less than a minute left";
  if (s < 5400) return `About ${plural(Math.round(s / 60), "minute")} left`;
  return s < 172800 ? `About ${plural(Math.round(s / 3600), "hour")} left` : `About ${plural(Math.round(s / 86400), "day")} left`;
}
const clock = (t) => new Date(t * 1000).toLocaleTimeString("en-US", { hour: "numeric", minute: "2-digit" });
const againWaits = () => S.phase === "running" && S.signingInAgain;
const midnight = (days) => { const d = new Date(); return new Date(d.getFullYear(), d.getMonth(), d.getDate() + days).getTime() / 1000; };
function ago(t) {
  const s = Date.now() / 1000 - t;
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (t >= midnight(0)) return plural(Math.floor(s / 3600), "hour") + " ago";
  if (t >= midnight(-1)) return "yesterday";
  return "on " + new Date(t * 1000).toLocaleDateString("en-US", { month: "short", day: "numeric" });
}
function when(t, small) {
  const day = t >= midnight(0) ? "today" : t >= midnight(-1) ? "yesterday" : new Date(t * 1000).toLocaleDateString("en-US", { month: "short", day: "numeric", year: "numeric" });
  return (small ? day : day[0].toUpperCase() + day.slice(1)) + " at " + clock(t);
}

// ---- Tray panel

const LOOK = { upToDate: "c-ok", syncing: "c-sync", checking: "c-sync", paused: "c-pause", offline: "c-off", attention: "c-alert" };
const DONE = { uploaded: ["up", "Uploaded"], downloaded: ["down", "Downloaded"], deleted: ["trash", "Deleted"], renamed: ["note", "Renamed"], conflict: ["copies", "Two versions kept"],
  changed: ["note", "Changed"], kept: ["down", "Kept on this Mac"], cloudOnly: ["globe", "Only online again"], failed: ["warn", "Did not sync"] };
const WAITS = { upload: ["up", "Changed"], delete: ["trash", "Deleted"], rename: ["note", "Renamed"], change: ["note", "Changed"], pending: ["note", "Waiting"] };
const PROBLEM = { signIn: "person", conflict: "copies", uploadFailed: "upfail", heldRemovals: "trash", error: "warn" };

function fileRow(f, look, at, key) {
  const [img, word] = look || ["note", "Changed"];
  const text = (at ? `${word} ${ago(at)}` : word) + (f.text ? `: ${f.text}` : "");
  const inside = [icon(img, 16, "dim"), h("span.tx", null, fileName(f.name, f.path), h("small", f.text && { class: "few", title: clean(text) }, text))];
  // (The Mac's history has the names of files only: there is nothing to show then.)
  if (!f.path) return h("li.row.tr", { key }, inside);
  return h("li", { key }, h("button.row", { type: "button", onclick: () => run("panel", { cmd: "showItem", path: f.path }) }, inside));
}
function bar(label, done, total) {
  const known = total !== null && total > 0;
  return h("progress", { "aria-label": clean(label), max: known ? total : null, value: known ? Math.min(done, total) : undefined });
}

function pauseButton() {
  if (!can("pause")) return button("sync", "Sync now", { cmd: "syncNow" }, { icon: "refresh", off: S.status === "checking" });
  if (S.pause.on) return button("pause", "Resume", { cmd: "resume" }, { cls: "pri", icon: "play", key: "resume" });
  return h("div.pop", { key: "pop" }, button("pause", "Pause", () => openMenu(!menuOpen), { icon: "pause", popup: "menu", expanded: String(menuOpen) }),
    menuOpen && h("div.shade", { onclick: () => openMenu(false) }), menuOpen && pauseMenu());
}
function openMenu(open) {
  menuOpen = open;
  draw();
  const to = app.querySelector(open ? ".menu button" : "[aria-haspopup=menu]");
  if (to) to.focus();
}
function pauseMenu() {
  const tomorrow = () => { const d = new Date(); return Math.max(1, Math.round((new Date(d.getFullYear(), d.getMonth(), d.getDate() + 1, 8) - d) / 60000)); };
  const item = (label, minutes) => h("button", {
    type: "button", role: "menuitem", tabindex: "-1",
    onclick: () => { openMenu(false); run("pause", { cmd: "pause", minutes: minutes() }); },
  }, label);
  return h("div.menu", {
    role: "menu", "aria-label": "Pause syncing", key: "menu",
    onkeydown: (e) => {
      const all = [...app.querySelectorAll(".menu button")];
      const i = all.indexOf(document.activeElement);
      const to = { ArrowDown: i + 1, ArrowUp: i - 1, Home: 0, End: -1 }[e.key];
      if (to !== undefined) { all.at(to % all.length).focus(); e.preventDefault(); }
      else if (e.key === "Tab") { openMenu(false); e.preventDefault(); }
    },
  }, item("For 1 hour", () => 60), item("Until tomorrow", tomorrow), item("Until I resume", () => null));
}

/** Signing in again waits for the browser: its page once more, or stop. */
function againButtons() {
  return [button("again", "Open the page again", { cmd: "signInAgain" }, { key: "reopen" }), button("cancel", "Cancel", { cmd: "cancelSignIn" }, { key: "stop" })];
}

function panel() {
  const on = S.phase === "running";
  const failed = S.phase === "error";
  const out = S.phase === "signedOut" || S.phase === "signingIn";
  const body = [];
  const p = S.progress;
  const problems = on ? S.problems : [];
  const first = problems.find((x) => x.kind === "signIn");

  if (failed) body.push(h("p.say", null, (S.account ? "Cloud Sync could not start." : "The sign-in did not work.") + " If trying again does not help, the log in Settings says more."));
  if (on && S.pause.on) body.push(h("p.say", null, "Changes wait here until you resume. Files still download when you open them."));
  if (on && S.status === "offline") body.push(h("p.say", null, `Cloud Sync reconnects by itself. Files on ${PC} still open. Files that are only online have to wait.`));
  if (on && S.notice) body.push(h("p.say", { key: "notice" }, S.notice));
  if (againWaits()) {
    body.push(h("div.note", { key: "signin" }, h("b.wrap", null, "Finish in your browser"), h("p", null, "Approve Cloud Sync on the page that opened. Syncing goes on by itself then."),
      h("div.two", null, againButtons()), error("again"), error("cancel")));
  } else if (first) {
    body.push(h("div.note", { key: "signin" }, h("b.wrap", null, first.title), h("p", null, first.text),
      button("again", mac ? "Sign in…" : "Sign in again", { cmd: "signInAgain" }, { cls: "pri" }), error("again")));
  }
  const others = problems.filter((x) => x !== first);
  if (others.length) {
    body.push(h("ul.list", { key: "problems", "aria-label": "Needs attention" }, others.slice(0, 4).map((x) => h("li", { key: x.id },
      h("button.row", { type: "button", onclick: () => ui("openSettings", { page: "attention" }) },
        icon(PROBLEM[x.kind] || "warn", 16, "amb"),
        h("span.tx", null, h("span.one", { title: clean(x.title) }, x.title), h("small.one", null, x.text)),
        icon("chev", 12, "dim"))))));
    if (others.length > 4) body.push(h("p.more", null, `${num(others.length - 4)} more in Settings`));
  }
  const moving = on && p && S.transfers.length > 0 && !S.pause.on;
  if (moving) {
    const known = p.bytesTotal > 0;
    const files = !known && p.filesTotal > 0; // (the Mac counts files: macOS does not say how big all of them are)
    body.push(h("div.total", { key: "total" },
      h("div", null, h("b", null, known ? `${size(p.bytesDone)} of ${size(p.bytesTotal)}` : files ? `${num(p.filesDone)} of ${plural(p.filesTotal, "file")}` : plural(p.filesLeft, "file") + " left"),
        h("span.speed", null, icon("up", 12), h("span.vh", null, "Upload "), size(p.upBps) + "/s", icon("down", 12), h("span.vh", null, "Download "), size(p.downBps) + "/s")),
      files ? bar("All files", p.part, 1) : bar("All files", p.bytesDone, known ? p.bytesTotal : null)));
    const shown = S.transfers.slice(0, 3);
    body.push(h("ul.list", { key: "moving", "aria-label": "Files moving now" }, shown.map((t) => h("li.row.tr", { key: t.id },
      icon(t.direction === "up" ? "up" : "down", 16, "mv"),
      h("span.tx", null, fileName(t.name, t.path), bar(`${t.direction === "up" ? "Uploading" : "Downloading"} ${t.name}`, t.done, t.total),
        h("small", null, t.total === null ? size(t.done) : `${size(t.done)} of ${size(t.total)}`))))));
    const more = p.filesLeft - shown.length;
    if (more > 0) body.push(h("p.more", null, `${plural(more, "more file")} waiting`));
  } else if (on && S.waitingCount > 0) {
    const n = `${plural(S.waitingCount, "change")} waiting`;
    body.push(h("h2", null, S.title === n ? "Waiting" : n));
    const shown = S.waiting.slice(0, 5);
    body.push(h("ul.list", { key: "waiting" }, shown.map((f, i) => fileRow(f, WAITS[f.kind], f.since, (f.path || f.name) + i))));
    if (shown.length && S.waitingCount > shown.length) body.push(h("p.more", null, `${plural(S.waitingCount - shown.length, "more change")}`));
  }
  if (on) {
    body.push(h("h2", null, "Recent"));
    body.push(S.recent.length
      ? h("ul.list", { key: "recent" }, S.recent.slice(0, 20).map((f) => fileRow(f, DONE[f.kind], f.at, (f.path || f.name) + f.at + f.kind)))
      : h("p.say", null, "Nothing yet. Files you change or open show up here."));
  }

  // One thing that needs the user is the engine's title too. Here it is in the list below, with its name in full.
  const calls = on && S.status === "attention" && problems.length > 0 && !againWaits();
  const title = calls ? "Needs attention" : on && S.status === "checking" ? "Checking…" : S.title; // (one line: it comes and goes)
  // (The bytes that the subtitle counts while files move are below as well.)
  const sub = calls ? plural(problems.length, "thing") + " to look at"
    : moving && S.status === "syncing" ? (p.secondsLeft === null ? "" : left(p.secondsLeft)) : S.subtitle;
  let top = null;
  if (on && S.status === "offline" && !S.pause.on) top = button("sync", "Try again", { cmd: "syncNow" });
  else if (on) top = pauseButton();
  else if (failed) top = button("signIn", "Try again", { cmd: "signIn" }, { cls: "pri" });
  else if (out) top = button("signIn", "Sign in", () => ui("openSignIn"), { cls: "pri" });
  const look = failed ? "c-alert" : out ? "c-off" : on ? LOOK[S.status] || "c-alert" : null;
  const now = on && S.status === "upToDate" && can("pause") && button("sync", "", { cmd: "syncNow" }, { cls: "icon", icon: "refresh", name: "Check for changes now", title: "Check for changes now" });
  const wrong = ["pause", "sync", "panel", "signIn"].find((k) => errors.has(k) || notes.has(k));
  return h("main.panel", { key: "panel" },
    h("header", null, look ? icon(look, 36, look) : icon("spin", 32, "spin"),
      h("div.tx", null, h("h1", { title: title.length > 40 ? clean(title) : null }, title), sub && h("p", { title: sub.length > 60 ? clean(sub) : null }, sub)), now, top),
    h("div.body.scroll", { key: "body" }, body),
    wrong && h("div.bar", { key: "bar" }, h("div.line", null, error(wrong),
      h("button.btn.icon", { type: "button", "aria-label": "Close message", onclick: () => { errors.delete(wrong); notes.delete(wrong); draw(); } }, icon("x")))),
    h("footer", { key: "foot" },
      button("panel", "Open folder", { cmd: "openFolder" }, { cls: "quiet", icon: "folder", key: "folder", off: !on }),
      button("panel", "View online", { cmd: "openWeb" }, { cls: "quiet", icon: "globe", key: "web" }),
      button("settings", "Settings", () => ui("openSettings", { page: null }), { cls: "quiet", icon: "gear" }),
      S.can && S.can.menu && button("menu", "", () => ui("menu"), { cls: "icon", icon: "dots", name: "More", title: "Live Docs, uploads and more", popup: "menu" })));
}

// ---- Settings window

const PAGES = [["attention", "warn", "Needs attention"], ["general", "gear", "General"], ["blocked", "block", "Blocked files"], ["about", "refresh", "Updates and about"]];

function settings() {
  const title = PAGES.find((p) => p[0] === page)[2];
  const n = S.problems.length;
  return h("div.cols", { key: "settings" },
    h("nav", { "aria-label": "Settings" }, PAGES.map(([id, img, label]) => h("button.nav", {
      type: "button", key: id, "aria-current": id === page ? "page" : null,
      onclick: () => { page = id; errors.clear(); notes.clear(); draw(); app.querySelector(".main").scrollTop = 0; },
    }, icon(img), h("span.t", null, label), id === "attention" && n > 0 && h("span.badge", null, num(n), h("span.vh", null, n === 1 ? " item" : " items"))))),
    h("main.main.scroll", { key: "main-" + page, "aria-label": title }, h("h1", null, title), { attention, general, blocked, about }[page]()));
}
function card(img, title, text, right, key) {
  return h("div.card", { key }, typeof img === "string" ? icon(img, 20) : img, h("div.tx", null, h("span.wrap", null, title), text && h("small.wrap", null, text), key && error(key)), right);
}

function attention() {
  const waits = againWaits();
  if (!S.problems.length && !waits) return h("div.empty", null, icon("c-ok", 36), h("b", null, "All good"), h("p", null, "If something needs you, it shows up here."));
  const act = (p) => {
    const key = "p-" + p.id;
    const more = { cls: "pmain" + (p.kind === "signIn" ? " pri" : "") };
    if (p.action === "signInAgain") return button(key, mac ? "Sign in…" : "Sign in again", { cmd: "signInAgain" }, more);
    if (p.action === "showBoth") return button(key, "Show both", p.path ? { cmd: "showItem", path: p.path } : { cmd: "openFolder" }, more);
    if (p.action === "retry") return button(key, "Try again", { cmd: "retry", id: p.id }, more);
    if (p.action === "reviewRemovals") return button(key, "Review", () => review(key), { ...more, popup: "dialog" });
    return button(key, "Show log", { cmd: "openLog" }, more);
  };
  const again = waits && h("li.card.att", { key: "again" }, icon("person", 20, "amb"),
    h("div.tx", null, h("b.wrap", null, "Finish in your browser"), h("p", null, "Approve Cloud Sync on the page that opened. Syncing goes on by itself then."), error("again"), error("cancel")),
    h("div.acts", null, againButtons()));
  return h("ul.stack.gap", null, again, S.problems.filter((p) => !(waits && p.kind === "signIn")).map((p) => h("li.card.att", { key: p.id },
    icon(PROBLEM[p.kind] || "warn", 20, "amb"),
    h("div.tx", null, h("b.wrap", null, p.title), h("p", null, p.text), p.at && h("small", null, when(p.at)), error("p-" + p.id), error("d-" + p.id)),
    h("div.acts", null, act(p), p.canDismiss && button("d-" + p.id, "", { cmd: "dismiss", id: p.id }, { cls: "icon", icon: "x", name: "Dismiss: " + clean(p.title), title: "Dismiss" })))));
}

function setting(k) { return S.settings[k]; }
const shown = (k) => (wanted.has(k) && Date.now() < wanted.get(k).until ? wanted.get(k).value : setting(k));
/** `cmd` makes the command from the value. Changed again before the answer (keys held down): the last value is sent then. */
function change(k, value, cmd) {
  wanted.set(k, { value, until: Date.now() + 3000 });
  if (busy.has(k)) return draw();
  run(k, cmd(value), (r) => {
    const last = wanted.get(k);
    if (r.ok && r.value) notes.set(k, r.value);
    if (!r.ok) wanted.delete(k);
    else if (last && last.value !== value) change(k, last.value, cmd);
  });
  draw();
}
const LIMITS = [0, 262144, 524288, 1048576, 2097152, 5242880, 10485760, 20971520, 52428800];
function limit(k, label) {
  const now = shown(k);
  const all = LIMITS.includes(now) ? LIMITS : [...LIMITS, now].sort((a, b) => a - b);
  const both = (v) => ({ uploadLimit: shown("uploadLimit"), downloadLimit: shown("downloadLimit"), [k]: v });
  return h("span.pick", { key: k }, h("select", {
    "aria-label": label + " limit", value: String(now),
    onchange: (e) => change(k, Number(e.target.value), (v) => ({ cmd: "setLimits", upload: both(v).uploadLimit, download: both(v).downloadLimit })),
  }, all.map((v) => h("option", { value: String(v), key: v }, speed(v)))), icon("chevd", 12));
}
/** Settings that only the Mac app has: shown when they are in the state. */
function macSettings() {
  const names = shown("offlineNames");
  const files = shown("filesAtOnce");
  return [
    typeof names === "boolean" && card("note", "Keep all file and folder names on this Mac", "Browse every folder at once. Files still download only when you open them",
      h("label.tog", null, h("span", { "aria-hidden": "true" }, names ? "On" : "Off"), h("input", {
        type: "checkbox", role: "switch", "aria-label": "Keep all file and folder names on this Mac", checked: names,
        onchange: (e) => change("offlineNames", e.target.checked, (on) => ({ cmd: "setOfflineNames", on })),
      })), "offlineNames"),
    typeof files === "number" && card("copies", "Files at once", "Downloads and uploads at the same time. Fewer if the server struggles",
      h("span.pick", null, h("select", {
        "aria-label": "Files at once", value: String(files), onchange: (e) => change("filesAtOnce", Number(e.target.value), (count) => ({ cmd: "setFilesAtOnce", count })),
      }, Array.from({ length: 20 }, (_, i) => h("option", { value: String(i + 1), key: i }, i + 1))), icon("chevd", 12)), "filesAtOnce"),
    S.settings.connection && card("globe", "Connection", S.settings.connection),
  ].filter(Boolean);
}
function general() {
  const a = ["signedOut", "signingIn"].includes(S.phase) ? null : S.account;
  const name = a && (a.displayName || a.user);
  const start = shown("startAtLogin");
  const atLogin = mac ? "Open at login" : "Start when I sign in to Windows";
  let account;
  if (a) {
    const letters = clean(name).split(/[\s._@-]+/).filter(Boolean).slice(0, 2).map((w) => Array.from(w)[0]).join("").toUpperCase();
    account = card(h("span.av", { "aria-hidden": "true" }, letters), name, a.server ? `${a.user} on ${site(a.server)}` : a.user,
      can("signOut") ? button("signOut", S.phase === "signingOut" ? "Signing out…" : "Sign out", askSignOut, { off: S.phase !== "running", popup: "dialog" })
        : button("signOut", "Change account…", { cmd: "signInAgain" }), "signOut");
  } else account = card("person", S.phase !== "signingIn" ? "Not signed in" : can("browserSignIn") ? "Finish in your browser" : "Signing in…", `Sign in to see your online files in ${FILES}`, button("signIn", "Sign in", () => ui("openSignIn"), { cls: "pri" }), "signIn");
  return [
    h("h2", null, "Account"), account,
    h("h2", null, mac ? "This Mac" : "This PC"),
    h("div.stack", null,
      card("folder", "Sync folder", S.folder, button("folder", "Open", { cmd: "openFolder" }, { off: !a, name: "Open the sync folder" }), "folder"),
      card("refresh", "Check for changes", S.lastCheck ? "Last checked " + when(S.lastCheck, true) : "Not checked yet", button("sync", "Sync now", { cmd: "syncNow" }, { off: S.phase !== "running" || S.pause.on }), "sync"),
      card("power", atLogin, "Keeps your files up to date in the background",
        h("label.tog", null, h("span", { "aria-hidden": "true" }, start ? "On" : "Off"), h("input", {
          type: "checkbox", role: "switch", "aria-label": atLogin, checked: start,
          onchange: (e) => change("startAtLogin", e.target.checked, (on) => ({ cmd: "setStartAtLogin", on })),
        })), "startAtLogin"),
      ...macSettings()),
    can("limits") && h("h2", null, "Speed limits"),
    can("limits") && h("div.stack", null,
      card("up", "Upload", "Use a limit if video calls get choppy", limit("uploadLimit", "Upload"), "uploadLimit"),
      card("down", "Download", "Also applies to files you open", limit("downloadLimit", "Download"), "downloadLimit")),
  ];
}

function explain(p) {
  const plain = (s) => s && !/[*?/\\[\]]/.test(s);
  if (plain(p)) return "Any file or folder with this name";
  if (p[0] === "*" && plain(p.slice(1))) return "Names ending in " + p.slice(1);
  if (p.at(-1) === "*" && plain(p.slice(0, -1))) return "Names starting with " + p.slice(0, -1);
  const m = /^([^*?]+)\/\*\*\/([^*?/]+)$/.exec(p);
  if (m) return `Every ${m[2]} inside ${m[1]}`;
  return p.includes("/") ? "Paths that match this pattern" : "Names that match this pattern";
}
function blocked() {
  const list = S.settings.blocked;
  const add = () => {
    const p = pattern.trim();
    if (!p) { errors.set("add", "Type a file or folder name first."); draw(); return; }
    if (list.some((b) => b.pattern === p)) { errors.set("add", `“${clean(p)}” is on the list already.`); draw(); return; }
    run("add", { cmd: "addBlocked", pattern: p }, (r) => { if (r.ok) pattern = ""; });
  };
  return [
    h("p.lead", { key: "lead" }, `Files with these names stay on ${PC} and never upload.`),
    h("form.add", { key: "add", onsubmit: (e) => { e.preventDefault(); add(); } },
      h("input", { type: "text", "aria-label": "File or folder name to block", placeholder: "File or folder name, such as *.log", spellcheck: "false", autocomplete: "off", maxlength: "260",
        "aria-invalid": errors.has("add") ? "true" : null, value: pattern, oninput: (e) => { pattern = e.target.value; tellHeld(); if (errors.delete("add")) draw(); } }),
      button("add", "Add", add, { cls: "pri" })),
    error("add"),
    list.length
      ? h("ul.stack", { key: "list" }, list.map((b) => h("li.card.slim", { key: b.pattern },
        h("div.tx", null, h("span.mono", null, b.pattern), h("small.wrap", null, explain(b.pattern) + (b.isDefault ? ". On the list by default" : "")), error("b-" + b.pattern)),
        button("b-" + b.pattern, "", { cmd: "removeBlocked", pattern: b.pattern }, { cls: "icon", icon: "x", name: "Remove " + clean(b.pattern), title: "Remove" }))))
      : h("div.empty", { key: "none" }, h("b", null, "No blocked files"), h("p", null, "Everything in your sync folder uploads.")),
    h("p.foot", { key: "foot" }, button("text", "Edit as text", { cmd: "openBlocklistFile" }, { cls: "link" }), error("text")),
  ];
}

function about() {
  const u = S.update;
  const v = u.version ? "Version " + clean(u.version) : "A new version";
  const checked = u.checkedAt ? `, checked ${when(u.checkedAt, true)}` : "";
  const look = {
    upToDate: [icon("check", 20, "okc"), "You have the latest version", `Version ${S.version}${checked}`],
    checking: [icon("spin", 20, "spin"), "Checking for updates", `Version ${S.version}`],
    downloading: [icon("spin", 20, "spin"), "Downloading an update", v],
    waiting: [icon("down", 20, "mv"), u.version ? v + " is ready" : "An update is ready", `It installs when Cloud Sync has nothing left to send`],
    notInstalled: [icon("warn", 20, "amb"), `${v} could not be installed`, `You still have version ${S.version}`],
    installing: [icon("spin", 20, "spin"), "Installing the update", `${v}. Cloud Sync starts again by itself`],
    failed: [icon("warn", 20, "amb"), "The last update check did not work", `Version ${S.version}${checked}`],
    idle: [icon("refresh", 20), "Updates", `Version ${S.version}${checked}`],
  }[u.state] || [icon("refresh", 20), "Updates", `Version ${S.version}`];
  const wait = ["checking", "downloading", "installing"].includes(u.state);
  const auto = shown("autoUpdate");
  return [
    h("div.stack", null,
      card(look[0], look[1], u.text || look[2], button("update", "Check now", { cmd: "checkUpdate" }, { off: wait, name: "Check for updates now" }), "update"),
      // (Only an app that has this setting says it.)
      typeof auto === "boolean" && card("down", "Install updates automatically", "When no files are moving. Cloud Sync starts again by itself. Off: it asks first",
        h("label.tog", null, h("span", { "aria-hidden": "true" }, auto ? "On" : "Off"), h("input", {
          type: "checkbox", role: "switch", "aria-label": "Install updates automatically", checked: auto,
          onchange: (e) => change("autoUpdate", e.target.checked, (on) => ({ cmd: "setAutoUpdate", on })),
        })), "autoUpdate"),
      card("note", "What’s new", "Changes in each version", button("notes", "Read", { cmd: "openReleaseNotes" }, { icon: "ext", name: "Read what’s new in your browser" }), "notes")),
    h("h2", null, "About"),
    h("div.stack", null,
      card(h("span.tile", null, icon("c-ok", 24)), mac ? "Cloud Sync for Mac" : "Cloud Sync for Windows", `Version ${S.version}. Your online files in ${FILES}`),
      can("log") && card("folder", "Log file", "Useful when you report a problem", button("log", "Show log", { cmd: "openLog" }), "log"),
      card("power", "Quit Cloud Sync", mac ? "Changes from the server do not arrive until you open it again" : "Syncing stops until you start it again", button("quit", "Quit", () => { dialog = { kind: "quit" }; draw(); }, { popup: "dialog" }), "quit")),
  ];
}

// ---- Dialogs

function close() {
  const back = dialog && dialog.back;
  dialog = null;
  draw();
  const to = [...app.querySelectorAll("button")].find((b) => b.key === back);
  if (to) to.focus();
}
/** The engine writes the text: it knows what has not been sent yet. */
function askSignOut() {
  run("signOut", { cmd: "signOut", confirmed: false }, (r) => { if (r.ok) dialog = { kind: "signOut", text: r.value || "", back: "signOut" }; });
}
function review(key) {
  run(key, { cmd: "heldRemovals" }, (r) => {
    errors.delete("approve");
    if (!r.ok) {
      // Mostly: the first check after a start has not ended. Nothing is wrong, and nothing is removed meanwhile.
      errors.delete(key);
      dialog = { kind: "notYet", text: r.error, back: key };
      return;
    }
    try { dialog = { kind: "removals", ...JSON.parse(r.value), back: key }; } catch { dialog = null; errors.set(key, "There is nothing to review any more."); }
  });
}
function dialogBox() {
  if (!dialog) return null;
  const d = dialog;
  const box = (title, body, ...acts) => h("dialog.dlg", {
    key: "dlg-" + d.kind, "aria-labelledby": "dlg-title", "aria-describedby": "dlg-text", oncancel: (e) => { e.preventDefault(); close(); },
  }, h("h2", { id: "dlg-title" }, title), body, h("div.acts", null, acts));
  if (d.kind === "quit") {
    return box("Quit Cloud Sync?", h("p", { id: "dlg-text" }, mac ? "Cloud Sync does not look for changes on the server until you open it again."
      : "Changes are not sent until you start it again. Files that are only online do not open meanwhile."),
      button("quit", "Quit", { cmd: "quit" }, { key: "yes" }), button("no", "Cancel", close, { cls: "pri", first: true }));
  }
  if (d.kind === "signOut") {
    // The first line of the text may be the question itself.
    const [, title, text] = /^([^\n]+\?)\n+([^]+)$/.exec(d.text) || [null, "Sign out of Cloud Sync?", d.text];
    return box(title, h("div.text.scroll", { tabindex: "0", role: "group", "aria-label": "What signing out does" }, h("p", { id: "dlg-text" }, text), error("out")),
      button("out", "Sign out", { cmd: "signOut", confirmed: true }, { cls: "dan", done: (r) => r.ok && close() }), button("no", "Cancel", close, { cls: "pri", first: true }));
  }
  if (d.kind === "notYet") {
    return box("The list isn’t ready yet", h("p", { id: "dlg-text" }, d.text, S.pause.on && " Syncing is paused, so the server is not checked before you resume.", ` Nothing is removed from ${PC} meanwhile.`),
      button(d.back, "Try again", () => review(d.back), { cls: "pri", key: "retry", first: true }), button("no", "Close", close));
  }
  const n = d.count;
  const more = n - d.names.length;
  const old = errors.has("approve");
  return box(`Remove ${plural(n, "item")} from ${PC}?`, [
    h("p", { id: "dlg-text" }, `The server no longer has ${n === 1 ? "this item" : "these items"}. If you or someone else deleted ${n === 1 ? "it" : "them"} on purpose, remove ${n === 1 ? "it" : "them"} here too. If you are not sure, keep the files and check the server first. ${mac ? `Keeping them only puts this question off: it stays here, and what is deleted online later waits with it.` : `Files with changes that were never uploaded are kept either way.`}`),
    h("ul.names.scroll", { key: "names", tabindex: "0", "aria-label": "Names" }, d.names.map((x, i) => h("li", { key: i }, x)), more > 0 && h("li.dim", null, `and ${num(more)} more`)),
    error("approve"),
  ],
  old ? button("again", "Show the list again", () => { errors.delete("approve"); review(d.back); }, { key: "relist" })
    : button("approve", `Remove from ${PC}`, { cmd: "approveRemovals", token: d.token }, { cls: "dan", done: (r) => { if (!r.ok) return; if (r.value) notes.set(d.back, r.value); close(); } }),
  button("no", mac ? "Keep for now" : "Keep files", close, { cls: "pri", first: true }));
}

// ---- Sign-in window

function signIn() {
  const tile = h("span.tile.big", null, icon("c-ok", 44));
  const screen = (key, title, ...rest) => h("main.first.scroll", { key }, h("div.fin", null, tile, h("h1", null, title), rest));
  if (S.phase === "running") {
    return screen("done", "You’re signed in", h("p", null, `Your online files are in ${FILES} now, under Cloud Sync.`),
      button("folder", "Open the folder", { cmd: "openFolder" }, { cls: "pri wide", done: (r) => r.ok && ui("close") }), error("folder"),
      button("close", "Close", () => ui("close"), { cls: "link" }));
  }
  if (S.phase === "signingIn" && !can("browserSignIn")) {
    return screen("wait", "Signing in", h("div.waitl", { role: "status" }, icon("spin", 20, "spin"), h("span", null, "Asking the server")));
  }
  if (S.phase === "signingIn") {
    return screen("wait", "Finish in your browser", h("p", null, "Approve Cloud Sync on the page that just opened. This window continues by itself."),
      h("div.waitl", { role: "status" }, icon("spin", 20, "spin"), h("span", null, "Waiting for approval")), error("open"), error("cancel"),
      button("open", "Open the page again", { cmd: "signIn" }, { cls: "wide" }), button("cancel", "Cancel", { cmd: "cancelSignIn" }, { cls: "link" }));
  }
  if (S.phase === "starting" || S.phase === "signingOut") {
    return screen("busy", S.title, h("div.waitl", { role: "status" }, icon("spin", 20, "spin"), h("span", null, S.subtitle || "One moment")));
  }
  const failed = S.phase === "error";
  return screen("start", !failed ? "Welcome to Cloud Sync" : S.account ? "Cloud Sync could not start" : "The sign-in did not work",
    h("p", null, failed ? "If trying again does not help, the log in Settings says more." : `See your online files in ${FILES}. They download when you open them.`),
    S.server && h("dl", null, h("dt", null, "Server"), h("dd", null, site(S.server))),
    failed && !errors.has("signIn") && h("div.err", { role: "alert" }, icon("warn"), h("span.tx", null, S.subtitle || S.title)), error("signIn"),
    button("signIn", failed ? "Try again" : can("browserSignIn") ? "Sign in with your browser" : "Sign in…", { cmd: "signIn" }, { cls: "pri wide" }),
    failed ? button("settings", "Settings", () => ui("openSettings", { page: "about" }), { cls: "link" }) : h("small", null, can("browserSignIn") ? "Your password stays in the browser." : "With your username and an app password. It is kept in your keychain."));
}

// ---- Keys and clock

document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape" || dialog) return; // (a dialog closes itself)
  e.preventDefault();
  if (menuOpen) openMenu(false);
  else if (view === "panel" || view === "signIn") ui("close");
});
document.addEventListener("dragover", (e) => e.preventDefault());
document.addEventListener("drop", (e) => e.preventDefault());
// ("Reload" and the like. Windows turns that menu off by itself.)
if (mac) document.addEventListener("contextmenu", (e) => { if (!e.target.closest("input")) e.preventDefault(); });
setInterval(draw, 30000); // "2 min ago"
document.title = view === "panel" ? "Cloud Sync" : view === "signIn" ? "Sign in to Cloud Sync" : "Cloud Sync settings";
ui("ready");
