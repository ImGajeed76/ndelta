"""Builds ndelta's order-1 literal prior from operation dumps (see stats::dump_ops).

Usage: python3 -I gen_lit_prior.py lit_prior.bin K K2 DUMP...  (also writes lit_prior_common.bin)
The table is cumulative counts out of 4096 per context, as little-endian u16, 257 per
context; contexts are `class of the byte two before * 256 + byte before` (codec::lit_context).
Each previous byte's followers are smoothed towards its byte class (K pseudo-observations),
the class towards the overall frequencies; per class of the byte two before, the followers
are smoothed towards those of the byte before alone (K2 pseudo-observations).
"""
import sys, collections
def lit_class(b):
    c = chr(b)
    if "a" <= c <= "z": return 0
    if "A" <= c <= "Z": return 1
    if "0" <= c <= "9": return 2
    if c == " ": return 3
    if c == "\n": return 4
    if c in "\t\r": return 5
    if c in "([{<": return 6
    if c in ")]}>": return 7
    if c in ".,;:": return 8
    if c in "\"'`": return 9
    if c in "_-": return 10
    if c in "=+*/%&|!^~": return 11
    if c in "#@$\\": return 12
    if b >= 128: return 13
    if b == 0: return 14
    return 15

def earlier_class(b):
    c = chr(b)
    if "a" <= c <= "z" or "A" <= c <= "Z": return 0
    if c in " \t": return 1
    if c == "\n": return 3
    if "0" <= c <= "9": return 4
    return 2

EARLIER_CLASSES = 5
K = float(sys.argv[2])
K2 = float(sys.argv[3])
o1 = [collections.Counter() for _ in range(256)]
o2 = [[collections.Counter() for _ in range(256)] for _ in range(EARLIER_CLASSES)]
for path in sys.argv[4:]:
    for line in open(path):
        if not line.startswith("L "):
            continue
        f = line.split()
        before = int(f[2], 16)
        earlier = int(f[4], 16)
        for b in bytes.fromhex(f[3]):
            o1[before][b] += 1
            o2[earlier_class(earlier)][before][b] += 1
            earlier, before = before, b
cls = [collections.Counter() for _ in range(16)]
for p in range(256):
    cls[lit_class(p)].update(o1[p])
o0 = collections.Counter()
for c in cls: o0.update(c)
tot0 = sum(o0.values())
SCALE = 4096
table = bytearray()
for e in range(EARLIER_CLASSES):
    for p in range(256):
        c = cls[lit_class(p)]; nc = sum(c.values())
        n = sum(o1[p].values())
        n2 = sum(o2[e][p].values())
        cum = 0
        table += cum.to_bytes(2, "little")
        for b in range(256):
            pc = (c[b] + 4 * o0[b] / tot0) / (nc + 4) if nc else o0[b] / tot0
            p1 = (o1[p][b] + K * pc) / (n + K)
            cum += int(round((o2[e][p][b] + K2 * p1) / (n2 + K2) * SCALE))
            table += cum.to_bytes(2, "little")
open(sys.argv[1], "wb").write(table)

# Byte pairs (before, byte) that some context gives at least COMMON/4096: one bit each,
# for telling bases like the training data from others (`lit_prior::common`).
COMMON = 16
bits = bytearray(256 * 256 // 8)
for p in range(256):
    for b in range(256):
        for e in range(EARLIER_CLASSES):
            at = 2 * ((e * 256 + p) * 257 + b)
            lo = int.from_bytes(table[at:at + 2], "little")
            hi = int.from_bytes(table[at + 2:at + 4], "little")
            if hi - lo >= COMMON:
                bits[(p * 256 + b) >> 3] |= 1 << (b & 7)
                break
open(sys.argv[1].replace(".bin", "_common.bin"), "wb").write(bits)

