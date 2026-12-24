# SPDX-License-Identifier: MPL-2.0
"""Compare the text two versions of Wathaeq read from the corpus, line by line.

    compare.py <old read> <new read> <corpus folder>

A line is worse when it is further (edit distance) from the text that was
printed than the old version's line. A phrase of one to three words is lost
when fewer of its printed places are found. Either fails the run unless
known.json names it, with the places in each file, what the line reads now and
why. The same text once more, in another file, or read in another way, still fails. A
letter that the old version reads and the new one drops always fails.
"""
import collections, functools, json, os, re, statistics, subprocess, sys, unicodedata
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
OLD, NEW = (str(Path(p).resolve()) for p in sys.argv[1:3])
CORPUS = Path(sys.argv[3]).resolve()
SETS = {
    'fresh1': 'Chrome 1', 'fresh2': 'Chrome 2', 'fresh3': 'Chrome 3', 'holdC': 'Chrome 4',
    'holdD': 'Chrome 5', 'holdE': 'Chrome 6', 'holdG': 'Chrome 7 (new)',
    'word1': 'Word 1', 'word2': 'Word 2', 'holdW': 'Word 3', 'holdX': 'Word 4',
    'holdF': 'Word 5', 'holdH': 'Word 6 (new)',
}
WORKERS = os.cpu_count() or 4


def clean(text):
    text = unicodedata.normalize('NFKC', text).replace('\u00a0', ' ')
    return re.sub('[\u200b-\u200f\u202a-\u202e\u2066-\u2069]', '', text).strip()


def lines_of(gold):
    joined = '\n'.join(gold) if isinstance(gold, list) else gold
    return [line for line in map(clean, joined.split('\n')) if line]


@functools.lru_cache(None)
def distance(a, b):
    if a == b:
        return 0
    row = list(range(len(b) + 1))
    for i, x in enumerate(a, 1):
        new = [i]
        for j, y in enumerate(b, 1):
            new.append(min(row[j - 1] + (x != y), row[j] + 1, new[-1] + 1))
        row = new
    return row[-1]


def matched(gold, lines):
    """The line read for each printed one, in page order. Lines may be split or joined."""
    if len(gold) == len(lines):
        return lines
    # cost[i][j]: the first i printed lines against the first j lines read. A printed line
    # without a partner costs its length; a line read without a partner costs nothing.
    cost = [[0] * (len(lines) + 1)]
    for g in gold:
        above, row = cost[-1], [cost[-1][0] + len(g)]
        for j, line in enumerate(lines):
            row.append(min(above[j] + distance(line, g), above[j + 1] + len(g), row[j]))
        cost.append(row)
    out, j = [], len(lines)
    for i in range(len(gold), 0, -1):
        while j and cost[i][j] == cost[i][j - 1]:
            j -= 1
        if j and cost[i][j] == cost[i - 1][j - 1] + distance(lines[j - 1], gold[i - 1]):
            j -= 1
            out.append(lines[j])
        else:
            out.append('')
    return out[::-1]


def run(command, **more):
    """What the reader prints. When it fails, say what it said and which file it was reading."""
    done = subprocess.run(command, capture_output=True, **more)
    if done.returncode:
        said = done.stderr.decode(errors='replace').splitlines()
        file = next((line[8:] for line in reversed(said) if line.startswith('reading ')), 'no file')
        words = '\n'.join(line for line in said if not line.startswith('reading '))
        sys.exit(f'{Path(command[0]).name} failed ({done.returncode}) on {file}:\n{words}')
    return done.stdout.decode()


def read(exe, files):
    def part(i):
        listing = CORPUS / f'{Path(exe).stem}-{i}.txt'
        listing.write_text('\n'.join(files[i::WORKERS]), encoding='utf8')
        return run([exe, 'text', str(listing)])
    text, hits = {f: [] for f in files}, {}
    with ThreadPoolExecutor(WORKERS) as pool:
        for output in pool.map(part, range(WORKERS)):
            for row in output.split('\n'):
                row = row.rstrip('\r').split('\t')
                if row[0] == 'L' and clean(row[2]):
                    text[row[1]].append(clean('\t'.join(row[2:])))
                elif row[0] == 'Q':
                    hits[row[1], row[2]] = int(row[3])
    return text, hits


