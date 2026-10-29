"""Builds ndelta's order-1 literal prior from operation dumps (see stats::dump_ops).

Usage: python3 -I gen_lit_prior.py lit_prior.bin K DUMP...  (also writes lit_prior_common.bin and
lit_prior.pack, the form the library embeds; --pack lit_prior.bin writes only that)
The table is cumulative counts out of 4096 per byte before, as little-endian u16, 257 each.
Each previous byte's followers are smoothed towards its byte class (K pseudo-observations),
the class towards the overall frequencies.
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

def pack(table, path):
    """Each row's counts (differences of the cumulative ones, which start at 0): one byte below
    255, else 255 and the count as a little-endian u16 (half the size of the table)."""
    out = bytearray()
    for p in range(256):
        cum = [int.from_bytes(table[2 * (p * 257 + b):2 * (p * 257 + b) + 2], "little") for b in range(257)]
        assert cum[0] == 0
        for b in range(256):
            c = cum[b + 1] - cum[b]
            assert 0 <= c < 65536
            out += bytes([c]) if c < 255 else bytes([255]) + c.to_bytes(2, "little")
    open(path, "wb").write(out)

if sys.argv[1] == "--pack":
    pack(open(sys.argv[2], "rb").read(), sys.argv[2].replace(".bin", ".pack"))
    sys.exit()

K = float(sys.argv[2])
o1 = [collections.Counter() for _ in range(256)]
for path in sys.argv[3:]:
    for line in open(path):
        if not line.startswith("L "):
            continue
        f = line.split()
        before = int(f[2], 16)
        for b in bytes.fromhex(f[3]):
            o1[before][b] += 1
            before = b
cls = [collections.Counter() for _ in range(16)]
for p in range(256):
    cls[lit_class(p)].update(o1[p])
o0 = collections.Counter()
for c in cls: o0.update(c)
tot0 = sum(o0.values())
SCALE = 4096
table = bytearray()
for p in range(256):
    c = cls[lit_class(p)]; nc = sum(c.values())
    n = sum(o1[p].values())
    cum = 0
    table += cum.to_bytes(2, "little")
    for b in range(256):
        pc = (c[b] + 4 * o0[b] / tot0) / (nc + 4) if nc else o0[b] / tot0
        cum += int(round((o1[p][b] + K * pc) / (n + K) * SCALE))
        table += cum.to_bytes(2, "little")
open(sys.argv[1], "wb").write(table)
pack(table, sys.argv[1].replace(".bin", ".pack"))

# Byte pairs (before, byte) the prior gives at least COMMON/4096: one bit each, for telling
# bases like the training data from others (`lit_prior::common`).
COMMON = 16
bits = bytearray(256 * 256 // 8)
for p in range(256):
    for b in range(256):
        at = 2 * (p * 257 + b)
        lo = int.from_bytes(table[at:at + 2], "little")
        hi = int.from_bytes(table[at + 2:at + 4], "little")
        if hi - lo >= COMMON:
            bits[(p * 256 + b) >> 3] |= 1 << (b & 7)
open(sys.argv[1].replace(".bin", "_common.bin"), "wb").write(bits)
