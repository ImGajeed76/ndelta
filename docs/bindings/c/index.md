---
title: C and C++ bindings
description: Build, link, and embed ndelta from C11, C++17, or any language with C FFI using libndelta.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/bindings/c/index
  type: how-to
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
    - c >= 11
    - cpp >= 17
  language: en
  difficulty: beginner
  time_estimate: 5m
  status: published
  aliases:
    - c bindings
    - cpp bindings
    - libndelta
    - c ffi
  prev: ../../reference/format.md
  next: ./c-api.md
---

# C and C++ bindings

`bindings/c` builds `ndelta` into a native C shared and static library (`libndelta`) with a C11 header (`ndelta.h`) and an optional header-only C++17 RAII wrapper (`ndelta.hpp`). It has zero external Rust dependencies and can also be called from any language with C FFI (Go `cgo`, Python `ctypes`/`cffi`, Zig, Swift, C#, Ruby, or LuaJIT).

## Pages in this section

!!! cards { cols=2 }
    - [C11 API reference](./c-api.md){ icon=code }
      Core types, encode/decode, options, limits, inspection, histories, and `ndelta_chain_t`.

    - [C++17 RAII wrapper](./cpp-wrapper.md){ icon=layers }
      Header-only `ndelta.hpp`: `BytesView`, `Options`, `DecodeOptions`, `Chain`, and `ndelta::Error`.

    - [Memory, errors, and safety](./safety-and-errors.md){ icon=shield }
      Ownership, untrusted decode caps, thread stack size, status codes, and thread-local errors.

    - [Encoder limits](../../reference/limits.md){ icon=sliders }
      All 15 named limits, defaults, ranges, and when to raise or lower them.

## Build `libndelta`

Requires Rust 1.92+. Build from `bindings/c/` in the repository:

```bash
git clone https://github.com/ImGajeed76/ndelta
cd ndelta/bindings/c
cargo build --release
```

Outputs land in `bindings/c/target/release/`:

| Platform | Shared library | Static library |
| --- | --- | --- |
| Linux | `libndelta.so` (`SONAME=libndelta.so`) | `libndelta.a` |
| macOS | `libndelta.dylib` (`@rpath/libndelta.dylib`) | `libndelta.a` |
| Windows (MSVC) | `ndelta.dll` (+ `ndelta.dll.lib`) | `ndelta.lib` |
| Windows (GNU) | `ndelta.dll` (+ `libndelta.dll.a`) | `libndelta.a` |

Headers live in `bindings/c/include/` (`ndelta.h` and `ndelta.hpp`).

To trim binary size, forward any subset of [Cargo features](../../reference/cargo-features.md):

```bash
cargo build --release --no-default-features --features std
```

??? note "Install headers and pkg-config (ndelta.pc) on Linux"
    Install the headers, libraries, and generated `ndelta.pc` into a prefix such as `/usr/local` (system prefixes typically require `sudo`, plus `sudo ldconfig` so the dynamic loader finds `libndelta.so`):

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

    Link dynamically with `pkg-config --cflags --libs ndelta`. When both `libndelta.so` and `libndelta.a` are installed side by side, `-lndelta` still picks the shared library even with `--static`; to force static linkage, pass `libndelta.a` directly (or `-l:libndelta.a`) together with the private system libraries (`-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc`).

    `Libs.private` in `ndelta.pc.in` targets Linux glibc. On other platforms, inspect the exact native static libraries with:

    ```bash
    cargo rustc --release --crate-type staticlib -- \
      --print native-static-libs
    ```

## Quickstart

=== "C11"
    ```c title="example.c"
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
            fprintf(stderr, "encode failed: %s\n",
                    ndelta_last_error_message());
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
            fprintf(stderr, "decode failed: %s\n",
                    ndelta_last_error_message());
            return 1;
        }

        printf("rebuilt (%zu B): %.*s",
               rebuilt.len, (int)rebuilt.len, (const char *)rebuilt.data);
        ndelta_buf_free(&rebuilt);
        return 0;
    }
    ```

    Compile and run from `bindings/c/` (the relative rpath expects `target/release/libndelta.so` from that directory):

    ```bash
    # Shared
    cc -std=c11 -Iinclude example.c \
      -Ltarget/release -Wl,-rpath,target/release -lndelta -o example

    # Static (Linux)
    cc -std=c11 -Iinclude example.c \
      target/release/libndelta.a -lpthread -ldl -lm -o example
    ```

=== "C++17"
    ```cpp title="example.cpp"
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

    Compile and run from `bindings/c/`:

    ```bash
    c++ -std=c++17 -Iinclude example.cpp \
      -Ltarget/release -Wl,-rpath,target/release -lndelta -o example_cpp
    ```

!!! warning "Untrusted deltas and thread stack size"
    - Passing `NULL` for decode options leaves output size and memory **unbounded**. For untrusted deltas, always pass a `ndelta_decode_options_t` (or `ndelta::DecodeOptions`) with both `max_output` and `max_memory` set.
    - Release builds need at least **256 KiB** of thread stack (debug builds need ~512 KiB; **1 MiB** or more recommended). Increase the pthread stack size on platforms with small defaults such as musl (128 KiB).

    See [Memory, errors, and safety](./safety-and-errors.md) for the full contract.

## API scope (v0.1)

| Included | Intentionally omitted in v0.1 |
| --- | --- |
| One-shot encode and decode | Streaming file I/O (`encode_stream`, `decode_stream`, `decode_stream_mut`) |
| Full `Options`, all 14 layer switches, all 15 named `Limits` | In-place `encode_with_mut` |
| Full `DecodeOptions` (`max_output`, `max_memory`, `threads`, `stream_ahead`, `xz_memory`) | Runtime `Limits::ALL` enumeration |
| Header inspection (`decoded_len`, `inspect`, `inspect_delta`) | `Chain::options` and `Chain::clone` |
| Reusable `Encoder` and `Decoder` handles | |
| Multi-version histories and stateful `Chain` (including zero-copy `read_ref`) | |
| Thread-local error details (`message`, `missing_feature`, `needs_earlier`) | |
