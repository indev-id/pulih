#!/usr/bin/env python3
"""Draws Pulih's banner and social image.

    python3 assets/brand/build.py

Needs Google Chrome (or CHROME=/path/to/chromium) and loads two fonts from Google Fonts.
"""

import os
import pathlib
import subprocess
import tempfile

HERE = pathlib.Path(__file__).parent
CHROME = os.environ.get("CHROME", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
HEAD = """<!doctype html><meta charset="utf-8">
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=IBM+Plex+Mono:wght@500&family=Space+Grotesk:wght@300..700&display=block">
"""


def brand(width, height, scale):
    indev = (HERE / "indev-mark.svg").read_text()
    return f"""{HEAD}
<style>
* {{ margin: 0; box-sizing: border-box }}
body {{ width: {width}px; height: {height}px; overflow: hidden; background: #eef8fb; color: #04101e; font-family: "Space Grotesk"; display: flex; flex-direction: column; align-items: center; justify-content: center; text-align: center }}
h1 {{ font-size: {120 * scale}px; font-weight: 660; letter-spacing: -0.055em; line-height: 1 }}
p {{ margin-top: {18 * scale}px; font-size: {31 * scale}px; line-height: 1.3; letter-spacing: -0.015em; font-weight: 440 }}
footer {{ margin-top: {44 * scale}px; display: flex; align-items: center; gap: {18 * scale}px; font-size: {24 * scale}px; color: #3d5568 }}
.indev {{ display: flex; align-items: center; color: #04101e; font-weight: 620; letter-spacing: -0.04em; font-size: {30 * scale}px }}
.indev svg {{ width: {34 * scale}px; height: {34 * scale}px; margin-right: {10 * scale}px }}
.indev i {{ font: 500 {14 * scale}px "IBM Plex Mono"; color: #0077b0; align-self: flex-end; margin: 0 0 {5 * scale}px {2 * scale}px }}
.rule {{ width: 1px; height: {26 * scale}px; background: #a9c3d1 }}
</style>
<h1>Pulih</h1>
<p>Encrypted backups of your databases and files. One command brings them back.</p>
<footer><span class="indev">{indev}indev<i>.id</i></span><span class="rule"></span><span>From Developer to Developer</span></footer>"""


def draw(path, width, height, html):
    with tempfile.TemporaryDirectory() as folder:
        source = pathlib.Path(folder, "page.html")
        source.write_text(html, encoding="utf-8")
        subprocess.run([
            CHROME, "--headless", "--hide-scrollbars", "--force-device-scale-factor=2", f"--user-data-dir={folder}/profile",
            "--virtual-time-budget=8000", f"--window-size={width},{height}", f"--screenshot={path}", source.as_uri(),
        ], check=True, stderr=subprocess.DEVNULL)


draw(HERE / "banner.png", 1280, 360, brand(1280, 360, 1))
draw(HERE / "social.png", 1280, 640, brand(1280, 640, 1.1))
