// Header-only C++17 RAII wrapper over `ndelta.h`.
//
// Notes:
//   - `BytesView` is a non-owning view (like `std::string_view`); the backing
//     buffer must stay alive for as long as the view is used.
//   - Passing a moved-from `Options` or `DecodeOptions` to any operation or
//     copy throws `Error(NDELTA_ERR_INVALID_ARGUMENT, ...)` rather than
//     silently falling back to unbounded defaults.
//   - `Chain::push` and `Chain::read` provide the basic exception guarantee:
//     if copying the result into `std::vector<uint8_t>` throws `std::bad_alloc`,
//     the chain has already recorded the new version. Use `Chain::read_ref`
//     to read without allocating a copy.

#ifndef NDELTA_HPP
#define NDELTA_HPP

#include "ndelta.h"

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace ndelta {

class Error : public std::runtime_error {
public:
    Error(ndelta_error_t code,
          std::string message,
          std::optional<std::string> missing_feature = std::nullopt,
          std::size_t needs_earlier = 0)
        : std::runtime_error(std::move(message)),
          code_(code),
          missing_feature_(std::move(missing_feature)),
          needs_earlier_(needs_earlier) {}

    ndelta_error_t code() const noexcept { return code_; }
    const std::optional<std::string>& missing_feature() const noexcept { return missing_feature_; }
    std::size_t needs_earlier() const noexcept { return needs_earlier_; }

private:
    ndelta_error_t code_;
    std::optional<std::string> missing_feature_;
    std::size_t needs_earlier_;
};

namespace detail {

[[noreturn]] inline void throw_last(ndelta_error_t err) {
    const char* detail_msg = ndelta_last_error_message();
    std::string msg = (detail_msg && detail_msg[0] != '\0')
                          ? std::string(detail_msg)
                          : std::string(ndelta_error_message(err));
    std::optional<std::string> feat;
    if (const char* f = ndelta_last_error_missing_feature(); f != nullptr) {
        feat = std::string(f);
    }
    std::size_t needed = ndelta_last_error_needs_earlier();
    throw Error(err, std::move(msg), std::move(feat), needed);
}

inline void check(ndelta_error_t err) {
    if (err != NDELTA_OK) {
        throw_last(err);
    }
}

inline std::vector<std::uint8_t> take_buf(ndelta_buf_t& buf) {
    struct Guard {
        ndelta_buf_t* b;
        ~Guard() { ndelta_buf_free(b); }
    } guard{&buf};
    if (buf.data == nullptr || buf.len == 0) {
        return {};
    }
    return std::vector<std::uint8_t>(buf.data, buf.data + buf.len);
}

}  // namespace detail

// Non-owning byte slice (comparable to `std::string_view`).
// Backing storage must outlive any stored `BytesView`.
struct BytesView {
    const std::uint8_t* data = nullptr;
    std::size_t len = 0;

    constexpr BytesView() noexcept = default;
    constexpr BytesView(const std::uint8_t* ptr, std::size_t n) noexcept : data(ptr), len(n) {}
    BytesView(const std::vector<std::uint8_t>& v) noexcept : data(v.data()), len(v.size()) {}
    BytesView(std::string_view sv) noexcept
        : data(reinterpret_cast<const std::uint8_t*>(sv.data())), len(sv.size()) {}
    BytesView(const std::string& s) noexcept
        : data(reinterpret_cast<const std::uint8_t*>(s.data())), len(s.size()) {}
    BytesView(const char* s) noexcept
        : data(reinterpret_cast<const std::uint8_t*>(s)), len(s ? std::strlen(s) : 0) {}
    BytesView(std::nullptr_t) = delete;
};

struct Info {
    std::optional<std::size_t> output_len;
    std::size_t versions_needed = 0;
    bool checked = false;
    std::vector<std::string> features;

    static Info take(ndelta_info_t& raw) {
        struct Guard {
            ndelta_info_t* i;
            ~Guard() { ndelta_info_free(i); }
        } guard{&raw};
        Info out;
        if (raw.has_output_len) {
            out.output_len = raw.output_len;
        }
        out.versions_needed = raw.versions_needed;
        out.checked = raw.checked;
        out.features.reserve(raw.features_len);
        for (std::size_t idx = 0; idx < raw.features_len; ++idx) {
            if (raw.features[idx] != nullptr) {
                out.features.emplace_back(raw.features[idx]);
            }
        }
        return out;
    }
};

// Non-owning history entry. Rejects temporary owning containers so entries
// stored in a `std::vector<Version>` cannot silently dangle.
struct Version {
    ndelta_version_kind_t kind;
    BytesView bytes;

    static constexpr Version data(BytesView b) noexcept { return {NDELTA_VERSION_DATA, b}; }
    static constexpr Version delta(BytesView b) noexcept { return {NDELTA_VERSION_DELTA, b}; }
    static Version data(const char* s) noexcept { return {NDELTA_VERSION_DATA, BytesView(s)}; }
    static Version delta(const char* s) noexcept { return {NDELTA_VERSION_DELTA, BytesView(s)}; }

    static Version data(const std::string&&) = delete;
    static Version data(const std::vector<std::uint8_t>&&) = delete;
    static Version delta(const std::string&&) = delete;
    static Version delta(const std::vector<std::uint8_t>&&) = delete;

    constexpr ndelta_version_t to_c() const noexcept {
        return ndelta_version_t{kind, bytes.data, bytes.len};
    }
};

class Options {
public:
    Options() : raw_(ndelta_options_new()) {
        if (!raw_) detail::throw_last(NDELTA_ERR_PANIC);
    }

    static Options level(std::uint8_t lvl) {
        ndelta_options_t* p = ndelta_options_level(lvl);
        if (!p) detail::throw_last(NDELTA_ERR_PANIC);
        return Options(p);
    }

    Options(const Options& other) : raw_(ndelta_options_clone(other.raw_checked())) {
        if (!raw_) detail::throw_last(NDELTA_ERR_PANIC);
    }

    Options& operator=(const Options& other) {
        if (this != &other) {
            ndelta_options_t* copy = ndelta_options_clone(other.raw_checked());
            if (!copy) detail::throw_last(NDELTA_ERR_PANIC);
            ndelta_options_free(raw_);
            raw_ = copy;
        }
        return *this;
    }

    Options(Options&& other) noexcept : raw_(other.raw_) { other.raw_ = nullptr; }

    Options& operator=(Options&& other) noexcept {
        if (this != &other) {
            ndelta_options_free(raw_);
            raw_ = other.raw_;
            other.raw_ = nullptr;
        }
        return *this;
    }

    ~Options() { ndelta_options_free(raw_); }

    const ndelta_options_t* raw() const noexcept { return raw_; }

    const ndelta_options_t* raw_checked() const {
        if (!raw_) {
            throw Error(NDELTA_ERR_INVALID_ARGUMENT, "cannot use moved-from ndelta::Options");
        }
        return raw_;
    }

    std::size_t history_window_count() const {
        return ndelta_options_history_window_count(raw_checked());
    }

    Options& check(bool enable) & { detail::check(ndelta_options_set_check(raw_checked_mut(), enable)); return *this; }
    Options check(bool enable) && { check(enable); return std::move(*this); }

    Options& threads(std::size_t n) & { detail::check(ndelta_options_set_threads(raw_checked_mut(), n)); return *this; }
    Options threads(std::size_t n) && { threads(n); return std::move(*this); }

    Options& max_slowdown(std::optional<std::uint16_t> percent) & {
        if (percent) {
            detail::check(ndelta_options_set_max_slowdown(raw_checked_mut(), *percent));
        } else {
            detail::check(ndelta_options_clear_max_slowdown(raw_checked_mut()));
        }
        return *this;
    }
    Options max_slowdown(std::optional<std::uint16_t> percent) && { max_slowdown(percent); return std::move(*this); }

    Options& search_depth(std::uint8_t d) & { detail::check(ndelta_options_set_search_depth(raw_checked_mut(), d)); return *this; }
    Options search_depth(std::uint8_t d) && { search_depth(d); return std::move(*this); }

    Options& big_streams(bool enable) & { detail::check(ndelta_options_set_big_streams(raw_checked_mut(), enable)); return *this; }
    Options big_streams(bool enable) && { big_streams(enable); return std::move(*this); }

    Options& history_window(std::optional<std::size_t> n) & {
        if (n) detail::check(ndelta_options_set_history_window(raw_checked_mut(), *n));
        else detail::check(ndelta_options_clear_history_window(raw_checked_mut()));
        return *this;
    }
    Options history_window(std::optional<std::size_t> n) && { history_window(n); return std::move(*this); }

    Options& history_bytes(std::optional<std::size_t> n) & {
        if (n) detail::check(ndelta_options_set_history_bytes(raw_checked_mut(), *n));
        else detail::check(ndelta_options_clear_history_bytes(raw_checked_mut()));
        return *this;
    }
    Options history_bytes(std::optional<std::size_t> n) && { history_bytes(n); return std::move(*this); }

    Options& history_refs(std::optional<std::size_t> n) & {
        if (n) detail::check(ndelta_options_set_history_refs(raw_checked_mut(), *n));
        else detail::check(ndelta_options_clear_history_refs(raw_checked_mut()));
        return *this;
    }
    Options history_refs(std::optional<std::size_t> n) && { history_refs(n); return std::move(*this); }

    Options& containers(bool enable) & { detail::check(ndelta_options_set_containers(raw_checked_mut(), enable)); return *this; }
    Options containers(bool enable) && { containers(enable); return std::move(*this); }

    Options& corrections(bool enable) & { detail::check(ndelta_options_set_corrections(raw_checked_mut(), enable)); return *this; }
    Options corrections(bool enable) && { corrections(enable); return std::move(*this); }

    Options& xz(bool enable) & { detail::check(ndelta_options_set_xz(raw_checked_mut(), enable)); return *this; }
    Options xz(bool enable) && { xz(enable); return std::move(*this); }

    Options& zstd(bool enable) & { detail::check(ndelta_options_set_zstd(raw_checked_mut(), enable)); return *this; }
    Options zstd(bool enable) && { zstd(enable); return std::move(*this); }

    Options& xz_high(bool enable) & { detail::check(ndelta_options_set_xz_high(raw_checked_mut(), enable)); return *this; }
    Options xz_high(bool enable) && { xz_high(enable); return std::move(*this); }

    Options& zstd_high(bool enable) & { detail::check(ndelta_options_set_zstd_high(raw_checked_mut(), enable)); return *this; }
    Options zstd_high(bool enable) && { zstd_high(enable); return std::move(*this); }

    Options& jvm(bool enable) & { detail::check(ndelta_options_set_jvm(raw_checked_mut(), enable)); return *this; }
    Options jvm(bool enable) && { jvm(enable); return std::move(*this); }

    Options& fonts(bool enable) & { detail::check(ndelta_options_set_fonts(raw_checked_mut(), enable)); return *this; }
    Options fonts(bool enable) && { fonts(enable); return std::move(*this); }

    Options& base64(bool enable) & { detail::check(ndelta_options_set_base64(raw_checked_mut(), enable)); return *this; }
    Options base64(bool enable) && { base64(enable); return std::move(*this); }

    Options& words(bool enable) & { detail::check(ndelta_options_set_words(raw_checked_mut(), enable)); return *this; }
    Options words(bool enable) && { words(enable); return std::move(*this); }

    Options& cm(bool enable) & { detail::check(ndelta_options_set_cm(raw_checked_mut(), enable)); return *this; }
    Options cm(bool enable) && { cm(enable); return std::move(*this); }

    Options& codesign(bool enable) & { detail::check(ndelta_options_set_codesign(raw_checked_mut(), enable)); return *this; }
    Options codesign(bool enable) && { codesign(enable); return std::move(*this); }

    Options& call_sites(bool enable) & { detail::check(ndelta_options_set_call_sites(raw_checked_mut(), enable)); return *this; }
    Options call_sites(bool enable) && { call_sites(enable); return std::move(*this); }

    Options& zstd_after(bool enable) & { detail::check(ndelta_options_set_zstd_after(raw_checked_mut(), enable)); return *this; }
    Options zstd_after(bool enable) && { zstd_after(enable); return std::move(*this); }

    Options& limit(const char* name, std::optional<std::uint64_t> value) & {
        if (value) detail::check(ndelta_options_set_limit(raw_checked_mut(), name, *value));
        else detail::check(ndelta_options_clear_limit(raw_checked_mut(), name));
        return *this;
    }
    Options limit(const char* name, std::optional<std::uint64_t> value) && {
        limit(name, value);
        return std::move(*this);
    }

private:
    explicit Options(ndelta_options_t* p) noexcept : raw_(p) {}

    ndelta_options_t* raw_checked_mut() {
        if (!raw_) {
            throw Error(NDELTA_ERR_INVALID_ARGUMENT, "cannot use moved-from ndelta::Options");
        }
        return raw_;
    }

    ndelta_options_t* raw_;
};

class DecodeOptions {
public:
    DecodeOptions() : raw_(ndelta_decode_options_new()) {
        if (!raw_) detail::throw_last(NDELTA_ERR_PANIC);
    }

    DecodeOptions(const DecodeOptions& other) : raw_(ndelta_decode_options_clone(other.raw_checked())) {
        if (!raw_) detail::throw_last(NDELTA_ERR_PANIC);
    }

    DecodeOptions& operator=(const DecodeOptions& other) {
        if (this != &other) {
            ndelta_decode_options_t* copy = ndelta_decode_options_clone(other.raw_checked());
            if (!copy) detail::throw_last(NDELTA_ERR_PANIC);
            ndelta_decode_options_free(raw_);
            raw_ = copy;
        }
        return *this;
    }

    DecodeOptions(DecodeOptions&& other) noexcept : raw_(other.raw_) { other.raw_ = nullptr; }

    DecodeOptions& operator=(DecodeOptions&& other) noexcept {
        if (this != &other) {
            ndelta_decode_options_free(raw_);
            raw_ = other.raw_;
            other.raw_ = nullptr;
        }
        return *this;
    }

    ~DecodeOptions() { ndelta_decode_options_free(raw_); }

    const ndelta_decode_options_t* raw() const noexcept { return raw_; }

    const ndelta_decode_options_t* raw_checked() const {
        if (!raw_) {
            throw Error(NDELTA_ERR_INVALID_ARGUMENT, "cannot use moved-from ndelta::DecodeOptions");
        }
        return raw_;
    }

    DecodeOptions& max_output(std::size_t bytes) & {
        detail::check(ndelta_decode_options_set_max_output(raw_checked_mut(), bytes));
        return *this;
    }
    DecodeOptions max_output(std::size_t bytes) && { max_output(bytes); return std::move(*this); }

    DecodeOptions& max_memory(std::optional<std::size_t> bytes) & {
        if (bytes) detail::check(ndelta_decode_options_set_max_memory(raw_checked_mut(), *bytes));
        else detail::check(ndelta_decode_options_clear_max_memory(raw_checked_mut()));
        return *this;
    }
    DecodeOptions max_memory(std::optional<std::size_t> bytes) && { max_memory(bytes); return std::move(*this); }

    DecodeOptions& threads(std::size_t n) & {
        detail::check(ndelta_decode_options_set_threads(raw_checked_mut(), n));
        return *this;
    }
    DecodeOptions threads(std::size_t n) && { threads(n); return std::move(*this); }

    DecodeOptions& stream_ahead(std::optional<std::size_t> bytes) & {
        if (bytes) detail::check(ndelta_decode_options_set_stream_ahead(raw_checked_mut(), *bytes));
        else detail::check(ndelta_decode_options_clear_stream_ahead(raw_checked_mut()));
        return *this;
    }
    DecodeOptions stream_ahead(std::optional<std::size_t> bytes) && { stream_ahead(bytes); return std::move(*this); }

    DecodeOptions& xz_memory(std::optional<std::size_t> bytes) & {
        if (bytes) detail::check(ndelta_decode_options_set_xz_memory(raw_checked_mut(), *bytes));
        else detail::check(ndelta_decode_options_clear_xz_memory(raw_checked_mut()));
        return *this;
    }
    DecodeOptions xz_memory(std::optional<std::size_t> bytes) && { xz_memory(bytes); return std::move(*this); }

private:
    ndelta_decode_options_t* raw_checked_mut() {
        if (!raw_) {
            throw Error(NDELTA_ERR_INVALID_ARGUMENT, "cannot use moved-from ndelta::DecodeOptions");
        }
        return raw_;
    }

    ndelta_decode_options_t* raw_;
};

namespace detail {

inline const ndelta_options_t* opt_ptr(const Options* opts) {
    return opts ? opts->raw_checked() : nullptr;
}

inline const ndelta_decode_options_t* dec_opt_ptr(const DecodeOptions* opts) {
    return opts ? opts->raw_checked() : nullptr;
}

}  // namespace detail

inline std::string_view version() noexcept { return ndelta_version(); }

inline std::vector<std::uint8_t> encode(BytesView base,
                                        BytesView new_data,
                                        const Options* opts = nullptr) {
    ndelta_buf_t out{nullptr, 0};
    detail::check(ndelta_encode(base.data, base.len, new_data.data, new_data.len,
                                detail::opt_ptr(opts), &out));
    return detail::take_buf(out);
}

inline std::vector<std::uint8_t> encode(BytesView base,
                                        BytesView new_data,
                                        const Options& opts) {
    return encode(base, new_data, &opts);
}

inline std::vector<std::uint8_t> decode(BytesView base,
                                        BytesView delta,
                                        const DecodeOptions* opts = nullptr) {
    ndelta_buf_t out{nullptr, 0};
    detail::check(ndelta_decode(base.data, base.len, delta.data, delta.len,
                                detail::dec_opt_ptr(opts), &out));
    return detail::take_buf(out);
}

inline std::vector<std::uint8_t> decode(BytesView base,
                                        BytesView delta,
                                        const DecodeOptions& opts) {
    return decode(base, delta, &opts);
}

inline std::size_t decoded_len(std::size_t base_len, BytesView delta) {
    std::size_t len = 0;
    detail::check(ndelta_decoded_len(base_len, delta.data, delta.len, &len));
    return len;
}

inline Info inspect(std::size_t base_len, BytesView delta) {
    ndelta_info_t raw{};
    detail::check(ndelta_inspect(base_len, delta.data, delta.len, &raw));
    return Info::take(raw);
}

inline Info inspect_delta(BytesView delta) {
    ndelta_info_t raw{};
    detail::check(ndelta_inspect_delta(delta.data, delta.len, &raw));
    return Info::take(raw);
}

inline std::vector<std::uint8_t> encode_history(const std::vector<Version>& history,
                                                BytesView new_data,
                                                const Options* opts = nullptr) {
    std::vector<ndelta_version_t> raw_hist;
    raw_hist.reserve(history.size());
    for (const auto& v : history) raw_hist.push_back(v.to_c());
    ndelta_buf_t out{nullptr, 0};
    detail::check(ndelta_encode_history(raw_hist.data(), raw_hist.size(), new_data.data,
                                        new_data.len, detail::opt_ptr(opts), &out));
    return detail::take_buf(out);
}

inline std::vector<std::uint8_t> encode_history(const std::vector<Version>& history,
                                                BytesView new_data,
                                                const Options& opts) {
    return encode_history(history, new_data, &opts);
}

inline std::vector<std::uint8_t> decode_history(const std::vector<Version>& history,
                                                BytesView delta,
                                                const DecodeOptions* opts = nullptr) {
    std::vector<ndelta_version_t> raw_hist;
    raw_hist.reserve(history.size());
    for (const auto& v : history) raw_hist.push_back(v.to_c());
    ndelta_buf_t out{nullptr, 0};
    detail::check(ndelta_decode_history(raw_hist.data(), raw_hist.size(), delta.data, delta.len,
                                        detail::dec_opt_ptr(opts), &out));
    return detail::take_buf(out);
}

inline std::vector<std::uint8_t> decode_history(const std::vector<Version>& history,
                                                BytesView delta,
                                                const DecodeOptions& opts) {
    return decode_history(history, delta, &opts);
}

class Encoder {
public:
    Encoder() : raw_(ndelta_encoder_new()) {
        if (!raw_) detail::throw_last(NDELTA_ERR_PANIC);
    }
    Encoder(const Encoder&) = delete;
    Encoder& operator=(const Encoder&) = delete;
    Encoder(Encoder&& other) noexcept : raw_(other.raw_) { other.raw_ = nullptr; }
    Encoder& operator=(Encoder&& other) noexcept {
        if (this != &other) {
            ndelta_encoder_free(raw_);
            raw_ = other.raw_;
            other.raw_ = nullptr;
        }
        return *this;
    }
    ~Encoder() { ndelta_encoder_free(raw_); }

    std::vector<std::uint8_t> encode(BytesView base,
                                     BytesView new_data,
                                     const Options* opts = nullptr) {
        ndelta_buf_t out{nullptr, 0};
        detail::check(ndelta_encoder_encode(raw_, base.data, base.len, new_data.data, new_data.len,
                                            detail::opt_ptr(opts), &out));
        return detail::take_buf(out);
    }

    std::vector<std::uint8_t> encode(BytesView base, BytesView new_data, const Options& opts) {
        return encode(base, new_data, &opts);
    }

    std::vector<std::uint8_t> encode_history(const std::vector<Version>& history,
                                             BytesView new_data,
                                             const Options* opts = nullptr) {
        std::vector<ndelta_version_t> raw_hist;
        raw_hist.reserve(history.size());
        for (const auto& v : history) raw_hist.push_back(v.to_c());
        ndelta_buf_t out{nullptr, 0};
        detail::check(ndelta_encoder_encode_history(raw_, raw_hist.data(), raw_hist.size(),
                                                    new_data.data, new_data.len,
                                                    detail::opt_ptr(opts), &out));
        return detail::take_buf(out);
    }

    std::vector<std::uint8_t> encode_history(const std::vector<Version>& history,
                                             BytesView new_data,
                                             const Options& opts) {
        return encode_history(history, new_data, &opts);
    }

private:
    ndelta_encoder_t* raw_;
};

class Decoder {
public:
    Decoder() : raw_(ndelta_decoder_new()) {
        if (!raw_) detail::throw_last(NDELTA_ERR_PANIC);
    }
    Decoder(const Decoder&) = delete;
    Decoder& operator=(const Decoder&) = delete;
    Decoder(Decoder&& other) noexcept : raw_(other.raw_) { other.raw_ = nullptr; }
    Decoder& operator=(Decoder&& other) noexcept {
        if (this != &other) {
            ndelta_decoder_free(raw_);
            raw_ = other.raw_;
            other.raw_ = nullptr;
        }
        return *this;
    }
    ~Decoder() { ndelta_decoder_free(raw_); }

    std::vector<std::uint8_t> decode(BytesView base,
                                     BytesView delta,
                                     const DecodeOptions* opts = nullptr) {
        ndelta_buf_t out{nullptr, 0};
        detail::check(ndelta_decoder_decode(raw_, base.data, base.len, delta.data, delta.len,
                                            detail::dec_opt_ptr(opts), &out));
        return detail::take_buf(out);
    }

    std::vector<std::uint8_t> decode(BytesView base, BytesView delta, const DecodeOptions& opts) {
        return decode(base, delta, &opts);
    }

    std::vector<std::uint8_t> decode_history(const std::vector<Version>& history,
                                             BytesView delta,
                                             const DecodeOptions* opts = nullptr) {
        std::vector<ndelta_version_t> raw_hist;
        raw_hist.reserve(history.size());
        for (const auto& v : history) raw_hist.push_back(v.to_c());
        ndelta_buf_t out{nullptr, 0};
        detail::check(ndelta_decoder_decode_history(raw_, raw_hist.data(), raw_hist.size(),
                                                    delta.data, delta.len,
                                                    detail::dec_opt_ptr(opts), &out));
        return detail::take_buf(out);
    }

    std::vector<std::uint8_t> decode_history(const std::vector<Version>& history,
                                             BytesView delta,
                                             const DecodeOptions& opts) {
        return decode_history(history, delta, &opts);
    }

private:
    ndelta_decoder_t* raw_;
};

class Chain {
public:
    explicit Chain(const Options* opts = nullptr)
        : raw_(ndelta_chain_new(detail::opt_ptr(opts))) {
        if (!raw_) detail::throw_last(NDELTA_ERR_PANIC);
    }

    explicit Chain(const Options& opts) : Chain(&opts) {}

    static Chain after(const std::vector<Version>& history,
                       const Options* opts = nullptr,
                       const DecodeOptions* dec_opts = nullptr) {
        std::vector<ndelta_version_t> raw_hist;
        raw_hist.reserve(history.size());
        for (const auto& v : history) raw_hist.push_back(v.to_c());
        ndelta_chain_t* ptr = nullptr;
        detail::check(ndelta_chain_after(raw_hist.data(), raw_hist.size(),
                                         detail::opt_ptr(opts),
                                         detail::dec_opt_ptr(dec_opts), &ptr));
        return Chain(AdoptTag{}, ptr);
    }

    static Chain after(const std::vector<Version>& history,
                       const Options* opts,
                       const DecodeOptions& dec_opts) {
        return after(history, opts, &dec_opts);
    }

    static Chain after(const std::vector<Version>& history,
                       const Options& opts,
                       const DecodeOptions* dec_opts = nullptr) {
        return after(history, &opts, dec_opts);
    }

    static Chain after(const std::vector<Version>& history,
                       const Options& opts,
                       const DecodeOptions& dec_opts) {
        return after(history, &opts, &dec_opts);
    }

    Chain(const Chain&) = delete;
    Chain& operator=(const Chain&) = delete;
    Chain(Chain&& other) noexcept : raw_(other.raw_) { other.raw_ = nullptr; }
    Chain& operator=(Chain&& other) noexcept {
        if (this != &other) {
            ndelta_chain_free(raw_);
            raw_ = other.raw_;
            other.raw_ = nullptr;
        }
        return *this;
    }
    ~Chain() { ndelta_chain_free(raw_); }

    std::vector<std::uint8_t> push(BytesView new_data) {
        ndelta_buf_t out{nullptr, 0};
        detail::check(ndelta_chain_push(raw_, new_data.data, new_data.len, &out));
        return detail::take_buf(out);
    }

    std::vector<std::uint8_t> read(BytesView delta, const DecodeOptions* dec_opts = nullptr) {
        ndelta_buf_t out{nullptr, 0};
        detail::check(ndelta_chain_read(raw_, delta.data, delta.len,
                                        detail::dec_opt_ptr(dec_opts), &out));
        return detail::take_buf(out);
    }

    std::vector<std::uint8_t> read(BytesView delta, const DecodeOptions& dec_opts) {
        return read(delta, &dec_opts);
    }

    // Zero-copy read: returns a view into the chain's stored latest version,
    // valid until the next mutating call on this Chain or its destruction.
    BytesView read_ref(BytesView delta, const DecodeOptions* dec_opts = nullptr) & {
        const std::uint8_t* ptr = nullptr;
        std::size_t n = 0;
        detail::check(ndelta_chain_read_ref(raw_, delta.data, delta.len,
                                            detail::dec_opt_ptr(dec_opts), &ptr, &n));
        return BytesView(ptr, n);
    }

    BytesView read_ref(BytesView delta, const DecodeOptions& dec_opts) & {
        return read_ref(delta, &dec_opts);
    }

    BytesView read_ref(BytesView, const DecodeOptions* = nullptr) && = delete;
    BytesView read_ref(BytesView, const DecodeOptions&) && = delete;

    std::size_t len() const noexcept { return ndelta_chain_len(raw_); }
    bool empty() const noexcept { return len() == 0; }

    std::optional<BytesView> latest() const& noexcept {
        const std::uint8_t* ptr = nullptr;
        std::size_t n = 0;
        if (!ndelta_chain_latest(raw_, &ptr, &n)) {
            return std::nullopt;
        }
        return BytesView(ptr, n);
    }

    std::optional<BytesView> latest() const&& = delete;

private:
    struct AdoptTag {};
    explicit Chain(AdoptTag, ndelta_chain_t* p) noexcept : raw_(p) {}
    ndelta_chain_t* raw_;
};

}  // namespace ndelta

#endif  // NDELTA_HPP
