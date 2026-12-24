#!/usr/bin/env python3
"""write .github/assets/speed.svg from the medians of three runs of the bench workflow.

usage: speed_svg.py OUT.svg

the numbers below are the medians of the three runs in the bench workflow run 46168643849 on commit 58d0d1d; update them
from the step summary of a newer run, regenerate, and update the table in README.md with them.
"""
import sys

SANS = "ui-sans-serif,system-ui,-apple-system,'Segoe UI',Helvetica,Arial,sans-serif"
MONO = "ui-monospace,SFMono-Regular,Menlo,Consolas,'Liberation Mono','DejaVu Sans Mono',monospace"
W, H = 960, 392
TEXT, MUTED, BACK = "#f4f1ec", "#9a9a9f", "#08090a"
ROWS = [("On the host itself", "#77777d"), ("Mounted, repeat", "#ff6b2c"), ("Mounted, first run", TEXT)]
# in the order of ROWS, in ms
groups = [
    ("git status", (70, 114, 196)),
    ("rg", (116, 225, 881)),
    ("find", (55, 754, 1598)),
]
X, BAR = 400, 450
most = max(max(ms) for _, ms in groups)
told = "; ".join(f"{name}: " + ", ".join(f"{r[0].lower()} {v} ms" for r, v in zip(ROWS, ms)) for name, ms in groups)
o = []
a = o.append
a(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}" role="img" aria-labelledby="t d" font-family="{SANS}">')
a('<title id="t">Three commands over 15,959 files, on the host and through the mount</title>')
a(f'<desc id="d">Medians of three runs. {told}.</desc>')
a(f'<rect width="{W}" height="{H}" fill="{BACK}"/>')
y = 36
for name, ms in groups:
    a(f'<text x="36" y="{y + 19}" font-family="{MONO}" font-size="22" font-weight="600" fill="{TEXT}">{name}</text>')
    for (label, colour), v in zip(ROWS, ms):
        w = BAR * v / most
        a(f'<text x="{X - 16}" y="{y + 17}" text-anchor="end" font-size="15" fill="{MUTED}">{label}</text>')
        a(f'<rect x="{X}" y="{y}" width="{w:.1f}" height="24" fill="{colour}"/>')
        a(f'<text x="{X + w + 12:.1f}" y="{y + 18}" font-size="16" font-weight="600" fill="{TEXT}">{v:,} ms</text>')
        y += 32
    y += 20
a("</svg>")
with open(sys.argv[1], "w") as f:
    f.write("\n".join(o) + "\n")
