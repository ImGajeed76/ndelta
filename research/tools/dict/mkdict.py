# Ranks brotli's dictionary words by how much brotli -q11 used them on a training corpus
# (brlog.py output, words used in at least 2 files) and writes the word list: a length byte
# and the word per entry. The words saving the most bytes are kept up to KB KiB of word
# bytes, most often used first (a rank costs fewer bits the more often it is used); without
# KB, all words by bytes saved, then the unused ones (the round-6 research list).
# Usage: python3 -I mkdict.py <brotli dictionary.bin> <out.bin> [--kb KB] <refs.jsonl>...
import sys, json, collections
args = sys.argv[1:]
kb = None
if "--kb" in args:
    i = args.index("--kb"); kb = int(args[i + 1]); del args[i:i + 2]
D = open(args[0], "rb").read()
BITS = [0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5]
words, start, at = [], {}, 0
for l in range(4, 25):
    start[l] = len(words)
    for i in range(1 << BITS[l]):
        words.append(D[at:at + l]); at += l
assert at == len(D)
use, count, files = collections.Counter(), collections.Counter(), collections.defaultdict(set)
for path in args[2:]:
    for line in open(path):
        r = json.loads(line)
        for l, i, t, n in r["refs"]:
            use[start[l] + i] += n; count[start[l] + i] += 1; files[start[l] + i].add(r["p"])
rank = sorted((w for w in use if len(files[w]) >= 2), key=lambda w: -use[w])
if kb is None:
    seen = set(rank)
    order = rank + [w for w in range(len(words)) if w not in seen]
else:
    kept, total = [], 0
    for w in rank:
        if total + len(words[w]) > kb << 10:
            break
        kept.append(w); total += len(words[w])
    order = sorted(kept, key=lambda w: (-count[w], -use[w], w))
out = bytearray()
for w in order:
    out.append(len(words[w])); out += words[w]
open(args[1], "wb").write(out)
print(len(order), "words,", len(out), "bytes")
