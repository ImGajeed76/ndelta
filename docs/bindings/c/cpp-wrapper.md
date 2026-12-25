---
title: C++17 RAII wrapper
description: Reference for the header-only ndelta.hpp C++17 wrapper, including BytesView, Options, DecodeOptions, Encoder, Decoder, Chain, and ndelta::Error.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/bindings/c/cpp-wrapper
  type: reference
  applies_to:
    - ndelta >= 0.1
    - cpp >= 17
  language: en
  difficulty: intermediate
  time_estimate: 5m
  status: published
  aliases:
    - ndelta.hpp
    - cpp wrapper
    - c++17 ndelta
  prev: ./c-api.md
  next: ./safety-and-errors.md
---

# C++17 RAII wrapper

`include/ndelta.hpp` is a single-header C++17 wrapper over `ndelta.h` in `namespace ndelta`. All functions are `inline` (safe to include across multiple translation units), handles are RAII-managed, and non-`NDELTA_OK` status codes throw `ndelta::Error`.

## Error handling (`ndelta::Error`)

`ndelta::Error` derives from `std::runtime_error` and carries the full error detail from `ndelta`:

| Method | Return type | Meaning |
| --- | --- | --- |
| `code()` | `ndelta_error_t` | Machine-readable status code (e.g. `NDELTA_ERR_TOO_LARGE`). |
| `what()` | `const char*` | Detailed message from `ndelta_last_error_message()`. |
| `missing_feature()` | `const std::optional<std::string>&` | Missing Cargo feature name for `NDELTA_ERR_MISSING_FEATURE`. |
| `needs_earlier()` | `std::size_t` | Required history count for `NDELTA_ERR_NEEDS_EARLIER`. |

## Views and history entries

### `BytesView`

`ndelta::BytesView` is a lightweight non-owning `(const uint8_t* data, size_t len)` slice, comparable to `std::string_view`. It constructs implicitly from:

- `const std::vector<std::uint8_t>&`
- `std::string_view`
- `const std::string&`
- `const char*` (NUL-terminated string literals and C strings)
- `(const std::uint8_t*, std::size_t)`

`BytesView(std::nullptr_t)` is deleted. Like `std::string_view`, backing storage must outlive any stored `BytesView`.

### `Version`

Build oldest-first history vectors with `ndelta::Version::data(...)` and `ndelta::Version::delta(...)`:

```cpp title="Building a history vector"
std::vector<ndelta::Version> history = {
    ndelta::Version::data(v1),
    ndelta::Version::delta(delta_1_to_2),
};
```

String literals (`Version::data("hello")`) and lvalue containers work directly. Rvalue `std::string` and `std::vector<uint8_t>` overloads are `= delete` so stored `Version` entries cannot silently dangle to a destroyed temporary.

## `Options` and `DecodeOptions`

Both classes are copyable and movable RAII handles with fluent builder methods:

```cpp title="Fluent builder chaining"
auto enc_opts = ndelta::Options::level(5)
                    .check(true)
                    .threads(4)
                    .limit("index-bits", 24);

auto dec_opts = ndelta::DecodeOptions()
                    .max_output(64 * 1024 * 1024)
                    .max_memory(128 * 1024 * 1024)
                    .threads(4);
```

- **Full setter parity:** `Options` mirrors all C setters by name (`check`, `threads`, `max_slowdown`, `search_depth`, `big_streams`, `history_window`, `history_bytes`, `history_refs`, all 14 layer switches, and `limit`), plus `history_window_count()`. `DecodeOptions` mirrors `max_output`, `max_memory`, `threads`, `stream_ahead`, and `xz_memory`.
- **Safe rvalue chaining:** setters have `&` overloads returning `T&` and `&&` overloads returning `T` by value, so `const auto& opts = ndelta::Options::level(3).check(true);` never dangles.
- **Moved-from safety:** using or copying a moved-from `Options` or `DecodeOptions` through any wrapper method, free function, or `raw_checked()` throws `ndelta::Error` with `NDELTA_ERR_INVALID_ARGUMENT` rather than silently falling back to `NULL` (unbounded) defaults. The low-level `raw()` accessor returns `nullptr` on a moved-from handle without throwing; prefer `raw_checked()` when interoperating with the C API directly.
- **Optional setters:** passing `std::nullopt` to `max_slowdown`, `history_window`, `history_bytes`, `history_refs`, `limit`, `max_memory`, `stream_ahead`, or `xz_memory` calls the corresponding `ndelta_*_clear_*` C function.

