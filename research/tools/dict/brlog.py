# brotli -q11 (no base) on each training file; logs dictionary references from the decoder.
# Usage: python3 brlog.py FILE_LIST OUT.jsonl [BROTLI_BIN]  (or set BROTLI_BIN)
import os, sys, subprocess, concurrent.futures as cf, json
lst, out = sys.argv[1:3]
B = sys.argv[3] if len(sys.argv) > 3 else os.environ.get("BROTLI_BIN", "brotli")
def run(p):
    c = subprocess.run([B, "-q", "11", "-c", p], check=True, capture_output=True).stdout
    d = subprocess.run([B, "-d", "-c"], input=c, env={**os.environ, "BR_LOG": "1"}, check=True, capture_output=True)
    refs = [tuple(map(int, l.split()[1:])) for l in d.stderr.decode().splitlines() if l.startswith("D ")]
    return p, len(c), refs
with cf.ThreadPoolExecutor(2) as ex, open(out, "w") as f:
    for p, n, refs in ex.map(run, [l for l in open(lst).read().split("\n") if l]):
        f.write(json.dumps({"p": p, "br": n, "refs": refs}) + "\n")
