// Made-up states for the shared page, as the Windows app (ui_api.rs) and the Mac app (App/WindowState.swift) send them.
const now = () => Math.floor(Date.now() / 1000);
const at = (min) => now() - min * 60;
const MB = 1024 * 1024;

export const HOSTILE = [
  "<img src=x onerror=window.pwned=1>.jpg", "\"><script>window.pwned=1</script>.txt", "&lt;b&gt;bold&lt;/b&gt; &amp; 100%.md", "invoice\u202efdp.exe",
  "line one\nline two\r\t.txt", "javascript:window.pwned=1", "Final_final_presentation_deck_for_the_board_meeting_with_speaker_notes_and_all_the_appendices_🏗️👩‍👩‍👧_version_(2).pptx",
];
const LONG = "Quarterly_planning_workbook_".repeat(9) + ".pdf";

/** The scenes that make sense for the platform ("mac" or "windows"). */
export const names = (platform) => [
  "upToDate", "syncing", "waiting", "checking", "offline", "attention", "signedOut", "signingIn", "empty", "hostile", "long", "rtl", "many",
  ...(platform === "mac" ? ["refused", "uploading"] : ["paused", "signingInAgain", "starting", "signingOut", "error"]),
];

/** `held`: with removals that wait for the user. */
export function scene(name, platform, held = false) {
  const mac = platform === "mac";
  const path = (n) => (mac ? `Projects/${n}` : `Projects\\${n}`);
  // The Mac's history has no paths.
  const recent = (list) => list.map(([n, kind, m]) => ({ name: n, path: mac ? null : path(n), kind, at: at(m), ...(mac && { text: null }) }));
  const waiting = (list) => list.map(([n, kind, m]) => ({ name: n, path: m === null ? null : path(n), kind, since: m === null ? null : at(m) }));
  const s = {
    phase: "running", status: "upToDate", signingInAgain: false, title: "Up to date", subtitle: mac ? "Checked 2:14 PM" : "Checked at 2:14 PM",
    account: { user: "sam@example.com", displayName: mac ? null : "Sam Rivera", server: "cloud.example.com" }, server: "cloud.example.com",
    folder: mac ? "/Users/sam/Library/CloudStorage/CloudSync-CloudSync" : "C:\\Users\\Sam\\Cloud Sync", version: "4.6.0", lastCheck: at(1),
    pause: { on: false, until: null }, progress: { filesLeft: 0, bytesDone: 0, bytesTotal: 0, upBps: 0, downBps: 0, secondsLeft: null },
    transfers: [], waiting: [], waitingCount: 0,
    recent: recent([["Site plan.pdf", "uploaded", 2], ["Team offsite schedule.docx", "downloaded", 9],
      ["Quarterly planning workbook with regional forecasts and notes v12 final.xlsx", mac ? "changed" : "uploaded", 26], ["Logo pack.zip", "downloaded", 61],
      ["Old draft.txt", "deleted", 75], ["Meeting notes.md", mac ? "kept" : "renamed", 190], ["Invoice 0142.pdf", "uploaded", 1500], ["Budget 2027.xlsx", mac ? "cloudOnly" : "conflict", 1700]]),
    problems: [],
    settings: { startAtLogin: true, uploadLimit: mac ? 0 : 2 * MB, downloadLimit: 0,
      blocked: [["node_modules", true], ["*.tmp", true], ["~$*", true], ["Projects/**/dist", false], [mac ? ".DS_Store" : "Thumbs.db", true]].map(([pattern, isDefault]) => ({ pattern, isDefault })) },
    update: { state: "upToDate", version: null, checkedAt: at(12), text: null },
  };
  if (mac) {
    Object.assign(s.progress, { filesDone: 0, filesTotal: 0, part: 0 });
    Object.assign(s.settings, { offlineNames: true, filesAtOnce: 20, connection: "Direct" });
    s.update = { state: "idle", version: null, checkedAt: null, text: "Version 4.6.0. Cloud Sync looks for a new one every 30 minutes and installs it by itself" };
    s.notice = null;
    s.can = { pause: false, limits: false, signOut: false, browserSignIn: false, log: false, menu: true };
  }
  const head = (status, title, subtitle) => Object.assign(s, { status, title, subtitle });
  const problem = (id, kind, title, text, action, more = {}) => ({ id, kind, title, text, at: at(22), path: null, count: null, action, canDismiss: false, ...more });
  switch (name) {
    case "syncing":
      if (mac) {
        head("syncing", "Uploading 2 files, downloading 12", "↑ 4.4 MB/s   ↓ 1.2 MB/s");
        Object.assign(s.progress, { filesLeft: 14, filesDone: 34, filesTotal: 48, part: 0.72 });
      } else {
        head("syncing", "Syncing 14 files", "860 MB of 1.4 GB");
        Object.assign(s.progress, { filesLeft: 14, bytesDone: 860 * MB, bytesTotal: 1434 * MB, secondsLeft: 120 });
      }
      Object.assign(s.progress, { upBps: 4400000, downBps: 1200000 });
      s.transfers = [["Site survey video.mp4", "up", 212 * MB, 340 * MB], ["Quarterly planning workbook with regional forecasts and notes v12 final.xlsx", "up", 3 * MB, 9 * MB], ["Team offsite photos.zip", "down", 96 * MB, null]]
        .map(([n, direction, done, total], i) => ({ id: `t${i}`, name: n, path: path(n), direction, done, total }));
      break;
    case "uploading": // "Upload to Cloud…" of the Mac
      head("syncing", "Uploading 3 files", "↑ 4.4 MB/s   ↓ 0 KB/s");
      Object.assign(s.progress, { filesLeft: 3, filesDone: 4, filesTotal: 7, part: 0.6, upBps: 4400000 });
      s.transfers = [{ id: "sending", name: "DSC_0042.jpg", path: null, direction: "up", done: 30 * MB, total: 90 * MB }];
      break;
    case "waiting":
    case "paused":
      if (name === "paused") { head("paused", "Paused", "Until 4:00 PM"); s.pause = { on: true, until: at(-90) }; }
      else head("syncing", "3 changes waiting", "Not on the server yet. Cloud Sync tries again by itself.");
      s.waiting = waiting([["Floor plan rev C.dwg", "upload", 4], ["Client feedback.docx", mac ? "change" : "rename", 11], ["Scan 0031.pdf", mac ? "pending" : "delete", mac ? null : 15]]);
      s.waitingCount = 3;
      break;
    case "checking": head("checking", mac ? "Checking for changes…" : "Checking for changes", mac ? "cloud.example.com" : "Looking at 214 items"); break;
    case "offline":
      head("offline", "Offline", "Can’t reach the server");
      s.waiting = waiting([["Floor plan rev C.dwg", "upload", 4], ["Client feedback.docx", "upload", 11]]);
      s.waitingCount = 2;
      break;
    case "refused": // the Mac: what the server did not take, and the result of "Upload to Cloud…"
      s.recent = [{ name: "Read only.docx", path: null, kind: "failed", at: at(3), text: "The server does not allow this change (403)." }, ...s.recent];
      s.recent.unshift({ name: "notes.tmp", path: null, kind: "changed", at: at(5), text: "Only on this Mac: the name is blocked. Online it is still “notes.txt”." },
        { name: "Old plans", path: null, kind: "failed", at: at(6), text: "Not deleted: “Old plans/site/debug.log” in it is blocked, and stays online." },
        { name: "Budget.xlsx", path: null, kind: "failed", at: at(9), text: "The server did not allow the rename to “Shared/Budget 2027.xlsx”. The old name is back." });
      s.notice = "Upload done: 12 sent, 1 failed";
      break;
    case "attention":
    case "signingInAgain":
      if (name === "attention") head("attention", "4 things need your attention", "Your sign-in has expired");
      else { head("attention", "Sign in in your browser", "Waiting for your approval there."); s.signingInAgain = true; }
      s.problems = mac ? [
        problem("signIn", "signIn", "Sign in needed", "Syncing has stopped until you sign in. Your files on this Mac are safe.", "signInAgain", { at: null }),
        problem("macOS", "error", "macOS does not answer Cloud Sync", "The File Provider extension could not be found.", "retry", { at: null }),
        problem("localNetwork", "error", "Local Network blocked", "Turn on Cloud Sync in System Settings, Privacy & Security, Local Network. Then try again.", "retry", { at: null }),
        problem("quota", "uploadFailed", "Your online storage is full", "Files are waiting on this Mac. Make some space on the server, then try again.", "retry"),
        ...(name === "attention" && platform === "mac" && held ? [problem("removals", "heldRemovals", "1,284 items are no longer online", "Nothing is removed from this Mac until you decide. What is deleted online later waits too.", "reviewRemovals", { at: null, count: 1284 })] : []),
      ] : [
        problem("1", "signIn", "Your sign-in has expired", "Syncing has stopped until you sign in. Your files on this PC are safe.", "signInAgain"),
        problem("2", "conflict", "Two versions of Budget 2027.xlsx", "It was changed here and online at the same time, so both were kept.", "showBoth", { path: path("Budget 2027 (conflict).xlsx"), canDismiss: true }),
        problem("3", "uploadFailed", "Drone footage north side.mov didn’t upload", "Your online storage is full.", "retry", { canDismiss: true }),
        problem("4", "heldRemovals", "1,284 items were deleted online", "Nothing is removed from this PC until you decide.", "reviewRemovals", { count: 1284 }),
      ];
      break;
    case "signedOut":
    case "signingIn":
    case "error":
      s.phase = name;
      if (name === "signedOut") head("attention", "Signed out", mac ? "Sign in to see your files in Finder." : "Sign in to see your files in File Explorer.");
      else if (name === "error") head("attention", "Something went wrong", "Cloud Sync can’t move its old folder.");
      else head("checking", mac ? "Signing in…" : "Sign in in your browser", mac ? "Asking the server" : "Waiting for your approval there.");
      if (name !== "error") s.account = null;
      s.lastCheck = null;
      s.recent = [];
      break;
    case "starting":
    case "signingOut":
      s.phase = name;
      head("checking", name === "starting" ? "Starting…" : "Signing out…", "");
      s.recent = [];
      break;
    case "empty":
      Object.assign(s, { recent: [], lastCheck: null, subtitle: "Not checked yet" });
      s.settings.blocked = [];
      break;
    case "long":
      head("attention", LONG + " didn’t upload", "The server did not take it. " + "connection reset ".repeat(40));
      s.problems = [problem("1", "uploadFailed", s.title, s.subtitle, "retry", { canDismiss: !mac })];
      s.recent = recent([[LONG, "uploaded", 1], ["W".repeat(255), "downloaded", 2], ["資料".repeat(100), "renamed", 3]]);
      s.settings.blocked = [{ pattern: "W".repeat(260), isDefault: false }];
      s.account = { user: "u".repeat(120), displayName: mac ? null : "Maximiliana ".repeat(12), server: "cloud.example.com" };
      s.folder = mac ? `/Users/${"sam".repeat(60)}/Cloud Sync` : `C:\\Users\\${"Sam".repeat(60)}\\Cloud Sync`;
      s.update.text = "Could not check for updates: " + "https://api.example.com/".repeat(12);
      if (mac) { s.notice = LONG; s.recent.unshift({ name: LONG, path: null, kind: "failed", at: at(1), text: "refused ".repeat(60) }); }
      break;
    case "rtl":
      s.recent = recent([["תוכנית עבודה שנתית.pdf", "uploaded", 2], ["תוכנית עבודה שנתית מפורטת לכל המחלקות והסניפים בארץ ובחוץ לארץ.pdf", "uploaded", 3], ["ميزانية المشروع ٢٠٢٧.xlsx", "downloaded", 5], ["Budget תקציב 2027.xlsx", "uploaded", 9]]);
      break;
    case "many":
      head("attention", "200 things need your attention", "File 1.pdf didn’t upload");
      s.problems = Array.from({ length: 200 }, (_, i) => problem(String(i), "uploadFailed", `File ${i}.pdf didn’t upload`, "Your online storage is full.", "retry"));
      s.recent = recent(Array.from({ length: 50 }, (_, i) => [`File ${i}.pdf`, "uploaded", i]));
      s.settings.blocked = Array.from({ length: 2000 }, (_, i) => ({ pattern: `*.ext${i}`, isDefault: false }));
      s.waitingCount = 54321;
      break;
    case "hostile":
      head("attention", "Needs attention " + HOSTILE[0], HOSTILE[1]);
      s.account = { user: HOSTILE[1], displayName: HOSTILE[0], server: HOSTILE[2] };
      s.recent = recent(HOSTILE.map((n) => [n, "uploaded", 3]));
      s.waiting = waiting(HOSTILE.map((n) => [n, "upload", 3]));
      s.waitingCount = 1234567;
      s.settings.blocked = HOSTILE.map((pattern) => ({ pattern, isDefault: false }));
      s.update.text = HOSTILE[0];
      s.problems = HOSTILE.map((n, i) => problem(i + n, "error", n, "Error: " + n, "retry", { path: path(n) }));
      if (mac) { s.notice = HOSTILE[0]; s.settings.connection = HOSTILE[1]; s.recent[0] = { ...s.recent[0], kind: "failed", text: HOSTILE[1] }; }
      break;
  }
  return s;
}
