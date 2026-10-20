# Credits

ndelta-sais is ndelta's own code. What it builds on:

- The algorithm: Ge Nong, Sen Zhang and Wai Hong Chan, "Two Efficient Algorithms for Linear
  Time Suffix Array Construction", IEEE Transactions on Computers 60(10), 2011 (SA-IS).
- Techniques known from Yuta Mori's sais-lite (MIT) and Ilya Grebnov's libsais
  (Apache-2.0): marking in each entry whether the suffix before it is S, so that the induce
  scans need no type lookups; comparing LMS substrings by their lengths first; prefetching
  the symbols of entries a few steps ahead in the scans. No code was taken from either.
- divsufsort (Yuta Mori's algorithm; the `divsufsort` crate, MIT) is the reference in this
  crate's tests and fuzz target only.
