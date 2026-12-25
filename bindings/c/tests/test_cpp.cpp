#undef NDEBUG
#include <cassert>
#include <cstdlib>
#include <iostream>
#include <string>
#include <thread>
#include <type_traits>
#include <vector>

#include "ndelta.hpp"

static std::string to_str(const std::vector<std::uint8_t>& v) {
    return std::string(v.begin(), v.end());
}

static std::string to_str(ndelta::BytesView v) {
    if (!v.data || v.len == 0) return {};
    return std::string(reinterpret_cast<const char*>(v.data), v.len);
}

// Verify TLS teardown safety: calling ndelta during a thread_local destructor
// must never abort the process (internal TLS caches may cause encode/decode to
// return NDELTA_ERR_PANIC cleanly, and error getters/handle frees must succeed).
struct TlsTeardownProbe {
    ndelta::Chain chain;
    TlsTeardownProbe() : chain(ndelta::Options::level(1).check(true)) {}
    ~TlsTeardownProbe() {
        try {
            auto d = chain.push("tls teardown payload");
            (void)d;
        } catch (const ndelta::Error& e) {
            if (e.code() != NDELTA_ERR_PANIC) {
                std::abort();
            }
        } catch (...) {
            std::abort();
        }
        // Error getters and handle destructors must remain panic-free during TLS teardown.
        (void)ndelta_last_error_message();
        (void)ndelta_last_error_missing_feature();
        (void)ndelta_last_error_needs_earlier();
    }
};

