# Counts for gen_word_tables.py: NDT_WORDDUMP=1 output of level-3 encodes (research build) of
# the training files (independent of every benchmark set) from an empty base.
# Usage: python3 -I worddump.py <ndelta research build> <out.jsonl> <file list>...
import os, sys, subprocess, concurrent.futures as cf
nd, out = sys.argv[1:3]
files = [l for p in sys.argv[3:] for l in open(p).read().split("\n") if l]
empty = out + ".empty"
open(empty, "wb").close()
def run(p):
    r = subprocess.run([nd, "encode", "-3", empty, p, "-o", os.devnull], env={**os.environ, "NDT_WORDDUMP": "1"}, capture_output=True, text=True)
    return [l for l in r.stderr.splitlines() if l.startswith("{")]
with cf.ThreadPoolExecutor(2) as ex, open(out, "w") as f:
    for lines in ex.map(run, files):
        for l in lines:
            f.write(l + "\n")
os.remove(empty)