def hostile():
    """Pages of 60,000 characters on one line that once took far too long."""
    n, a = 60_000, '\u0627'
    lines = {
        'spaces after AM': a + 'AM' + ' ' * n + '9:30' + a,
        'digits after AM': a + 'AM ' + '1' * n + a,
        'AM and digits': a + 'AM 1 ' * (n // 5) + a,
        'units and digits': a + 'kg 1 ' * (n // 5) + a,
        'open brackets': a + '(' * (n // 2) + ')' * (n // 2) + a,
        'open bracket, spaces': a + '( ' * (n // 2) + a,
        'pairs in Arabic': a + 'A(1)' * (n // 4) + a,
        'nested pairs': a + ('(' * 60 + '1' + ')' * 60) * (n // 121) + a,
        'symbols': a + '-#' * (n // 2) + 'A',
        'accents on Arabic': a + '\u064e' * n,
        'accents on Latin': 'e' + '\u0301' * n + a,
        'mixed letters': (a + 'a@') * (n // 3) + a,
        'numbers in Arabic': (a + ' 1 ') * (n // 4) + a,
        'ratios': a + ' Ab 1/2' * (n // 7) + a,
        'label and numbers': 'Name: ' + '1 , ' * (n // 4) + a,
        'list numbers': a + ' Ab .1' * (n // 6),
    }
    font = (CORPUS / 'blank.ttf').read_bytes()
    ranges = ' '.join(f'<{i:02x}00> <{i:02x}ff> <{i:02x}00>' for i in range(7))
    cmap = ('/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /X def '
            '1 begincodespacerange <0000> <ffff> endcodespacerange '
            f'7 beginbfrange {ranges} endbfrange endcmap end end').encode()
    files = {}
    for name, line in lines.items():
        content = b'BT /F 1 Tf 0.002 0 0 1 10 400 Tm <' + line.encode('utf-16-be').hex().encode() + b'> Tj ET'
        stream = lambda data, extra='': f'<</Length {len(data)}{extra}>>stream\n'.encode() + data + b'\nendstream'
        objects = [
            b'<</Type/Catalog/Pages 2 0 R>>', b'<</Type/Pages/Kids[3 0 R]/Count 1>>',
            b'<</Type/Page/Parent 2 0 R/MediaBox[0 0 600 800]/Contents 4 0 R/Resources<</Font<</F 5 0 R>>>>>>',
            stream(content),
            b'<</Type/Font/Subtype/Type0/BaseFont/Blank/Encoding/Identity-H/DescendantFonts[6 0 R]/ToUnicode 8 0 R>>',
            b'<</Type/Font/Subtype/CIDFontType2/BaseFont/Blank/CIDSystemInfo<</Registry(Adobe)/Ordering(Identity)'
            b'/Supplement 0>>/DW 500/CIDToGIDMap/Identity/FontDescriptor 7 0 R>>',
            b'<</Type/FontDescriptor/FontName/Blank/Flags 4/FontBBox[0 0 1000 1000]/ItalicAngle 0/Ascent 900'
            b'/Descent -200/CapHeight 700/StemV 80/FontFile2 9 0 R>>',
            stream(cmap), stream(font, f'/Length1 {len(font)}'),
        ]
        pdf, offsets = b'%PDF-1.7\n', []
        for i, body in enumerate(objects, 1):
            offsets.append(len(pdf))
            pdf += f'{i} 0 obj'.encode() + body + b'\nendobj\n'
        start = len(pdf)
        pdf += f'xref\n0 {len(objects) + 1}\n0000000000 65535 f \n'.encode()
        pdf += b''.join(f'{o:010} 00000 n \n'.encode() for o in offsets)
        pdf += f'trailer<</Size {len(objects) + 1}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF'.encode()
        path = CORPUS / f'hostile-{len(files)}.pdf'
        path.write_bytes(pdf)
        files[name] = str(path)
    return files


def timing(files, runs):
    """Milliseconds a page: the median of alternating runs of both versions."""
    rows = {OLD: [], NEW: []}
    for i in range(runs):
        for exe in (OLD, NEW)[:: 1 if i % 2 else -1]:
            parts = [row.split('\t') for row in run([exe, 'time', *files], timeout=300).splitlines()]
            rows[exe].append(sum(float(p[2]) for p in parts) / sum(int(p[1]) for p in parts))
    return [statistics.median(rows[exe]) for exe in (OLD, NEW)]


def main():
    known = json.loads((HERE / 'known.json').read_text(encoding='utf8'))
    gold, name_of = {}, {}
    for folder, name in SETS.items():
        for pdf, text in json.loads((CORPUS / folder / 'gold.json').read_text(encoding='utf8')).items():
            path = str(CORPUS / folder / pdf)
            gold[path], name_of[path] = lines_of(text), name
            phrases = dict.fromkeys(gold[path])
            for line in gold[path]:
                words = line.split()
                for n in (1, 2, 3):
                    phrases.update(dict.fromkeys(' '.join(words[i:i + n]) for i in range(len(words) - n + 1)))
            Path(path + '.q').write_text('\n'.join(phrases), encoding='utf8')
    files = list(gold)
    (old, old_hits), (new, new_hits) = read(OLD, files), read(NEW, files)

    head = ['lines', 'better', 'same', 'worse', 'exact before', 'exact now', 'phrases found', 'phrases lost']
    table = {name: dict.fromkeys(head, 0) for name in SETS.values()}
    worse, lost, missing, wrong = {}, {}, [], {}
    letters = lambda lines: collections.Counter(c for c in ''.join(lines) if c.isalpha())
    for f in files:
        row = table[name_of[f]]
        a, b = old[f], new[f]
        gone = (letters(a) & letters(gold[f])) - letters(b)
        if gone:
            missing.append(f"- {name_of[f]} · {Path(f).name}: `{''.join(sorted(gone.elements()))}`")
        a, b = matched(gold[f], a), matched(gold[f], b)
        for line, x, y in zip(gold[f], a, b):
            dx, dy = distance(x, line), distance(y, line)
            row['lines'] += 1
            row['better' if dy < dx else 'worse' if dy > dx else 'same'] += 1
            row['exact before'] += dx == 0
            row['exact now'] += dy == 0
            if dy:
                wrong.setdefault((name_of[f], Path(f).stem.split('-')[-1]), []).append((line, y, Path(f).name))
            if dy > dx:
                worse.setdefault(line, []).append((name_of[f], Path(f).name, x, y))
    for (f, phrase), before in old_hits.items():
        printed = '\n'.join(gold[f]).count(phrase)
        before, now = min(before, printed), min(new_hits[f, phrase], printed)
        row = table[name_of[f]]
        row['phrases found'] += now > before
        if now < before:
            row['phrases lost'] += 1
            was = next((line for line in old[f] if phrase in line), '')
            line = min(new[f] or [''], key=lambda line: distance(line, was))
            lost.setdefault(phrase, []).extend([(name_of[f], Path(f).name, was, line)] * (before - now))

    out = ['## Reading order against main', '', '| Set | ' + ' | '.join(head) + ' |', '|---' * (len(head) + 1) + '|']
    total = {h: sum(r[h] for r in table.values()) for h in head}
    for name, row in [*table.items(), ('**Total**', total)]:
        out.append(f'| {name} | ' + ' | '.join(f'{v:,}' for v in row.values()) + ' |')
    fail = False
    for title, found, reasons in (('Worse lines', worse, known['worse']), ('Lost phrases', lost, known['lost'])):
        out += ['', f'### {title}: {len(found)} different', '']
        for text, places in found.items():
            entry = reasons.get(text, {'files': {}, 'now': '', 'reason': 'not known'})
            left, new_places = collections.Counter(entry['files']), []
            for place in places:
                file = f'{place[0]} · {place[1]}'
                if left[file] > 0 and place[3] == entry['now']:
                    left[file] -= 1
                else:
                    new_places.append(place)
            fail |= bool(new_places)
            count = f'**{len(new_places)} of {len(places)} not known** ' if new_places else ''
            out.append(f'- `{text}` ({len(places)}): {count}{entry["reason"]}')
            for place in (new_places or places)[:6]:
                out.append('  - ' + ' · '.join(f'`{p}`' if i > 1 else p for i, p in enumerate(place)))

    fail |= bool(missing)
    out += ['', f'### Letters dropped: {len(missing)} files', '', *(missing[:20] or ['None'])]
    out += ['', '### Still not exact, by set and kind of file', '']
    for (name, kind), rows in sorted(wrong.items(), key=lambda x: -len(x[1]))[:40]:
        line, y, _ = rows[len(rows) // 2]
        out.append(f'- {name} · {kind} ({len(rows)}): `{line}` reads `{y}`')

    kinds = {'English': [], 'Arabic': [], 'Mixed, English lines': []}
    for f in files:
        style = Path(f).stem.split('-')
        kind = 'English' if {'en', 'enh', 'enb', 'encol'} & set(style) else \
            'Mixed, English lines' if {'em', 'emb', 'emr'} & set(style) else 'Arabic'
        kinds[kind].append(f)
    out += ['', '### Milliseconds a page', '', '| Pages | main | now |', '|---|---|---|']
    for kind, group in kinds.items():
        a, b = timing(group, 7)
        out.append(f'| {kind} ({len(group)}) | {a:.2f} | {b:.2f} |')
    out += ['', '### Hostile pages, 60,000 characters on one line, in milliseconds', '',
            '| Page | main | now |', '|---|---|---|']
    for name, f in hostile().items():
        a, b = timing([f], 3)
        fail |= b > 5000
        out.append(f'| {name} | {a:.0f} | {b:.0f} |')
    report = '\n'.join(out) + '\n'
    sys.stdout.reconfigure(encoding='utf8')
    print(report)
    if summary := os.environ.get('GITHUB_STEP_SUMMARY'):
        Path(summary).write_text(report, encoding='utf8')
    Path('reading-order.md').write_text(report, encoding='utf8')
    # Every line that is still not exact, to choose the next fix from.
    Path('not-exact.tsv').write_text(
        ''.join(f'{name}\t{file}\t{line}\t{y}\n' for (name, _), rows in wrong.items() for line, y, file in rows),
        encoding='utf8')
    sys.exit(fail)


main()
