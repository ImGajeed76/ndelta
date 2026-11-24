# freeze.py: writes tests/data/frozen/FREEZE, the state frozen_corpus_only_grows (src/frozen.rs)
# holds the corpus and the built-in data to, and updates FREEZE's line in MANIFEST. Run once at
# the freeze commit (FORMAT.md's tag checklist), never after: from then on the corpus only grows.
#   python3 -I research/tools/frozen/freeze.py <what it is pinned at, e.g. "the freeze commit">
# A file's lines are its non-comment, non-empty lines. MANIFEST's lines for the index files (which
# change with every append) are left out: those files have sections of their own. REFUSED's error
# kinds (error=, needs: missing feature, headers=) are left out of its lines: the library's API,
# free to change.
import hashlib, os, sys
ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '../../..'))
D = ROOT + '/crates/ndelta/tests/data/frozen/'
DATA = ROOT + '/research/format-data/'
INDEX = {'MANIFEST', 'CASES', 'REFUSED', 'VALUES', 'REFERENCE', 'FREEZE'}
sha = lambda b: hashlib.sha256(b).hexdigest()
def lines(name):
    ls = [l for l in open(D + name, encoding='utf-8').read().split('\n') if l and not l.startswith('#')]
    if name == 'MANIFEST':
        ls = [l for l in ls if l.split('  ', 1)[1] not in INDEX]
    if name == 'REFUSED':
        # Error kinds are the library's API, free to change (FORMAT.md, "Compatibility").
        # Columns 5 to 7 (error=, needs, headers=) hold error kinds: pinned empty.
        cut = lambda f: f[:4] + ['error=', '', 'headers='] + f[7:] if len(f) >= 7 and f[4].startswith('error=') and f[6].startswith('headers=') else f
        ls = ['\t'.join(cut(l.split('\t'))) for l in ls]
    return ls
at = sys.argv[1]
out = [
    '# The frozen corpus and the built-in data on the day of the freeze (src/frozen.rs,',
    '# frozen_corpus_only_grows; FORMAT.md, "Compatibility"), written by',
    '# research/tools/frozen/freeze.py. Pinned at: ' + at + '.',
    '# Re-pinned once at the freeze commit (the tag checklist), never after.',
    "# Sections: `grows` (lines only appended) and `keeps` (kept sorted: lines only inserted), each",
    "# with its line count, the SHA-256 of those lines (each with a newline) and the first 16 hex",
    "# digits of each line's SHA-256; `data`, a file of research/format-data and its SHA-256.",
]
for mode, name in (('grows', 'MANIFEST'), ('grows', 'CASES'), ('grows', 'REFUSED'), ('grows', 'VALUES'), ('keeps', 'REFERENCE')):
    ls = lines(name)
    out.append(f"{mode}\t{name}\t{len(ls)}\t{sha(''.join(l + chr(10) for l in ls).encode())}")
    out += [sha(l.encode())[:16] for l in ls]
for f in sorted(os.listdir(DATA)):
    if f.endswith('.tsv'):
        out.append(f"data\t{f}\t{sha(open(DATA + f, 'rb').read())}")
open(D + 'FREEZE', 'w').write('\n'.join(out) + '\n')
m = [l for l in open(D + 'MANIFEST').read().split('\n') if l and not l.endswith('  FREEZE')]
m.append(sha(open(D + 'FREEZE', 'rb').read()) + '  FREEZE')
open(D + 'MANIFEST', 'w').write('\n'.join(m) + '\n')
