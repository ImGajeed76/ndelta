"""Builds ndelta's static coding tables from operation dumps (see stats::dump_ops).

Usage: python3 -I gen_fast_tables.py OUT.rs DUMPS_SET0 [-- DUMPS_SET1 ...]
Symbol and context definitions must match crates/ndelta/src/fast.rs. Literal contexts are
clusters of the byte before, per set: starting from one per byte value, the two whose merged
statistics lose the fewest bits are merged until LITERAL_CONTEXTS remain.
"""
import sys, collections, math

LITERAL_CONTEXTS = 32

SCALE = 1 << 12
ESC_FREQ = 4

SUB_BITS = 1

def len_code(v):
    if v < 16:
        return v
    b = v.bit_length() - 1
    sub = (v >> (b - SUB_BITS)) & ((1 << SUB_BITS) - 1)
    return 16 + ((b - 4) << SUB_BITS) + sub

LEN_CODES = 16 + (64 - 4) * (1 << SUB_BITS)
KIND = {"start": 0, "r0": 1, "r1": 2, "r2": 2, "r3": 2, "d": 3, "b": 4, "t": 5}
SRC = {"r0": 0, "r1": 1, "r2": 2, "r3": 3, "d": 4}

SRC_REPEAT_DELTA, SRC_REPEAT_TARGET, SRC_DISTANCES = 5, 6, 7

def src_code(kind, dist, last_delta, last_target):
    if kind in SRC:
        return SRC[kind]
    if kind == "b":
        if dist == last_delta:
            return SRC_REPEAT_DELTA
        return SRC_DISTANCES + (LEN_CODES if dist < 0 else 0) + len_code(abs(dist) - 1)
    if dist == last_target:
        return SRC_REPEAT_TARGET
    return SRC_DISTANCES + 2 * LEN_CODES + len_code(dist - 1)

SRC_CODES = SRC_DISTANCES + 3 * LEN_CODES

def entropy(v):
    n = sum(v)
    return n * math.log2(n) - sum(x * math.log2(x) for x in v if x) if n else 0.0

def literal_contexts(followers):
    """Maps each byte value to a literal context by agglomerating `followers[b]`, the counts
    of the literal bytes that followed byte b."""
    groups = {b: (list(followers[b]), [b]) for b in range(256)}
    def merge_cost(a, b):
        m = [x + y for x, y in zip(groups[a][0], groups[b][0])]
        return entropy(m) - entropy(groups[a][0]) - entropy(groups[b][0])
    cost = {(a, b): merge_cost(a, b) for a in groups for b in groups if a < b}
    while len(groups) > LITERAL_CONTEXTS:
        a, b = min(cost, key=lambda k: (cost[k], k))
        groups[a] = ([x + y for x, y in zip(groups[a][0], groups[b][0])], groups[a][1] + groups[b][1])
        del groups[b]
        cost = {k: v for k, v in cost.items() if a not in k and b not in k}
        for c in groups:
            if c != a:
                cost[(min(a, c), max(a, c))] = merge_cost(min(a, c), max(a, c))
    ctx = [0] * 256
    for i, a in enumerate(sorted(groups)):
        for b in groups[a][1]:
            ctx[b] = i
    return ctx

def count(paths, lit_ctx):
    runs = collections.defaultdict(collections.Counter)    # by previous kind
    srcs = collections.defaultdict(collections.Counter)    # by 0 = after literals, else 1 + previous kind
    lens = collections.defaultdict(collections.Counter)    # by kind (1..5)
    lits = collections.defaultdict(collections.Counter)    # by class of previous byte

    for path in paths:
        prev, run, last_delta, last_target = 0, 0, 0, 0
        for line in open(path):
            f = line.split()
            if not f:
                continue
            if f[0] == "E":
                runs[prev][len_code(run)] += 1
                prev, run, last_delta, last_target = 0, 0, 0, 0
                continue
            if f[0] == "L":
                run += int(f[1])
                before = int(f[2], 16)
                data = bytes.fromhex(f[3]) if len(f) > 3 else b""
                for b in data:
                    lits[lit_ctx[before]][b] += 1
                    before = b
                continue
            kind, ln, dist = f[1], int(f[2]), int(f[3])
            runs[prev][len_code(run)] += 1
            srcs[0 if run else 1 + prev][src_code(kind, dist, last_delta, last_target)] += 1
            if kind == "b":
                last_delta = dist
            elif kind == "t":
                last_target = dist
            k = KIND[kind]
            lens[k][len_code(ln - 1)] += 1
            prev, run = k, 0

    return runs, srcs, lens, lits

