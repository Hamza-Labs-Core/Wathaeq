# SPDX-License-Identifier: MPL-2.0
"""Make contract-{en,ar}-{old,new}.pdf: one made-up contract in two versions.

    python docs/samples/contract_versions.py Alexandria.ttf OUTPUT_FOLDER

Needs playwright with Chromium. Alexandria.ttf is the variable font.
"""
import sys
from pathlib import Path

from playwright.sync_api import sync_playwright

CSS = """
@font-face { font-family: Alexandria; src: url(FONT); font-weight: 100 900 }
@page { size: 595pt 842pt; margin: 0 }
* { box-sizing: border-box; margin: 0 }
body { width: 595pt; height: 841pt; padding: 38pt 40pt; position: relative;
       font: 14.5pt/23pt Alexandria; color: #172441 }
header { display: flex; justify-content: space-between; border-bottom: 2.2pt solid #cf1f48; padding-bottom: 9pt }
header div:last-child { text-align: end }
header b { font-size: 18pt } header div:last-child b { font-size: 13pt }
small { display: block; font-size: 11.5pt; line-height: 17pt; color: #5b6780 }
h1 { font-size: 24pt; line-height: 34pt; margin: 20pt 0 6pt }
.who { display: flex; gap: 26pt; font-size: 12.5pt } .who b { margin-inline-end: 5pt }
h2 { font-size: 15.5pt; line-height: 24pt; margin-top: 17pt }
table { width: 100%; border-collapse: collapse; font-size: 12.5pt; margin-top: 5pt }
td, th { border: .8pt solid #d3dce8; height: 27pt; padding: 0 9pt; text-align: center }
td:first-child, th:first-child { text-align: start }
th { background: #eaf0f8 } .sum td { background: #fdebef; border-color: #f3cbd5; font-weight: 700 }
.sum td:last-child { color: #cf1f48; font-size: 14.5pt }
.sign { position: absolute; inset: auto 40pt 38pt; display: flex; gap: 14pt }
.sign div { flex: 1; height: 82pt; padding: 9pt 11pt; background: #f1faf7; border: .8pt solid #b9ddd2;
            font-size: 12.5pt; font-weight: 700; color: #17604a }
.sign i { display: block; border-bottom: .7pt solid #8fa3a0; height: 32pt }
"""

# {old|new} is what the two versions say, and either side can be empty.
TEXT = {
    "en": (
        "<b>Tern Hollow Audio</b><small>Studio systems / Service contracts</small>",
        "<b>THA / 2026-021</b><small>06 October 2026</small>",
        "Studio maintenance agreement",
        "<b>Supplier</b> Tern Hollow Audio|<b>Customer</b> Foxglove Sound Rooms",
        [
            ("1. Service", "We service the equipment {twice|four times} a year.", "Each visit ends with a written report."),
            ("2. Repairs", "A technician comes within {72|24} hours of your call.", "{Visits at weekends cost extra.|}"),
            ("3. Price", None),
            ("4. Term", "The agreement runs for one year.", "{|Either side can end it with 30 days of notice.}"),
        ],
        ["Item|Per year|Price|Amount (USD)", "Regular visit|{2|4}|400|{800|1,600}", "Set of spare parts|1|300|300",
         "Total for one year|{1,100|1,900}"],
        "Supplier signature|Customer signature",
    ),
    "ar": (
        "<b>مؤسسة مدار العيّنة</b><small>قسم التجهيزات العلمية / وحدة العقود</small>",
        "<b>LAB / 2026-091</b><small><bdi dir='ltr'>18 / 11 / 2026</bdi></small>",
        "عقد صيانة أجهزة مختبرية",
        "<b>المورّد</b> مؤسسة مدار العيّنة|<b>المشتري</b> مركز روافد المجهر للأبحاث",
        [
            ("1. الصيانة", "يصون المورّد الأجهزة {مرتين|أربع مرات} في السنة.", "ويقدّم بعد كل زيارة تقريرًا مكتوبًا."),
            ("2. الإصلاح", "يحضر الفني خلال {72|24} ساعة من الاتصال به.", "{تُضاف أجرة على زيارات نهاية الأسبوع.|}"),
            ("3. السعر", None),
            ("4. المدة", "يسري العقد سنة واحدة من تاريخ توقيعه.", "{|ويحق لأي طرف إنهاؤه بإشعار قبل 30 يومًا.}"),
        ],
        ["البند|في السنة|السعر|القيمة بالريال", "زيارة دورية|{2|4}|1,500|{3,000|6,000}", "طقم قطع غيار|1|900|900",
         "الإجمالي لسنة واحدة|{3,900|6,900}"],
        "توقيع المورّد|توقيع المشتري",
    ),
}


def pick(text, new):
    while "{" in text:
        start, end = text.index("{"), text.index("}")
        text = text[:start] + text[start + 1:end].split("|")[new] + text[end + 1:]
    return text


def page(lang, new, font):
    start, end, title, who, clauses, table, signs = TEXT[lang]
    rows = [pick(row, new).split("|") for row in table]
    cells = lambda row, tag="td": "".join(f"<{tag}>{cell}</{tag}>" for cell in row)
    drawn = f"<table><tr>{cells(rows[0], 'th')}</tr>" + "".join(f"<tr>{cells(row)}</tr>" for row in rows[1:-1])
    drawn += f'<tr class="sum"><td colspan="3">{rows[-1][0]}</td><td>{rows[-1][1]}</td></tr></table>'
    body = ""
    for head, *lines in clauses:
        body += f"<h2>{head}</h2>"
        body += drawn if lines == [None] else "".join(f"<p>{pick(line, new)}</p>" for line in lines)
    return (
        f'<!doctype html><html lang="{lang}" dir="{"rtl" if lang == "ar" else "ltr"}"><meta charset="utf-8">'
        f"<title>{title}</title><style>{CSS.replace('FONT', font)}</style>"
        f"<header><div>{start}</div><div>{end}</div></header><h1>{title}</h1>"
        f'<div class="who">{"".join(f"<span>{w}</span>" for w in who.split("|"))}</div>{body}'
        f'<div class="sign">{"".join(f"<div>{s}<i></i></div>" for s in signs.split("|"))}</div>'
    )


if __name__ == "__main__":
    font, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    with sync_playwright() as playwright:
        tab = playwright.chromium.launch(headless=True).new_page()
        for lang in TEXT:
            for new, name in enumerate(("old", "new")):
                source = out / f"contract-{lang}-{name}.html"
                source.write_text(page(lang, new, font.as_uri()), encoding="utf-8")
                tab.goto(source.as_uri())
                assert tab.evaluate("document.fonts.ready.then(() => document.fonts.check('12px Alexandria'))")
                tab.pdf(path=out / f"contract-{lang}-{name}.pdf", prefer_css_page_size=True, print_background=True)
                source.unlink()