int main() {
    assert(ndelta::version() == "0.1.0");

    // 1. String literal BytesView & non-dangling rvalue Options chaining
    const auto& chained_opts = ndelta::Options::level(3).check(true).threads(1);
    auto lit_delta = ndelta::encode("hello world\n", "hello ndelta\n", chained_opts);
    auto lit_rebuilt = ndelta::decode("hello world\n", lit_delta);
    assert(to_str(lit_rebuilt) == "hello ndelta\n");

    // 2. One-shot roundtrip with options & check
    const std::string v1 = "Hello from C++17!\nShared paragraph line one.\nShared paragraph line two.\n";
    const std::string v2 = "Hello from ndelta C++17!\nShared paragraph line one.\nShared paragraph line two.\n";

    auto opts = ndelta::Options::level(5)
                    .check(true)
                    .threads(1)
                    .limit("index-bits", 20);
    auto delta = ndelta::encode(v1, v2, opts);
    assert(ndelta::decoded_len(v1.size(), delta) == v2.size());

    auto info = ndelta::inspect(v1.size(), delta);
    assert(info.output_len.has_value() && *info.output_len == v2.size());
    assert(info.versions_needed == 1);
    assert(info.checked);

    auto dinfo = ndelta::inspect_delta(delta);
    assert(dinfo.checked && dinfo.versions_needed == 1);

    auto rebuilt = ndelta::decode(v1, delta);
    assert(to_str(rebuilt) == v2);

    // 3. Typed exceptions: max_output -> NDELTA_ERR_TOO_LARGE
    bool caught_too_large = false;
    try {
        auto dopts = ndelta::DecodeOptions().max_output(8);
        (void)ndelta::decode(v1, delta, dopts);
    } catch (const ndelta::Error& e) {
        caught_too_large = (e.code() == NDELTA_ERR_TOO_LARGE);
    }
    assert(caught_too_large);

    // 4. Moved-from Options and DecodeOptions must throw INVALID_ARGUMENT (never silently drop limits!)
    {
        auto live_dopts = ndelta::DecodeOptions().max_output(8);
        auto moved_dopts = std::move(live_dopts);
        bool caught_moved_dec = false;
        try {
            (void)ndelta::decode(v1, delta, live_dopts);
        } catch (const ndelta::Error& e) {
            caught_moved_dec = (e.code() == NDELTA_ERR_INVALID_ARGUMENT);
        }
        assert(caught_moved_dec);

        bool caught_moved_copy = false;
        try {
            ndelta::DecodeOptions bad_copy(live_dopts);
            (void)bad_copy;
        } catch (const ndelta::Error& e) {
            caught_moved_copy = (e.code() == NDELTA_ERR_INVALID_ARGUMENT);
        }
        assert(caught_moved_copy);

        // Self-move must leave handle valid
        auto* dopts_ptr = &moved_dopts;
        moved_dopts = std::move(*dopts_ptr);
        assert(moved_dopts.raw() != nullptr);

        auto live_opts = ndelta::Options::level(3).check(true);
        auto moved_opts = std::move(live_opts);
        bool caught_moved_enc = false;
        try {
            (void)ndelta::encode(v1, v2, live_opts);
        } catch (const ndelta::Error& e) {
            caught_moved_enc = (e.code() == NDELTA_ERR_INVALID_ARGUMENT);
        }
        assert(caught_moved_enc);

        auto* opts_ptr = &moved_opts;
        moved_opts = std::move(*opts_ptr);
        assert(moved_opts.raw() != nullptr);
    }

    // 5. Invalid limit throws NDELTA_ERR_INVALID_ARGUMENT
    bool caught_invalid_limit = false;
    try {
        ndelta::Options().limit("does-not-exist", 1);
    } catch (const ndelta::Error& e) {
        caught_invalid_limit = (e.code() == NDELTA_ERR_INVALID_ARGUMENT);
    }
    assert(caught_invalid_limit);

    // 6. Reusable Encoder/Decoder + move & self-move semantics
    ndelta::Encoder enc;
    ndelta::Decoder dec;
    ndelta::Encoder enc2 = std::move(enc);
    ndelta::Decoder dec2 = std::move(dec);
    auto* enc2_ptr = &enc2;
    auto* dec2_ptr = &dec2;
    enc2 = std::move(*enc2_ptr);
    dec2 = std::move(*dec2_ptr);
    auto d2 = enc2.encode(v1, v2, opts);
    assert(d2 == delta);
    assert(to_str(dec2.decode(v1, d2)) == v2);

    // 7. Multi-version history, Chain, Chain(nullptr), Chain::after(hist, opts), read_ref, self-push aliasing
    const std::string a = "version A content repeated repeated repeated repeated repeated\n";
    const std::string b = "version B completely different body with unrelated symbols 12345\n";
    const std::string c = a;  // revert to A

    ndelta::Chain default_from_null(nullptr);
    assert(default_from_null.empty());

    ndelta::Chain writer(ndelta::Options::level(3));
    ndelta::Chain reader;
    ndelta::Chain reader_ref;
    assert(writer.empty());
    auto da = writer.push(a);
    auto db = writer.push(b);
    auto dc = writer.push(c);
    assert(dc.size() == 1);  // 1-byte revert

    assert(to_str(reader.read(da)) == a);
    assert(to_str(reader.read(db)) == b);
    assert(to_str(reader.read(dc)) == c);
    assert(to_str(reader_ref.read_ref(da)) == a);
    assert(to_str(reader_ref.read_ref(db)) == b);
    assert(to_str(reader_ref.read_ref(dc)) == c);
    assert(reader.len() == 3);
    assert(reader.latest().has_value());
    assert(reader.latest()->len == c.size());

    // Self-move on Chain
    auto* reader_ptr = &reader;
    reader = std::move(*reader_ptr);
    assert(reader.len() == 3);

    // Self-push aliasing regression: chain.push(*chain.latest()) with check + window(0) / bytes(0)
    for (int mode = 0; mode < 2; ++mode) {
        auto copts = ndelta::Options::level(3).check(true);
        if (mode == 0) copts.history_window(0);
        else copts.history_bytes(0);
        ndelta::Chain alias_chain(copts);
        (void)alias_chain.push(a);
        auto dself = alias_chain.push(*alias_chain.latest());
        assert(to_str(ndelta::decode(a, dself)) == a);
    }

    // Wrong history length triggers NDELTA_ERR_NEEDS_EARLIER with count == 2
    bool caught_needs = false;
    try {
        (void)ndelta::decode(b, dc);
    } catch (const ndelta::Error& e) {
        caught_needs = (e.code() == NDELTA_ERR_NEEDS_EARLIER && e.needs_earlier() == 2);
    }
    assert(caught_needs);

    // encode_history / decode_history, string-literal Version::data, and Chain::after overloads
    std::vector<ndelta::Version> lit_hist = { ndelta::Version::data("hello world\n") };
    auto lit_hd = ndelta::encode_history(lit_hist, "hello ndelta\n");
    assert(to_str(ndelta::decode_history(lit_hist, lit_hd)) == "hello ndelta\n");

    std::vector<ndelta::Version> hist = {
        ndelta::Version::data(a),
        ndelta::Version::delta(db),
    };
    auto dh = ndelta::encode_history(hist, c);
    assert(to_str(ndelta::decode_history(hist, dh)) == c);

    auto seeded = ndelta::Chain::after(hist, ndelta::Options::level(3));
    assert(seeded.len() == 2);
    assert(to_str(seeded.read_ref(dh)) == c);

    auto dec_lim = ndelta::DecodeOptions().max_output(1 << 20).max_memory(16 << 20);
    auto seeded_default_enc = ndelta::Chain::after(hist, nullptr, dec_lim);
    assert(seeded_default_enc.len() == 2);
    assert(to_str(seeded_default_enc.read_ref(dh, dec_lim)) == c);

    // 8. Multi-threaded C++ usage + thread_local destructor teardown probe
    std::vector<std::thread> workers;
    for (int i = 0; i < 4; ++i) {
        workers.emplace_back([i]() {
            thread_local TlsTeardownProbe probe;
            (void)probe.chain.push("init");
            ndelta::Encoder local_enc;
            ndelta::Decoder local_dec;
            std::string s1 = "worker " + std::to_string(i) + " base content 1234567890";
            std::string s2 = "worker " + std::to_string(i) + " next content 1234567890!";
            auto dd = local_enc.encode(s1, s2);
            assert(to_str(local_dec.decode(s1, dd)) == s2);
        });
    }
    for (auto& t : workers) t.join();

    std::cout << "C++17 tests: all passed!\n";
    return 0;
}
