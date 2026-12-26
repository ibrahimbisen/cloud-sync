// Pictures of the Mac mode, light and dark:  node tools/window-checks/pictures.mjs <folder>
// (Drawn by Edge or Chrome: the font is the PC's, on a Mac it is San Francisco. No title bar.)
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { start, open } from "./browser.mjs";
import { scene } from "./scenes.mjs";

const to = process.argv[2] || "pictures";
mkdirSync(to, { recursive: true });
const browser = await start();
try {
  for (const dark of [false, true]) {
    const save = async (w, name) => writeFileSync(join(to, `${dark ? "dark" : "light"}-${name}.png`), await w.picture());
    const p = await open(browser, { platform: "mac", view: "panel", width: 360, height: 484, dark });
    for (const n of ["upToDate", "syncing", "uploading", "waiting", "checking", "offline", "attention", "refused", "signedOut", "hostile", "long", "rtl"]) { await p.scene(scene(n, "mac")); await save(p, `panel-${n}`); }
    const s = await open(browser, { platform: "mac", view: "settings", dark });
    for (const page of ["attention", "general", "blocked", "about"]) { await s.scene(scene("attention", "mac"), page); await save(s, `settings-${page}`); }
    await s.click("Quit");
    await save(s, "settings-quit");
    s.answer = () => ({ value: JSON.stringify({ count: 1284, names: Array.from({ length: 200 }, (_, i) => `Projects/2024/Drawing ${i + 1}.dwg`), token: "t" }) });
    await s.scene(scene("attention", "mac", true), "attention");
    await s.click("Review");
    await save(s, "settings-removals-question");
    await s.scene(scene("signedOut", "mac"), "general");
    await save(s, "settings-signed-out");
    const i = await open(browser, { platform: "mac", view: "signIn", width: 440, height: 496, dark });
    for (const [n, name] of [["signedOut", "welcome"], ["signingIn", "checking"], ["upToDate", "done"]]) { await i.scene(scene(n, "mac")); await save(i, `sign-in-${name}`); }
    for (const w of [p, s, i]) await w.close();
  }
} finally {
  await browser.stop();
}
