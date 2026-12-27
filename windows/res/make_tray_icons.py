"""Draws res/tray/*.ico from the cloud shapes of the window's page (ui/index.html), with Microsoft Edge and Pillow.
Only needed when the icons change:  python res/make_tray_icons.py <empty folder for Edge's files>
Each size is drawn on its own, at its own pixel size: 16 to 32 px is what a 100 to 200 percent taskbar asks for."""
import pathlib, re, struct, subprocess, sys, io
from PIL import Image

here = pathlib.Path(__file__).resolve().parent
work = pathlib.Path(sys.argv[1]).resolve()
SIZES = [16, 20, 24, 28, 32, 40, 48]
STATES = {"ok": "c-ok", "sync": "c-sync", "pause": "c-pause", "offline": "c-off", "attention": "c-alert"}
# Ink, badge of sync, pause and attention, and the sign on the badge. "light" is for a light taskbar.
THEMES = {
    "light": ("#1b1b1b", {"sync": "#005fb8", "pause": "#5c5c5c", "attention": "#9a5b00"}, "#ffffff"),
    "dark": ("#ffffff", {"sync": "#60cdff", "pause": "#c4c4c4", "attention": "#ffc83d"}, "#101010"),
}
defs = re.search(r"<defs>.*?</defs>", (here.parent / "ui/index.html").read_text("utf8"), re.S)[0]
cells, y = [], 0
for theme, (ink, badges, sign) in THEMES.items():
    for state, symbol in STATES.items():
        x = 0
        for s in SIZES:
            cells.append((theme, state, s, x, y, f'<svg width="{s}" height="{s}" style="position:absolute;left:{x}px;top:{y}px;color:{ink};--b:{badges.get(state, ink)};--bi:{sign}"><use href="#{symbol}"/></svg>'))
            x += 64
        y += 64
page = work / "icons.html"
page.write_text(f'<!doctype html><body style="margin:0;background:transparent"><svg width="0" height="0" style="position:absolute">{defs}</svg>' + "".join(c[5] for c in cells), "utf8")
edge = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
shot = work / "icons.png"
subprocess.run([edge, "--headless", "--disable-gpu", "--force-device-scale-factor=1", "--default-background-color=00000000", "--hide-scrollbars", "--no-first-run",
                f"--user-data-dir={work / 'edge'}", f"--window-size={64 * len(SIZES)},{y}", f"--screenshot={shot}", page.as_uri()], check=True, timeout=60)
sheet = Image.open(shot).convert("RGBA")
(here / "tray").mkdir(exist_ok=True)
for theme in THEMES:
    for state in STATES:
        images = []
        for t, st, s, x, top, _ in cells:
            if (t, st) == (theme, state):
                b = io.BytesIO()
                sheet.crop((x, top, x + s, top + s)).save(b, "PNG", optimize=True)
                images.append((s, b.getvalue()))
        at = 6 + 16 * len(images)
        head, data = struct.pack("<HHH", 0, 1, len(images)), b""
        for s, png in images:
            head += struct.pack("<BBBBHHII", s, s, 0, 0, 1, 32, len(png), at + len(data))
            data += png
        (here / "tray" / f"{state}-{theme}.ico").write_bytes(head + data)
