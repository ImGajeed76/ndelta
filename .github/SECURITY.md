# Security policy

ndelta decoders are built to read deltas from people you do not trust, so bugs that break that are taken seriously.

## Report a vulnerability

Please report it privately through [GitHub's vulnerability form](https://github.com/ImGajeed76/ndelta/security/advisories/new), not in a public issue.

A useful report includes:

- the ndelta version (`ndelta --version`) and platform
- the delta and base file that trigger the problem, or a script that creates them
- what happens, and what you expected

ndelta is maintained by one person, so a reply can take a few days. You will be credited in the advisory unless you prefer not to be.

## Supported versions

Fixes go into the latest release only.

## What counts

- Memory unsafety anywhere, including the C and C++ bindings
- A delta that makes a decoder panic, abort, or hang
- Decoding that goes past `max_output` or `max_memory` beyond what the [decode options](https://docolin.com/imgajeed/ndelta/reference/rust/options) document
- The CLI writing to a path it was not asked to write to

## What does not

- Large output or memory use when no limits are set. Limits are off by default; [Decode untrusted deltas safely](https://docolin.com/imgajeed/ndelta/how-to/untrusted-deltas) explains how to set them.
- Slow decoding within the limits. Rebuilding `xz` or `zstd` data takes CPU time, and ndelta has no built-in timeout.
- A forged delta that passes `--check`. That checksum catches accidents, not attackers. Use a signature for that.

Crashes while encoding your own files are ordinary bugs. Please open an [issue](https://github.com/ImGajeed76/ndelta/issues/new/choose).
