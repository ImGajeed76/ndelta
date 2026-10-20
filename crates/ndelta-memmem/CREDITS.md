# Credits

ndelta-memmem is ndelta's own code. Ideas it builds on:

- Comparing two bytes of the needle at many positions at once and checking the full needle
  only where both match: Wojciech Muła, "SIMD-friendly algorithms for substring searching"
  (http://0x80.pl/articles/simd-strfind.html).
- Choosing those two bytes as the needle's rarest by a fixed table of byte frequencies:
  the `memchr` crate by Andrew Gallant (MIT or Unlicense) uses this idea. Our table is
  measured on ndelta's own tuning corpora; no code was taken from `memchr`, which serves
  only as the reference in this crate's tests and fuzz target.
