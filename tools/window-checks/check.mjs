// Checks the shared page (windows/ui) as the Mac app and as the Windows app show it.
//   node tools/window-checks/check.mjs                         both
//   node tools/window-checks/check.mjs --same-as <folder>      and: for Windows it draws exactly what the page in <folder> draws
import { start, open, ORIGIN } from "./browser.mjs";
import { scene, names, HOSTILE } from "./scenes.mjs";

let good = 0, bad = 0;
const ok = (what, yes, more = "") => { if (yes) good++; else { bad++; console.log("FAILED:", what, typeof more === "string" ? more.slice(0, 600) : JSON.stringify(more)?.slice(0, 600)); } };
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const text = "document.getElementById('app').textContent";
const attr = (label, a) => `[...document.querySelectorAll('#app button')].find(b=>(b.getAttribute('aria-label')||b.textContent)===${JSON.stringify(label)})?.getAttribute('${a}')`;
const PAGES = ["attention", "general", "blocked", "about"];
const browser = await start();

async function locked(w, platform) {
  for (const [what, js, want] of [
    ["innerHTML is refused", "(()=>{try{document.body.innerHTML='<b>x</b>';return 'taken'}catch(e){return e.name}})()", "TypeError"],
    ["a script element does not run", "(()=>{try{const s=document.createElement('script');s.textContent='window.pwned=2';document.body.append(s)}catch{}return String(window.pwned)})()", "undefined"],
    ["no network", "fetch('https://example.com').then(()=>'open',()=>'closed')", "closed"],
    ["no other bundled file", "fetch('/app.js').then(()=>'open',()=>'closed')", "closed"],
    ["no picture from elsewhere", "new Promise(r=>{const i=new Image();i.onload=()=>r('open');i.onerror=()=>r('closed');i.src='https://example.com/x.png'})", "closed"],
  ]) { const r = await w.eval(js); ok(`${platform}: ${what}`, r === want, r); }
  ok(`${platform}: nothing but the three files was asked for`, w.asked.every((u) => u.startsWith(ORIGIN + "/")), w.asked);
}

