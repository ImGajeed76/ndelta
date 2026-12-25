# C and C++ bindings (`bindings/c`)

`ndelta-c` exposes the `ndelta` Rust library over a C11 ABI (`include/ndelta.h`) plus an optional header-only C++17 RAII wrapper (`include/ndelta.hpp`).

Any language with C FFI (C, C++, Go `cgo`, Python `ctypes`/`cffi`, Zig, Swift, C#, Ruby, LuaJIT) can link against `libndelta` directly.

## Build

Requires Rust 1.92+. Build from `bindings/c/` (zero external Rust dependencies):

```bash
cd bindings/c
cargo build --release
```

Outputs in `bindings/c/target/release/`:
- Linux: `libndelta.so` (shared, with `SONAME=libndelta.so`), `libndelta.a` (static)
- macOS: `libndelta.dylib` (shared, with `@rpath/libndelta.dylib`), `libndelta.a` (static)
- Windows (MSVC): `ndelta.dll`, `ndelta.dll.lib` (import lib), `ndelta.lib` (static)
- Windows (GNU): `ndelta.dll`, `libndelta.dll.a` (import lib), `libndelta.a` (static)

To trim binary size, forward any subset of `ndelta` Cargo features:

```bash
cargo build --release --no-default-features --features std
```

Headers live in `bindings/c/include/`:
- `ndelta.h` (C11)
- `ndelta.hpp` (C++17, header-only wrapper around `ndelta.h`)

## Installing headers and `pkg-config`

```bash
PREFIX=/usr/local
LIBDIR="$PREFIX/lib"

install -d "$PREFIX/include" "$LIBDIR/pkgconfig"
install -m 644 include/ndelta.h include/ndelta.hpp "$PREFIX/include/"
install -m 755 target/release/libndelta.so "$LIBDIR/"
install -m 644 target/release/libndelta.a "$LIBDIR/"
sed -e "s|@PREFIX@|$PREFIX|g" \
    -e "s|@LIBDIR@|$LIBDIR|g" \
    -e "s|@VERSION@|0.1.0|g" \
    ndelta.pc.in > "$LIBDIR/pkgconfig/ndelta.pc"
```

Note: `Libs.private` in `ndelta.pc.in` targets Linux glibc (`-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc`). On other targets, run `cargo rustc --release --crate-type staticlib -- --print native-static-libs` to inspect the exact static link flags.

## Safety notes

- **Untrusted deltas:** passing `NULL` for decode options allows unbounded output size and memory. When decoding untrusted input, always create a `ndelta_decode_options_t` (or `ndelta::DecodeOptions`) and set both `max_output` and `max_memory`.
- **Thread stack size:** release builds require at least 256 KiB of thread stack (debug builds need ~512 KiB; 1 MiB or more is recommended in all builds). On platforms with small default pthread stacks (such as musl's 128 KiB default), configure a larger stack before calling `ndelta_*`.
- **Thread safety:** opaque handles are not safe for concurrent mutation; keep one handle per thread or synchronize externally.

## C11 example

```c
#include <stdio.h>
#include <string.h>
#include "ndelta.h"

int main(void) {
    const char *v1 = "hello world\n";
    const char *v2 = "hello ndelta\n";

    ndelta_options_t *opts = ndelta_options_level(3);
    ndelta_options_set_check(opts, true);

    ndelta_buf_t delta = {0};
    ndelta_error_t err = ndelta_encode(
        (const uint8_t *)v1, strlen(v1),
        (const uint8_t *)v2, strlen(v2),
        opts, &delta
    );
    ndelta_options_free(opts);
    if (err != NDELTA_OK) {
        fprintf(stderr, "encode failed: %s\n", ndelta_last_error_message());
        return 1;
    }

    ndelta_buf_t rebuilt = {0};
    err = ndelta_decode(
        (const uint8_t *)v1, strlen(v1),
        delta.data, delta.len,
        NULL, &rebuilt
    );
    ndelta_buf_free(&delta);
    if (err != NDELTA_OK) {
        fprintf(stderr, "decode failed: %s\n", ndelta_last_error_message());
        return 1;
    }

    printf("rebuilt (%zu B): %.*s", rebuilt.len, (int)rebuilt.len, (const char *)rebuilt.data);
    ndelta_buf_free(&rebuilt);
    return 0;
}
```

Compile and link (shared or static):

```bash
# Shared library
cc -std=c11 -Iinclude example.c -Ltarget/release -Wl,-rpath,target/release -lndelta -o example

# Static library (Linux)
cc -std=c11 -Iinclude example.c target/release/libndelta.a -lpthread -ldl -lm -o example
```

## C++17 example

```cpp
#include <cassert>
#include <iostream>
#include <string>
#include "ndelta.hpp"

int main() {
    auto opts = ndelta::Options::level(3).check(true);
    auto delta = ndelta::encode("hello world\n", "hello ndelta\n", opts);
    auto rebuilt = ndelta::decode("hello world\n", delta);
    std::string text(rebuilt.begin(), rebuilt.end());
    assert(text == "hello ndelta\n");
    std::cout << "delta: " << delta.size() << " B\n";
}
```

```bash
c++ -std=c++17 -Iinclude example.cpp -Ltarget/release -Wl,-rpath,target/release -lndelta -o example_cpp
```

## API coverage

Included in the v0.1 C/C++ API:
- One-shot encode and decode (`ndelta_encode`, `ndelta_decode`)
- Full encode `Options` (levels `0..=6`, checksum, threads, slowdown cap, search depth, big streams, history caps, all 14 layer switches, and all 15 named `Limits`)
- Full `DecodeOptions` (`max_output`, `max_memory`, `threads`, `stream_ahead`, `xz_memory`)
- Inspection (`ndelta_decoded_len`, `ndelta_inspect`, `ndelta_inspect_delta`)
- Reusable `ndelta_encoder_t` and `ndelta_decoder_t` handles
- Multi-version histories (`ndelta_encode_history`, `ndelta_decode_history`, and stateful `ndelta_chain_t` including zero-copy `ndelta_chain_read_ref`)
- Thread-local error details (`ndelta_last_error_message`, `ndelta_last_error_missing_feature`, `ndelta_last_error_needs_earlier`)

Intentionally omitted from v0.1: streaming file I/O (`encode_stream`/`decode_stream`/`decode_stream_mut`), `encode_with_mut`, `Limits::ALL` enumeration, `Chain::options`, and `Chain::clone`.

## Running tests

```bash
cd bindings/c
cargo build
cc -std=c11 -Wall -Wextra -Wpedantic -Werror -Iinclude tests/test_c.c \
  -Ltarget/debug -Wl,-rpath,target/debug -lndelta -lpthread -o target/test_c
./target/test_c

c++ -std=c++17 -Wall -Wextra -Wpedantic -Werror -Iinclude tests/test_cpp.cpp \
  -Ltarget/debug -Wl,-rpath,target/debug -lndelta -lpthread -o target/test_cpp
./target/test_cpp
```
