#!/usr/bin/env python3
"""Makes emoji.pack from Noto Color Emoji (needs fonttools and ImageMagick): make-pack.py NotoColorEmoji.ttf emoji.pack

The pack: a little-endian u32 count, then per picture a u8 length, the emoji itself in UTF-8 (without variation selectors) and a u32 size; then the
pictures (64 pixel wide WebP) one after another in the same order. Skin tones are left out: Zest shows the plain one."""
import os, struct, subprocess, sys, tempfile
from fontTools.ttLib import TTFont

font = TTFont(sys.argv[1])
cmap = font.getBestCmap()
names = {}
for code, glyph in cmap.items(): names.setdefault(glyph, []).append(code)
pics = {g: b.imageData for g, b in font["CBDT"].strikeData[0].items() if getattr(b, "imageData", b"")[:4] == b"\x89PNG"}
TONES = range(0x1F3FB, 0x1F400)
found = {(code,): g for code, g in cmap.items() if g in pics and code > 0x39 and code not in TONES}
for lookup in font["GSUB"].table.LookupList.Lookup:
    for sub in lookup.SubTable:
        sub = getattr(sub, "ExtSubTable", sub)
        for first, ligs in getattr(sub, "ligatures", {}).items():
            for lig in ligs:
                parts = [first] + lig.Component
                if lig.LigGlyph not in pics or any(p not in names for p in parts): continue
                key = tuple(c for c in (names[p][0] for p in parts) if c != 0xFE0F)
                if not any(c in TONES for c in key): found.setdefault(key, lig.LigGlyph)
with tempfile.TemporaryDirectory() as d:
    used = sorted(set(found.values()))
    for i, g in enumerate(used): open(f"{d}/{i}.png", "wb").write(pics[g])
    for i in range(0, len(used), 200):
        subprocess.run(["magick", "mogrify", "-format", "webp", "-resize", "64x64", "-quality", "72", "-define", "webp:method=6"] + [f"{d}/{n}.png" for n in range(i, min(i + 200, len(used)))], check=True)
    data = {g: open(f"{d}/{i}.webp", "rb").read() for i, g in enumerate(used)}
items = sorted(("".join(map(chr, k)), data[g]) for k, g in found.items())
with open(sys.argv[2], "wb") as out:
    out.write(struct.pack("<I", len(items)))
    for k, b in items: k = k.encode(); out.write(bytes([len(k)]) + k + struct.pack("<I", len(b)))
    for _, b in items: out.write(b)
print(len(items), "emoji,", os.path.getsize(sys.argv[2]) // 1024, "KB")