/** Names from files and servers stay text, everywhere. */
async function hostile(w, platform, view, page) {
  await w.scene(scene("hostile", platform), page);
  const r = await w.eval(`(()=>{const a=document.getElementById('app');return {pwned:window.pwned===undefined,tags:[...new Set([...a.querySelectorAll('*')].map(e=>e.localName))],text:a.textContent,on:[...a.querySelectorAll('*')].some(e=>[...e.attributes].some(x=>/^on|^style$|^src/.test(x.name)))}})()`);
  const where = `${platform} ${view} ${page || ""}`;
  ok(`${where}: nothing ran`, r.pwned);
  ok(`${where}: no elements from names`, !r.tags.some((t) => ["img", "script", "iframe", "a", "object", "b1"].includes(t)), r.tags);
  ok(`${where}: no handlers, styles or sources`, !r.on);
  ok(`${where}: no direction or control characters`, !/[\u0000-\u0009\u000b-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/.test(r.text));
  if (page !== "about") ok(`${where}: names are shown as written`, r.text.includes(page === "general" ? HOSTILE[1] : HOSTILE[0]), r.text);
}

/** Everything that can be used has a name for a screen reader. */
async function named(w, where) {
  const { nodes } = await w.dev("Accessibility.getFullAXTree", {});
  const bare = nodes.filter((n) => !n.ignored && ["button", "switch", "combobox", "textbox", "progressbar", "dialog", "menuitem"].includes(n.role?.value) && !n.name?.value);
  ok(`${where}: names for screen readers`, nodes.length > 10 && !bare.length, bare);
}

async function fits(w, where) {
  const r = await w.eval("[...document.querySelectorAll('#app *')].filter(e=>!e.closest('.vh')&&!e.closest('.fn')&&!e.closest('svg')&&(e.getBoundingClientRect().right>innerWidth+1||e.scrollWidth>e.clientWidth+1&&getComputedStyle(e).display!=='inline'&&!e.matches('.one,.fn,.tx,input,select')&&e.clientWidth>0)).map(e=>e.className+' '+e.localName).slice(0,5)");
  ok(`${where} fits`, !r.length, r);
}

async function both(platform) {
  const windows = { panel: await open(browser, { platform, view: "panel", width: 360, height: 484 }), settings: await open(browser, { platform, view: "settings" }), signIn: await open(browser, { platform, view: "signIn", width: 440, height: 496 }) };
  const { panel: p, settings: s, signIn: i } = windows;
  ok(`${platform}: the look of the platform`, (await p.eval("document.documentElement.classList.contains('mac')")) === (platform === "mac"));

  await hostile(p, platform, "panel");
  for (const page of PAGES) await hostile(s, platform, "settings", page);
  await s.scene(scene("upToDate", platform), "general");
  await locked(s, platform);

  // Every state, in every window: no error, no word of the other system, nothing wider than the window.
  const wrong = platform === "mac" ? /\bPC\b|File Explorer|Windows|undefined|null|NaN|Invalid/ : /\bMac\b|Finder|macOS|undefined|null|NaN|Invalid/;
  for (const name of names(platform)) {
    for (const [view, w, sizes, pages] of [["panel", p, [360], [null]], ["settings", s, [440, 880], PAGES], ["signIn", i, [440], [null]]]) {
      for (const page of pages) {
        await w.scene(scene(name, platform), page);
        const t = await w.eval(text);
        ok(`${platform} ${name} ${view} ${page || ""}: its own words`, !wrong.test(t), t.match(wrong)?.[0] + " in " + t);
        for (const width of sizes) { await w.size(width, view === "panel" ? 484 : 500); await fits(w, `${platform} ${name} ${view} ${page || ""} ${width}`); }
      }
    }
  }
  await s.size(880, 608);
  for (const page of PAGES) { await s.scene(scene("attention", platform), page); await named(s, `${platform} ${page}`); }
  for (const name of ["syncing", "attention", "upToDate"]) { await p.scene(scene(name, platform)); await named(p, `${platform} panel ${name}`); }

  const sends = async (name, w, page, label, want) => {
    await w.scene(scene(name, platform), page);
    await w.click(label);
    ok(`${platform}: ${label} (${name})`, same(w.said, [want]), w.said);
  };
  await sends("upToDate", p, null, "Open folder", { cmd: "openFolder" });
  await sends("upToDate", p, null, "View online", { cmd: "openWeb" });
  await sends("offline", p, null, "Try again", { cmd: "syncNow" });
  await sends("upToDate", s, "general", "Open the sync folder", { cmd: "openFolder" });
  await sends("upToDate", s, "general", "Sync now", { cmd: "syncNow" });
  await sends("upToDate", s, "blocked", "Remove *.tmp", { cmd: "removeBlocked", pattern: "*.tmp" });
  await sends("upToDate", s, "blocked", "Edit as text", { cmd: "openBlocklistFile" });
  await sends("upToDate", s, "about", "Check for updates now", { cmd: "checkUpdate" });
  await sends("upToDate", s, "about", "Read what’s new in your browser", { cmd: "openReleaseNotes" });
  await sends("upToDate", i, null, "Open the folder", { cmd: "openFolder" });
  ok(`${platform}: the sign-in window closes after it`, i.ui.some((m) => m.ui === "close"), i.ui);

  // Quit asks first; Esc and Cancel keep the app.
  await s.scene(scene("upToDate", platform), "about");
  await s.click("Quit");
  ok(`${platform}: Cancel is the main button`, (await s.eval("document.activeElement.textContent")) === "Cancel" && !s.said.length);
  await s.key("Escape", 27);
  ok(`${platform}: Esc closes the question`, (await s.eval("document.querySelector('dialog')===null")) && !s.said.length);
  await s.click("Quit");
  await s.eval("[...document.querySelectorAll('dialog button')].find(b=>b.textContent==='Quit').click();0");
  await s.quiet();
  ok(`${platform}: Quit`, same(s.said, [{ cmd: "quit" }]), s.said);

  // The windows ask the app for each other, and Esc closes the panel.
  await p.scene(scene("attention", platform));
  await p.click("Settings");
  ok(`${platform}: Settings`, same(p.ui, [{ ui: "openSettings", page: null }]), p.ui);
  await p.scene(scene("signedOut", platform));
  await p.click("Sign in");
  ok(`${platform}: the panel opens the sign-in window`, same(p.ui, [{ ui: "openSignIn" }]), p.ui);
  await p.key("Escape", 27);
  ok(`${platform}: Esc closes the panel`, p.ui.at(-1).ui === "close", p.ui);
  await p.scene(scene("upToDate", platform));
  await p.key("Tab", 9);
  ok(`${platform}: Tab starts at the top`, (await p.eval("!!document.activeElement.closest('header')")) === true);

  // A setting that is on its way, one that fails, one with a notice.
  await s.scene(scene("upToDate", platform), "general");
  s.answer = (c) => { if (c.cmd === "setStartAtLogin") s.state.settings.startAtLogin = c.on; return {}; };
  await s.eval("document.querySelector('[role=switch]').click();0");
  await s.quiet();
  ok(`${platform}: start at login`, same(s.said, [{ cmd: "setStartAtLogin", on: false }]) && !(await s.eval("document.querySelector('[role=switch]').checked")), s.said);
  s.answer = () => ({ error: "It was not allowed." });
  await s.eval("document.querySelector('[role=switch]').click();0");
  await s.quiet();
  ok(`${platform}: a failed change goes back and says why`, same(await s.eval("[document.querySelector('[role=switch]').checked,document.querySelector('[role=alert]').textContent]"), [false, "It was not allowed."]));
  s.answer = () => ({ value: "It needs your approval." });
  await s.eval("document.querySelector('[role=switch]').click();0");
  await s.quiet();
  ok(`${platform}: a notice about a setting is shown`, (await s.eval("document.querySelector('main [role=status]')?.textContent")) === "It needs your approval.");
  s.answer = () => ({});

  await s.scene(scene("upToDate", platform), "blocked");
  await s.eval("document.querySelector('.add input').focus();0");
  await s.dev("Input.insertText", { text: "*.bak" });
  await s.key("Enter", 13);
  await s.quiet();
  ok(`${platform}: add a name with Enter`, same(s.said, [{ cmd: "addBlocked", pattern: "*.bak" }]) && (await s.eval("document.querySelector('.add input').value")) === "", s.said);

  // A new state keeps the focus and the scroll position.
  await p.scene(scene("upToDate", platform));
  await p.eval("document.querySelector('footer button').focus();window.el=document.activeElement;document.querySelector('.body').scrollTop=20;0");
  const st = scene("upToDate", platform);
  st.recent.unshift({ ...st.recent[0], name: "New.txt" });
  await p.tell(st);
  ok(`${platform}: a new state keeps focus and scroll position`, same(await p.eval("[document.activeElement===window.el,document.querySelector('.body').scrollTop,document.querySelector('.fn').textContent]"), [true, 20, "New.txt"]));

  // The page is loaded again after its process ended: the state, then what to show.
  await s.load();
  await s.scene(scene("syncing", platform), "general");
  ok(`${platform}: the page starts again`, (await s.eval("document.querySelector('h1').textContent")) === "General");
  for (const [view, w] of Object.entries(windows)) ok(`${platform} ${view}: no errors, only messages of the right kind`, !w.errors.length && !w.bad.length, [w.errors, w.bad]);
  return windows;
}

try {
  // ---- The Mac
  const m = await both("mac");
  const { panel: p, settings: s, signIn: i } = m;
  const see = async (w, name, page) => { await w.scene(scene(name, "mac"), page); return w.eval(text); };
  for (const name of names("mac")) {
    const t = await see(p, name);
    ok(`mac panel ${name}: no pause`, !/Pause|Resume/.test(t), t);
    ok(`mac panel ${name}: the menu can be reached`, (await p.eval(attr("More", "aria-haspopup"))) === "menu");
  }
  const general = await see(s, "upToDate", "general");
  ok("mac: no speed limits, no sign-out", !/Speed limits|Sign out|No limit/.test(general), general);
  ok("mac: its own settings", ["Open at login", "Keep all file and folder names on this Mac", "Files at once", "ConnectionDirect", "This Mac", "/Users/sam/Library"].every((x) => general.includes(x)), general);
  ok("mac: no log to show", !/Log file|Show log/.test(await see(s, "upToDate", "about")));
  ok("mac: about", /Cloud Sync for Mac.*in Finder/.test(await s.eval(text)));
  const go = async (w, name, page, label, want) => { await w.scene(scene(name, "mac"), page); await w.click(label); ok(`mac: ${label} (${name})`, same(w.said, [want]), w.said); };
  await go(p, "upToDate", null, "Sync now", { cmd: "syncNow" });
  await go(p, "syncing", null, "Sync now", { cmd: "syncNow" });
  await go(p, "attention", null, "Sign in…", { cmd: "signInAgain" });
  await go(s, "attention", "attention", "Sign in…", { cmd: "signInAgain" });
  await go(s, "attention", "attention", "Try again", { cmd: "retry", id: "macOS" });
  await go(s, "upToDate", "general", "Change account…", { cmd: "signInAgain" });
  await go(i, "signedOut", null, "Sign in…", { cmd: "signIn" });
  await s.scene(scene("attention", "mac", true), "attention");
  s.answer = (c) => (c.cmd === "heldRemovals" ? { value: JSON.stringify({ count: 1284, names: HOSTILE, token: "t1" }) } : {});
  await s.click("Review");
  const ask = await s.eval("document.querySelector('dialog').textContent");
  ok("mac: held removals are asked about, with their names", /from this Mac\?/.test(ask) && ask.includes(HOSTILE[0]) && /1,277 more/.test(ask) && !/\bPC\b/.test(ask) && (await s.eval("window.pwned===undefined")), ask);
  ok("mac: keeping is the main button, and promises no more than to ask again", (await s.eval("document.activeElement.textContent")) === "Keep for now" && /only puts this question off/.test(ask) && !/kept either way/.test(ask), ask);
  await s.click("Remove from this Mac");
  ok("mac: the user agrees to exactly this list", same(s.said, [{ cmd: "heldRemovals" }, { cmd: "approveRemovals", token: "t1" }]) && (await s.eval("document.querySelector('dialog')===null")), s.said);
  s.answer = (c) => (c.cmd === "heldRemovals" ? { error: "No removals are waiting for you right now." } : {});
  await s.scene(scene("attention", "mac", true), "attention");
  await s.click("Review");
  ok("mac: no list yet", /isn’t ready yet/.test(await s.eval("document.querySelector('dialog').textContent")));
  await s.key("Escape", 27);
  s.answer = () => ({});
  await p.scene(scene("checking", "mac"));
  await p.click("Sync now");
  ok("mac: no second check during a check", !p.said.length, p.said);
  await p.scene(scene("upToDate", "mac"));
  await p.click("More");
  ok("mac: More asks for the menu", same(p.ui, [{ ui: "menu" }]) && !p.said.length, p.ui);
  await p.scene(scene("upToDate", "mac"));
  ok("mac: a file of the history has no path and is no button", (await p.eval("document.querySelectorAll('.body button').length")) === 0);
  await p.scene(scene("waiting", "mac"));
  await p.eval("document.querySelector('.body button.row').click();0");
  await p.quiet();
  ok("mac: a waiting file is shown in Finder", same(p.said, [{ cmd: "showItem", path: "Projects/Floor plan rev C.dwg" }]), p.said);
  ok("mac: what waits without a time", /Scan 0031\.pdfWaiting/.test(await p.eval(text)), await p.eval(text));
  await p.scene(scene("syncing", "mac"));
  ok("mac: files are counted, with a bar", same(await p.eval("[document.querySelector('.total b').textContent,document.querySelector('.total progress').value]"), ["34 of 48 files", 0.72]));
  const refused = await see(p, "refused");
  ok("mac: what the server refused, and the result of an upload", refused.includes("Did not sync 3 min ago: The server does not allow this change (403).") && refused.includes("Upload done: 12 sent, 1 failed"), refused);
  ok("mac: only on this Mac, refused deletions and renames, each with the item", ["notes.tmp", "Only on this Mac: the name is blocked. Online it is still “notes.txt”", "Old plans", "“Old plans/site/debug.log” in it is blocked", "The old name is back"].every((x) => refused.includes(x)), refused);
  ok("mac: their sentences can be read, not cut", await p.eval("[...document.querySelectorAll('.few')].length===4&&[...document.querySelectorAll('.few')].every(e=>e.scrollHeight<=e.clientHeight+1)"));
  const welcome = await see(i, "signedOut");
  ok("mac: the sign-in goes on in the app's own dialog", /app password/.test(welcome) && !/browser/.test(welcome) && (await i.eval("document.querySelector('input')===null")), welcome);
  const wait = await see(i, "signingIn");
  ok("mac: a login is checked", /Signing in/.test(wait) && !/browser|Cancel/.test(wait) && (await i.eval("document.querySelectorAll('button').length")) === 0, wait);
  await s.scene(scene("upToDate", "mac"), "general");
  s.answer = (c) => { if (c.cmd === "setFilesAtOnce") s.state.settings.filesAtOnce = c.count; if (c.cmd === "setOfflineNames") s.state.settings.offlineNames = c.on; return {}; };
  await s.eval("(()=>{const e=document.querySelector('select');for(const v of ['3','4','5']){e.value=v;e.dispatchEvent(new Event('change',{bubbles:true}))}})();0");
  await s.quiet();
  ok("mac: the last of quick changes is set", same(s.said.at(-1), { cmd: "setFilesAtOnce", count: 5 }) && s.state.settings.filesAtOnce === 5, s.said);
  s.said.length = 0;
  await s.eval("document.querySelectorAll('[role=switch]')[1].click();0");
  await s.quiet();
  ok("mac: keep all names", same(s.said, [{ cmd: "setOfflineNames", on: false }]), s.said);
  ok("mac: no browser menu", (await s.eval("document.querySelector('h1').dispatchEvent(new MouseEvent('contextmenu',{bubbles:true,cancelable:true}))")) === false);
  ok("mac: but one in a box for text", await s.eval("(()=>{document.querySelectorAll('.nav')[2].click();return document.querySelector('.add input').dispatchEvent(new MouseEvent('contextmenu',{bubbles:true,cancelable:true}))})()"));
  // Enough contrast (WCAG AA, 4.5) for text in both looks.
  for (const dark of [false, true]) {
    await p.look(dark);
    const low = await p.eval(`(()=>{const c=getComputedStyle(document.documentElement);const l=(v)=>{const h=c.getPropertyValue(v).trim().slice(1);const f=h.length===3?[...h].map(x=>x+x):h.match(/../g);const [r,g,b]=f.map(x=>parseInt(x,16)/255).map(x=>x<=.03928?x/12.92:((x+.055)/1.055)**2.4);return .2126*r+.7152*g+.0722*b};
      const r=(a,b)=>{const [x,y]=[l(a),l(b)].sort((p,q)=>q-p);return (x+.05)/(y+.05)};
      return [['--ink','--bg'],['--sub','--bg'],['--sub','--card'],['--sub','--hover'],['--dan','--bg'],['--blue','--bg'],['--prii','--pri'],['--prii','--prih'],['--ink','--note']].map(([a,b])=>[a,b,r(a,b)]).filter(x=>x[2]<4.5)})()`);
    ok(`mac: contrast, ${dark ? "dark" : "light"}`, !low.length, low);
  }
  await p.look(false);

  // ---- Windows
  const w = await both("windows");
  const { panel: wp, settings: ws, signIn: wi } = w;
  await wp.scene(scene("upToDate", "windows"));
  ok("windows: Pause and the check button are there, More is not", same(await wp.eval("[...document.querySelectorAll('header button, footer button')].map(b=>b.getAttribute('aria-label')||b.textContent)"), ["Check for changes now", "Pause", "Open folder", "View online", "Settings"]));
  await wp.click("Pause");
  await wp.click("For 1 hour");
  ok("windows: pause for an hour", same(wp.said, [{ cmd: "pause", minutes: 60 }]), wp.said);
  await ws.scene(scene("upToDate", "windows"), "general");
  const g = await ws.eval(text);
  ok("windows: limits and sign-out are there, the Mac's settings are not", g.includes("Speed limits") && g.includes("Sign out") && !/Files at once|Connection|Keep all/.test(g), g);
  const go2 = async (win, name, page, label, want) => { await win.scene(scene(name, "windows"), page); await win.click(label); ok(`windows: ${label} (${name})`, same(win.said, [want]), win.said); };
  await go2(wp, "paused", null, "Resume", { cmd: "resume" });
  ws.answer = () => ({ value: JSON.stringify({ count: 2, names: ["a", "b"], token: "t" }) });
  await go2(ws, "attention", "attention", "Review", { cmd: "heldRemovals" });
  const askW = await ws.eval("document.querySelector('dialog').textContent");
  ok("windows: the question about removals as before", /from this PC\?/.test(askW) && /are kept either way\./.test(askW) && /Keep files$/.test(askW), askW);
  ws.answer = () => ({});
  await go2(ws, "attention", "attention", "Dismiss: Two versions of Budget 2027.xlsx", { cmd: "dismiss", id: "2" });
  await go2(ws, "upToDate", "general", "Sign out", { cmd: "signOut", confirmed: false });
  await go2(ws, "upToDate", "about", "Show log", { cmd: "openLog" });
  await go2(wi, "signedOut", null, "Sign in with your browser", { cmd: "signIn" });
  await go2(wi, "signingIn", null, "Cancel", { cmd: "cancelSignIn" });

  // ---- For Windows nothing has changed
  const at = process.argv.indexOf("--same-as");
  if (at > 0) {
    const drawn = "document.getElementById('app').innerHTML";
    const looks = "[...document.querySelectorAll('#app, #app *')].map(e=>{const c=getComputedStyle(e),r=e.getBoundingClientRect();return [e.localName,r.x,r.y,r.width,r.height,c.font,c.color,c.backgroundColor,c.borderRadius,c.padding].join('|')}).join('\\n')";
    for (const [view, win, width, height] of [["panel", wp, 360, 484], ["settings", ws, 880, 608], ["signIn", wi, 440, 496]]) {
      const old = await open(browser, { platform: "windows", view, width, height, folder: process.argv[at + 1] });
      await win.size(width, height);
      await win.load(); // (as fresh as the other one: a used window keeps a tabindex where the focus was)
      for (const dark of [false, true]) {
        await old.look(dark); await win.look(dark);
        for (const name of names("windows")) for (const page of view === "settings" ? PAGES : [null]) {
          const st = scene(name, "windows");
          await old.scene(st, page); await win.scene(st, page);
          ok(`windows ${name} ${view} ${page || ""} ${dark ? "dark" : "light"}: the same elements`, (await old.eval(drawn)) === (await win.eval(drawn)));
          ok(`windows ${name} ${view} ${page || ""} ${dark ? "dark" : "light"}: the same place and look`, (await old.eval(looks)) === (await win.eval(looks)));
        }
      }
      await old.close();
    }
  }
} catch (e) {
  bad++;
  console.log("FAILED: the checks ended early:", e.stack);
} finally {
  await browser.stop();
}
console.log(`${good} checks passed, ${bad} failed`);
process.exitCode = bad ? 1 : 0;
