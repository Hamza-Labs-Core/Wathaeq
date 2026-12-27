# SPDX-License-Identifier: MPL-2.0
"""Rebuild local masks and test strips from the repo root with
uharfbuzz 0.57 and freetype-py 2.5.1. Neither is used at build or run time."""
from pathlib import Path
import string
import struct
import uharfbuzz as hb
import freetype

out = Path(__file__).parent
fonts = ['assets/fonts/Alexandria-UI.ttf', 'tests/NotoNaskhArabic.ttf',
         'assets/fonts/ArefRuqaa-Regular.ttf']
arabic = 'ﻻءآأؤإئابتةثجحخدذرزسشصضطظعغفقكلمنهوىي'
digits = '٠١٢٣٤٥٦٧٨٩'


def setup(index, size):
    global face, font
    path = Path('wathaeq-slint') / fonts[index]
    face = freetype.Face(str(path))
    face.set_pixel_sizes(0, size)
    font = hb.Font(hb.Face(path.read_bytes()))
    font.scale = size * 64, size * 64


def paint(text, start=0):
    buf = hb.Buffer()
    buf.add_str(text)
    buf.guess_segment_properties()
    if text.isdigit():
        buf.direction = 'ltr'
    hb.shape(font, buf)
    ink = set()
    pen = start * 64
    for info, pos in zip(buf.glyph_infos, buf.glyph_positions):
        if not info.codepoint:
            return set(), 0
        face.load_glyph(info.codepoint, freetype.FT_LOAD_RENDER | freetype.FT_LOAD_NO_HINTING)
        g = face.glyph
        x = round((pen + pos.x_offset)/64) + g.bitmap_left
        y = -round(pos.y_offset/64) - g.bitmap_top
        b = g.bitmap
        for i, val in enumerate(b.buffer):
            if val >= 128:
                ink.add((x+i%b.pitch, y+i//b.pitch))
        pen += pos.x_advance
    return ink, round(pen/64)


def bounds(ink):
    x, y = zip(*ink)
    return min(x), min(y), max(x)-min(x)+1, max(y)-min(y)+1


with (out/'masks.bin').open('wb') as f:
    for index in range(3):
        for size in (25, 50):
            setup(index, size)
            for ch in arabic + digits + string.ascii_letters + string.digits:
                for form in range(4 if ch in arabic else 1):
                    if form & 1 and ch in 'ﻻءآأؤإاةدذرزوى':
                        continue
                    ink, _ = paint('\u200d'*(form>>1) + ch.replace('ﻻ','لا') + '\u200d'*(form&1))
                    if not ink:
                        continue
                    x, y, w, h = bounds(ink)
                    f.write(struct.pack('<HBBBB', ord(ch), form, w, h, size))
                    for j in range(16):
                        row = sum(1 << i for i in range(16)
                                  if (x+(2*i+1)*w//32, y+(2*j+1)*h//32) in ink)
                        f.write(struct.pack('<H', row))

for idx, size, name, chunks in [
    (1, 50, 'book', ['كتاب البحث في النص سلام عربي']),
    (1, 25, 'small', ['كتاب البحث في النص سلام عربي']),
    (0, 50, 'mixed', ['PDF', '2026', '١٢٣', 'وثائق عربية']),
    (0, 50, 'print', ['مدرسة نور بيت قلم علم محمد']),
    (1, 38, 'novel', ['المكتبة العامة مدينة العلم ورق جديد قراءة']),
    (0, 50, 'latin', ['Hello World 123'])]:
    setup(idx, size)
    ink, pen = set(), 0
    for chunk in chunks:
        dots, pen = paint(chunk, pen)
        assert dots, chunk
        ink.update(dots)
        pen += size//2
    x, y, w, h = bounds(ink)
    data = bytearray((w+20)*(h+20))
    for a,b in ink:
        data[(b-y+10)*(w+20)+a-x+10] = 1
    (out/(name+'.bin')).write_bytes(struct.pack('<H',w+20)+data)