## Free functions, `Encoder`, `Decoder`, and `Info`

| C++ API | Equivalent C API | Return type |
| --- | --- | --- |
| `ndelta::version()` | `ndelta_version` | `std::string_view` |
| `ndelta::encode(base, newer [, opts])` | `ndelta_encode` | `std::vector<std::uint8_t>` |
| `ndelta::decode(base, delta [, dec_opts])` | `ndelta_decode` | `std::vector<std::uint8_t>` |
| `ndelta::decoded_len(base_len, delta)` | `ndelta_decoded_len` | `std::size_t` |
| `ndelta::inspect(base_len, delta)` | `ndelta_inspect` | `ndelta::Info` |
| `ndelta::inspect_delta(delta)` | `ndelta_inspect_delta` | `ndelta::Info` |
| `ndelta::encode_history(hist, newer [, opts])` | `ndelta_encode_history` | `std::vector<std::uint8_t>` |
| `ndelta::decode_history(hist, delta [, dec_opts])` | `ndelta_decode_history` | `std::vector<std::uint8_t>` |

`ndelta::Encoder` and `ndelta::Decoder` are move-only handles exposing `encode`, `encode_history`, `decode`, and `decode_history` with the same signatures.

`ndelta::Info` owns its extracted metadata: `std::optional<std::size_t> output_len`, `std::size_t versions_needed`, `bool checked`, and `std::vector<std::string> features`.

## Stateful `Chain`

`ndelta::Chain` is move-only and wraps `ndelta_chain_t`:

- `Chain()` or `Chain(opts)` starts an empty chain. A reader chain needs `history_window` and `history_bytes` at least as large as the writer's (or unlimited), else reads referencing evicted versions throw `NDELTA_ERR_NEEDS_EARLIER`.
- `Chain::after(history, opts, dec_opts)` seeds a chain from an oldest-first history. Overloads accept references, pointers, or `nullptr` (for example, `Chain::after(hist, nullptr, dec_opts)` uses default encode options with bounded decode options).
- `push(new_data)` encodes and records a new version, returning the delta as `std::vector<std::uint8_t>`.
- `read(delta [, dec_opts])` decodes and records a version, returning an owned `std::vector<std::uint8_t>`.
- `read_ref(delta [, dec_opts])` decodes and records a version without copying, returning a `BytesView` into the chain's stored latest version (valid until the next mutating call on the chain or its destruction; lvalue `Chain` only, deleted on rvalues).
- `latest()` returns `std::optional<BytesView>` for the latest stored version (valid until the next mutating call on the chain or its destruction; lvalue `Chain` only, deleted on rvalues).
- `len()` and `empty()` inspect the retained window count.

!!! note "Exception guarantee on Chain::push and Chain::read"
    `push` and `read` provide the basic exception guarantee: if copying the result into `std::vector<std::uint8_t>` throws `std::bad_alloc`, the underlying chain has already recorded the new version. Use `read_ref` to decode without allocating a copy.

### Complete C++17 `Chain` example

```cpp title="chain_example.cpp"
#include <iostream>
#include <string>
#include <string_view>
#include "ndelta.hpp"

static std::string_view as_text(ndelta::BytesView v) {
    return {reinterpret_cast<const char*>(v.data), v.len};
}

int main() {
    auto enc_opts = ndelta::Options::level(3).check(true);
    auto dec_opts = ndelta::DecodeOptions()
                        .max_output(1024 * 1024)
                        .max_memory(16 * 1024 * 1024);

    ndelta::Chain writer(enc_opts);
    ndelta::Chain reader;

    const std::string v1 = "alpha beta gamma delta repeated text\n";
    const std::string v2 = "completely rewritten second document\n";
    const std::string v3 = v1;  // exact revert to v1

    auto d1 = writer.push(v1);
    auto d2 = writer.push(v2);
    auto d3 = writer.push(v3);

    // Zero-copy reads: consume each view before the next mutating call
    if (as_text(reader.read_ref(d1, dec_opts)) != v1) return 1;
    if (as_text(reader.read_ref(d2, dec_opts)) != v2) return 1;
    if (as_text(reader.read_ref(d3, dec_opts)) != v3) return 1;

    std::cout << "revert delta: " << d3.size() << " B\n";
}
```