def normalize(counter):
    total = sum(counter.values())
    budget = SCALE - ESC_FREQ
    if total == 0:
        return []
    items = sorted(counter.items())
    freqs = [(s, max(1, round(c * budget / total))) for s, c in items]
    diff = budget - sum(f for _, f in freqs)
    big = max(range(len(freqs)), key=lambda i: freqs[i][1])
    freqs[big] = (freqs[big][0], freqs[big][1] + diff)
    assert all(f >= 1 for _, f in freqs) and sum(f for _, f in freqs) == budget
    return freqs

LITERAL_SMOOTHING = float(__import__("os").environ.get("LIT_SMOOTH", "0"))

def smooth(groups):
    """Mixes each context with the set's overall frequencies (LITERAL_SMOOTHING observations),
    so that bytes a sparse context never saw cost less than an escape."""
    if not LITERAL_SMOOTHING:
        return groups
    overall = collections.Counter()
    for c in groups.values():
        overall.update(c)
    total = sum(overall.values())
    out = {}
    for ctx, c in groups.items():
        n = sum(c.values())
        mixed = {}
        for s, v in overall.items():
            m = c[s] + LITERAL_SMOOTHING * v / total
            if c[s] or m * (SCALE - ESC_FREQ) / (n + LITERAL_SMOOTHING) >= 0.5:
                mixed[s] = m
        out[ctx] = collections.Counter(mixed)
    return out

def emit_tables(groups, count):
    out = ["&["]
    for ctx in range(count):
        freqs = normalize(groups.get(ctx, collections.Counter()))
        body = ", ".join(f"({s}, {f})" for s, f in freqs)
        out.append(f"        &[{body}],")
    out.append("    ]")
    return "\n".join(out)

# Usage: gen_fast_tables.py OUT.rs DUMPS_SET0 [-- DUMPS_SET1 ...]
sets, current = [], []
for arg in sys.argv[2:]:
    if arg == "--":
        sets.append(current); current = []
    else:
        current.append(arg)
sets.append(current)

def literal_followers(paths):
    followers = [[0] * 256 for _ in range(256)]
    for path in paths:
        for line in open(path):
            f = line.split()
            if f and f[0] == "L" and len(f) > 3:
                before = int(f[2], 16)
                for b in bytes.fromhex(f[3]):
                    followers[before][b] += 1
                    before = b
    return followers

with open(sys.argv[1], "w") as fh:
    fh.write("//! Static symbol frequencies for the fast layout, learned from real file histories.\n")
    fh.write("//! Generated by `research/tools/gen_fast_tables.py`; every context sums to 4096 with the escape.\n\n")
    fh.write("use crate::fast::TableSet;\n\n")
    fh.write(f"pub(crate) const LITERAL_CONTEXTS: usize = {LITERAL_CONTEXTS};\n\n")
    fh.write(f"pub(crate) static SETS: [TableSet; {len(sets)}] = [\n")
    for paths in sets:
        lit_ctx = literal_contexts(literal_followers(paths))
        runs, srcs, lens, lits = count(paths, lit_ctx)
        fh.write("    TableSet {\n")
        fh.write("        literal_context: [\n")
        for r in range(0, 256, 16):
            fh.write("            " + ", ".join(str(c) for c in lit_ctx[r:r + 16]) + ",\n")
        fh.write("        ],\n")
        fh.write("        runs: " + emit_tables(runs, 6) + ",\n")
        fh.write("        sources: " + emit_tables(srcs, 7) + ",\n")
        fh.write("        lengths: " + emit_tables(lens, 6) + ",\n")
        fh.write("        literals: " + emit_tables(smooth(lits), LITERAL_CONTEXTS) + ",\n")
        fh.write("    },\n")
    fh.write("];\n")
