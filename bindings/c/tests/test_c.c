#undef NDEBUG
#include <assert.h>
#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <process.h>
#include <windows.h>
#else
#include <pthread.h>
#endif
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "ndelta.h"

static void test_version_and_errors(void) {
    char expected[64];
    snprintf(expected, sizeof(expected), "%d.%d.%d",
             NDELTA_VERSION_MAJOR, NDELTA_VERSION_MINOR, NDELTA_VERSION_PATCH);
    assert(strcmp(ndelta_version(), expected) == 0);
    assert(strcmp(ndelta_error_message(NDELTA_OK), "ok") == 0);
    assert(strlen(ndelta_error_message(NDELTA_ERR_MISMATCH)) > 0);
    assert(strlen(ndelta_error_message(NDELTA_ERR_OTHER)) > 0);
    assert(strlen(ndelta_error_message((ndelta_error_t)999)) > 0);
}

static void test_roundtrip_all_levels(void) {
    const char *v1 =
        "The quick brown fox jumps over the lazy dog.\n"
        "Line two stays unchanged across versions of this document.\n"
        "Line three has version=1 and timeout=250ms.\n";
    const char *v2 =
        "The quick brown fox jumps over the lazy dog.\n"
        "Line two stays unchanged across versions of this document.\n"
        "Line three has version=2 and timeout=500ms.\n"
        "Line four is newly appended.\n";
    size_t v1_len = strlen(v1);
    size_t v2_len = strlen(v2);

    for (uint8_t lvl = 0; lvl <= NDELTA_MAX_LEVEL + 1; ++lvl) {
        ndelta_options_t *opts = ndelta_options_level(lvl);
        assert(opts != NULL);
        assert(ndelta_options_set_check(opts, true) == NDELTA_OK);
        assert(ndelta_options_set_threads(opts, 1) == NDELTA_OK);

        /* Poison output slots with 0xAA to verify uninitialized out-parameters are safe */
        ndelta_buf_t delta;
        memset(&delta, 0xAA, sizeof(delta));
        assert(ndelta_encode((const uint8_t *)v1, v1_len,
                             (const uint8_t *)v2, v2_len,
                             opts, &delta) == NDELTA_OK);
        assert(delta.len > 0);

        size_t dec_len;
        memset(&dec_len, 0xAA, sizeof(dec_len));
        assert(ndelta_decoded_len(v1_len, delta.data, delta.len, &dec_len) == NDELTA_OK);
        assert(dec_len == v2_len);

        ndelta_info_t info;
        memset(&info, 0xAA, sizeof(info));
        assert(ndelta_inspect(v1_len, delta.data, delta.len, &info) == NDELTA_OK);
        assert(info.has_output_len && info.output_len == v2_len);
        assert(info.versions_needed == 1);
        assert(info.checked);
        ndelta_info_free(&info);
        /* Double free must be a safe no-op */
        ndelta_info_free(&info);

        ndelta_info_t dinfo;
        memset(&dinfo, 0xAA, sizeof(dinfo));
        assert(ndelta_inspect_delta(delta.data, delta.len, &dinfo) == NDELTA_OK);
        assert(dinfo.versions_needed == 1);
        assert(dinfo.checked);
        ndelta_info_free(&dinfo);

        ndelta_buf_t rebuilt;
        memset(&rebuilt, 0xAA, sizeof(rebuilt));
        assert(ndelta_decode((const uint8_t *)v1, v1_len,
                             delta.data, delta.len,
                             NULL, &rebuilt) == NDELTA_OK);
        assert(rebuilt.len == v2_len);
        assert(memcmp(rebuilt.data, v2, v2_len) == 0);

        /* Flipping a byte in base must fail check (Mismatch or Corrupt) */
        char bad_v1[256];
        memcpy(bad_v1, v1, v1_len);
        bad_v1[10] = (char)(bad_v1[10] ^ 0x55);
        ndelta_buf_t bad_out;
        memset(&bad_out, 0xAA, sizeof(bad_out));
        ndelta_error_t bad_err = ndelta_decode((const uint8_t *)bad_v1, v1_len,
                                               delta.data, delta.len,
                                               NULL, &bad_out);
        assert(bad_err == NDELTA_ERR_MISMATCH || bad_err == NDELTA_ERR_CORRUPT);
        assert(bad_out.data == NULL && bad_out.len == 0);
        assert(strlen(ndelta_last_error_message()) > 0);

        /* A subsequent successful status call clears the thread-local error */
        assert(ndelta_options_set_check(opts, true) == NDELTA_OK);
        assert(ndelta_last_error_message()[0] == '\0');
        assert(ndelta_last_error_missing_feature() == NULL);
        assert(ndelta_last_error_needs_earlier() == 0);

        ndelta_buf_free(&rebuilt);
        ndelta_buf_free(&rebuilt); /* double-free safety */
        ndelta_buf_free(&delta);
        ndelta_options_free(opts);
    }
}

static void test_populated_info_features(void) {
    /* Force `cm` feature on a 32 KiB English-like prose stream at level 6 */
    ndelta_options_t *opts = ndelta_options_level(6);
    assert(ndelta_options_set_cm(opts, true) == NDELTA_OK);
    assert(ndelta_options_clear_max_slowdown(opts) == NDELTA_OK);

    static const char *words[] = {
        "the ", "delta ", "encoder ", "matches ", "bytes ", "across ", "versions ",
        "with ", "context ", "mixing ", "when ", "new ", "prose ", "appears ",
        "inside ", "source ", "files ", "and ", "markdown ", "documents. ",
        "Each ", "word ", "follows ", "another ", "predictably ", "enough ",
        "that ", "literal ", "coding ", "shrinks ", "output ", "cleanly.\n"
    };
    size_t tlen = 32768;
    char *txt = (char *)malloc(tlen + 64);
    assert(txt != NULL);
    uint32_t rng = 0x12345678u;
    size_t pos = 0;
    while (pos < tlen) {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        const char *w = words[rng & 31u];
        size_t wl = strlen(w);
        if (pos + wl > tlen) wl = tlen - pos;
        memcpy(txt + pos, w, wl);
        pos += wl;
    }
    ndelta_buf_t delta = {0};
    assert(ndelta_encode(NULL, 0, (const uint8_t *)txt, tlen, opts, &delta) == NDELTA_OK);
    ndelta_info_t info;
    memset(&info, 0xAA, sizeof(info));
    assert(ndelta_inspect_delta(delta.data, delta.len, &info) == NDELTA_OK);
    assert(info.features_len >= 1);
    bool found_cm = false;
    for (size_t i = 0; i < info.features_len; ++i) {
        assert(info.features != NULL && info.features[i] != NULL);
        if (strcmp(info.features[i], "cm") == 0) {
            found_cm = true;
        }
    }
    assert(found_cm);
    ndelta_info_free(&info);
    ndelta_buf_free(&delta);

    free(txt);
    ndelta_options_free(opts);
}

static void test_empty_and_invalid_args(void) {
    /* (NULL, 0) -> (NULL, 0) empty round-trip */
    ndelta_buf_t delta = {0};
    assert(ndelta_encode(NULL, 0, NULL, 0, NULL, &delta) == NDELTA_OK);
    ndelta_buf_t out = {0};
    assert(ndelta_decode(NULL, 0, delta.data, delta.len, NULL, &out) == NDELTA_OK);
    assert(out.data == NULL && out.len == 0);
    ndelta_buf_free(&out);
    ndelta_buf_free(&delta);

    /* Non-zero len with NULL pointer */
    assert(ndelta_encode(NULL, 5, NULL, 0, NULL, &delta) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_encode(NULL, 0, NULL, 5, NULL, &delta) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_encode(NULL, 0, NULL, 0, NULL, NULL) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_decode(NULL, 1, NULL, 0, NULL, &out) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_decode(NULL, 0, NULL, 1, NULL, &out) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_decoded_len(0, NULL, 1, NULL) == NDELTA_ERR_INVALID_ARGUMENT);

    /* Invalid version kind value */
    const uint8_t b = 42;
    ndelta_version_t bad_ver = { (ndelta_version_kind_t)99, &b, 1 };
    assert(ndelta_encode_history(&bad_ver, 1, &b, 1, NULL, &delta) == NDELTA_ERR_INVALID_ARGUMENT);

    /* Corrupt delta inside a history */
    const uint8_t junk[4] = { 0xFF, 0xFE, 0xFD, 0xFC };
    ndelta_version_t bad_hist[2] = {
        { NDELTA_VERSION_DATA, &b, 1 },
        { NDELTA_VERSION_DELTA, junk, sizeof(junk) },
    };
    ndelta_error_t herr = ndelta_encode_history(bad_hist, 2, &b, 1, NULL, &delta);
    assert(herr != NDELTA_OK);

    /* Free NULL handles safely */
    ndelta_buf_free(NULL);
    ndelta_info_free(NULL);
    ndelta_options_free(NULL);
    ndelta_decode_options_free(NULL);
    ndelta_encoder_free(NULL);
    ndelta_decoder_free(NULL);
    ndelta_chain_free(NULL);
}

static void test_options_and_limits(void) {
    ndelta_options_t *opts = ndelta_options_new();
    assert(opts != NULL);
    assert(ndelta_options_history_window_count(opts) == SIZE_MAX);

    assert(ndelta_options_set_max_slowdown(opts, 200) == NDELTA_OK);
    assert(ndelta_options_clear_max_slowdown(opts) == NDELTA_OK);
    assert(ndelta_options_set_search_depth(opts, 2) == NDELTA_OK);
    assert(ndelta_options_set_big_streams(opts, false) == NDELTA_OK);
    assert(ndelta_options_set_history_window(opts, 4) == NDELTA_OK);
    assert(ndelta_options_history_window_count(opts) == 5);
    assert(ndelta_options_clear_history_window(opts) == NDELTA_OK);
    assert(ndelta_options_set_history_bytes(opts, 1024 * 1024) == NDELTA_OK);
    assert(ndelta_options_clear_history_bytes(opts) == NDELTA_OK);
    assert(ndelta_options_set_history_refs(opts, 3) == NDELTA_OK);
    assert(ndelta_options_clear_history_refs(opts) == NDELTA_OK);

    assert(ndelta_options_set_containers(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_corrections(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_xz(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_zstd(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_xz_high(opts, false) == NDELTA_OK);
    assert(ndelta_options_set_zstd_high(opts, false) == NDELTA_OK);
    assert(ndelta_options_set_jvm(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_fonts(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_base64(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_words(opts, false) == NDELTA_OK);
    assert(ndelta_options_set_cm(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_codesign(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_call_sites(opts, true) == NDELTA_OK);
    assert(ndelta_options_set_zstd_after(opts, false) == NDELTA_OK);

    /* Named limits: valid, clearable, unknown, non-clearable, out-of-range */
    assert(ndelta_options_set_limit(opts, "index-bits", 20) == NDELTA_OK);
    assert(ndelta_options_clear_limit(opts, "suffix-array-budget") == NDELTA_OK);
    assert(ndelta_options_set_limit(opts, "not-a-limit", 10) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_options_clear_limit(opts, "index-bits") == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_options_set_limit(opts, "index-bits", 99) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_options_set_limit(opts, "index-bits", 2) == NDELTA_ERR_INVALID_ARGUMENT);
    assert(ndelta_options_set_limit(opts, NULL, 10) == NDELTA_ERR_INVALID_ARGUMENT);

    ndelta_options_t *cloned = ndelta_options_clone(opts);
    assert(cloned != NULL);
    ndelta_options_free(cloned);
    ndelta_options_free(opts);

    /* Decode options: max_output triggers TooLarge */
    const char *base = "hello world";
    const char *target = "hello world with plenty of extra bytes to exceed limit";
    ndelta_buf_t delta = {0};
    assert(ndelta_encode((const uint8_t *)base, strlen(base),
                         (const uint8_t *)target, strlen(target),
                         NULL, &delta) == NDELTA_OK);

    ndelta_decode_options_t *dopts = ndelta_decode_options_new();
    assert(ndelta_decode_options_set_max_output(dopts, 10) == NDELTA_OK);
    assert(ndelta_decode_options_set_max_memory(dopts, 64 * 1024 * 1024) == NDELTA_OK);
    assert(ndelta_decode_options_clear_max_memory(dopts) == NDELTA_OK);
    assert(ndelta_decode_options_set_threads(dopts, 1) == NDELTA_OK);
    assert(ndelta_decode_options_set_stream_ahead(dopts, 1024 * 1024) == NDELTA_OK);
    assert(ndelta_decode_options_clear_stream_ahead(dopts) == NDELTA_OK);
    assert(ndelta_decode_options_set_xz_memory(dopts, 32 * 1024 * 1024) == NDELTA_OK);
    assert(ndelta_decode_options_clear_xz_memory(dopts) == NDELTA_OK);

    ndelta_buf_t out = {0};
    assert(ndelta_decode((const uint8_t *)base, strlen(base),
                         delta.data, delta.len, dopts, &out) == NDELTA_ERR_TOO_LARGE);
    assert(out.data == NULL && out.len == 0);

    ndelta_decode_options_t *dcloned = ndelta_decode_options_clone(dopts);
    assert(dcloned != NULL);
    ndelta_decode_options_free(dcloned);
    ndelta_decode_options_free(dopts);
    ndelta_buf_free(&delta);
}

static void test_reusable_and_history_and_chain(void) {
    /* Build 4 versions where v4 reverts to v1 to exercise multi-version back-refs */
    const char *v1 = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu\n"
                     "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu\n";
    const char *v2 = "completely rewritten document number two with totally different words\n"
                     "and extra sentences so v2 shares almost nothing with version one.\n";
    const char *v3 = "third revision keeping most of revision two while adding a footer\n"
                     "and extra sentences so v2 shares almost nothing with version one.\n";
    const char *v4 = v1;

    ndelta_encoder_t *enc = ndelta_encoder_new();
    ndelta_decoder_t *dec = ndelta_decoder_new();
    assert(enc != NULL && dec != NULL);

    ndelta_buf_t d12 = {0}, d23 = {0}, d34 = {0};
    assert(ndelta_encoder_encode(enc, (const uint8_t *)v1, strlen(v1),
                                 (const uint8_t *)v2, strlen(v2), NULL, &d12) == NDELTA_OK);
    assert(ndelta_encoder_encode(enc, (const uint8_t *)v2, strlen(v2),
                                 (const uint8_t *)v3, strlen(v3), NULL, &d23) == NDELTA_OK);

    ndelta_version_t hist[3] = {
        { NDELTA_VERSION_DATA,  (const uint8_t *)v1, strlen(v1) },
        { NDELTA_VERSION_DELTA, d12.data, d12.len },
        { NDELTA_VERSION_DELTA, d23.data, d23.len },
    };
    assert(ndelta_encoder_encode_history(enc, hist, 3,
                                         (const uint8_t *)v4, strlen(v4), NULL, &d34) == NDELTA_OK);
    /* Exact revert to 3 versions back encodes in 1 byte! */
    assert(d34.len == 1);

    /* Decoding with too few versions must report NDELTA_ERR_NEEDS_EARLIER (3) */
    ndelta_buf_t fail_out = {0};
    assert(ndelta_decoder_decode(dec, (const uint8_t *)v3, strlen(v3),
                                 d34.data, d34.len, NULL, &fail_out) == NDELTA_ERR_NEEDS_EARLIER);
    assert(ndelta_last_error_needs_earlier() == 3);

    /* Decoding with full history succeeds */
    ndelta_buf_t rebuilt = {0};
    assert(ndelta_decoder_decode_history(dec, hist, 3,
                                         d34.data, d34.len, NULL, &rebuilt) == NDELTA_OK);
    assert(rebuilt.len == strlen(v4));
    assert(memcmp(rebuilt.data, v4, strlen(v4)) == 0);
    ndelta_buf_free(&rebuilt);

    /* Stateful Chain test: push all 4 versions, read back via read and read_ref */
    ndelta_chain_t *writer = ndelta_chain_new(NULL);
    ndelta_chain_t *reader = ndelta_chain_new(NULL);
    ndelta_chain_t *reader_ref = ndelta_chain_new(NULL);
    assert(writer != NULL && reader != NULL && reader_ref != NULL);
    assert(ndelta_chain_len(writer) == 0);

    const uint8_t *latest_ptr;
    size_t latest_len;
    memset(&latest_ptr, 0xAA, sizeof(latest_ptr));
    memset(&latest_len, 0xAA, sizeof(latest_len));
    assert(!ndelta_chain_latest(writer, &latest_ptr, &latest_len));
    assert(latest_ptr == NULL && latest_len == 0);

    const char *versions[4] = { v1, v2, v3, v4 };
    for (int i = 0; i < 4; ++i) {
        ndelta_buf_t step_delta = {0};
        ndelta_buf_t step_out = {0};
        assert(ndelta_chain_push(writer, (const uint8_t *)versions[i], strlen(versions[i]), &step_delta) == NDELTA_OK);
        assert(ndelta_chain_read(reader, step_delta.data, step_delta.len, NULL, &step_out) == NDELTA_OK);
        assert(step_out.len == strlen(versions[i]));
        assert(memcmp(step_out.data, versions[i], step_out.len) == 0);

        const uint8_t *ref_ptr;
        size_t ref_len;
        memset(&ref_ptr, 0xAA, sizeof(ref_ptr));
        memset(&ref_len, 0xAA, sizeof(ref_len));
        assert(ndelta_chain_read_ref(reader_ref, step_delta.data, step_delta.len, NULL, &ref_ptr, &ref_len) == NDELTA_OK);
        assert(ref_len == strlen(versions[i]));
        assert(memcmp(ref_ptr, versions[i], ref_len) == 0);

        assert(ndelta_chain_len(writer) == (size_t)(i + 1));
        assert(ndelta_chain_len(reader) == (size_t)(i + 1));
        assert(ndelta_chain_latest(reader, &latest_ptr, &latest_len));
        assert(latest_len == strlen(versions[i]));
        assert(memcmp(latest_ptr, versions[i], latest_len) == 0);
        ndelta_buf_free(&step_delta);
        ndelta_buf_free(&step_out);
    }

    /* Empty pushed version: latest() returns true with (NULL, 0) */
    ndelta_buf_t empty_delta = {0};
    assert(ndelta_chain_push(writer, NULL, 0, &empty_delta) == NDELTA_OK);
    assert(ndelta_chain_latest(writer, &latest_ptr, &latest_len));
    assert(latest_ptr == NULL && latest_len == 0);
    const uint8_t *empty_ref = (const uint8_t *)(uintptr_t)1;
    size_t empty_ref_len = 99;
    assert(ndelta_chain_read_ref(reader_ref, empty_delta.data, empty_delta.len, NULL, &empty_ref, &empty_ref_len) == NDELTA_OK);
    assert(empty_ref == NULL && empty_ref_len == 0);
    ndelta_buf_free(&empty_delta);

    /* Chain::after seeded from history (with poisoned out_chain) */
    ndelta_chain_t *seeded;
    memset(&seeded, 0xAA, sizeof(seeded));
    assert(ndelta_chain_after(hist, 3, NULL, NULL, &seeded) == NDELTA_OK);
    assert(seeded != NULL && ndelta_chain_len(seeded) == 3);
    ndelta_buf_t seeded_out = {0};
    assert(ndelta_chain_read(seeded, d34.data, d34.len, NULL, &seeded_out) == NDELTA_OK);
    assert(seeded_out.len == strlen(v4) && memcmp(seeded_out.data, v4, strlen(v4)) == 0);
    ndelta_buf_free(&seeded_out);

    ndelta_chain_free(seeded);
    ndelta_chain_free(writer);
    ndelta_chain_free(reader);
    ndelta_chain_free(reader_ref);
    ndelta_buf_free(&d12);
    ndelta_buf_free(&d23);
    ndelta_buf_free(&d34);
    ndelta_encoder_free(enc);
    ndelta_decoder_free(dec);
}

static void test_chain_aliasing_regression(void) {
    /*
     * Regression for P0 UAF: pushing chain's own latest() (and subslice) back
     * into the same chain with check(true) and history_window(0) / history_bytes(0).
     */
    const char *payload = "payload that must survive self-push without use-after-free 0123456789\n";
    size_t plen = strlen(payload);

    for (int mode = 0; mode < 2; ++mode) {
        ndelta_options_t *opts = ndelta_options_level(3);
        assert(ndelta_options_set_check(opts, true) == NDELTA_OK);
        if (mode == 0) {
            assert(ndelta_options_set_history_window(opts, 0) == NDELTA_OK);
        } else {
            assert(ndelta_options_set_history_bytes(opts, 0) == NDELTA_OK);
        }

        ndelta_chain_t *c = ndelta_chain_new(opts);
        ndelta_options_free(opts);

        ndelta_buf_t d0 = {0}, d1 = {0}, d2 = {0};
        assert(ndelta_chain_push(c, (const uint8_t *)payload, plen, &d0) == NDELTA_OK);

        /* Push full latest() back into the same chain */
        const uint8_t *lat = NULL;
        size_t lat_len = 0;
        assert(ndelta_chain_latest(c, &lat, &lat_len));
        assert(lat_len == plen);
        assert(ndelta_chain_push(c, lat, lat_len, &d1) == NDELTA_OK);

        /* Verify d1 decodes cleanly (checksum must match!) */
        ndelta_buf_t rebuilt = {0};
        assert(ndelta_decode((const uint8_t *)payload, plen, d1.data, d1.len, NULL, &rebuilt) == NDELTA_OK);
        assert(rebuilt.len == plen && memcmp(rebuilt.data, payload, plen) == 0);
        ndelta_buf_free(&rebuilt);

        /* Push a subslice of latest() back into the same chain */
        assert(ndelta_chain_latest(c, &lat, &lat_len));
        assert(ndelta_chain_push(c, lat + 8, lat_len - 16, &d2) == NDELTA_OK);
        assert(ndelta_decode((const uint8_t *)payload, plen, d2.data, d2.len, NULL, &rebuilt) == NDELTA_OK);
        assert(rebuilt.len == plen - 16 && memcmp(rebuilt.data, payload + 8, plen - 16) == 0);
        ndelta_buf_free(&rebuilt);

        /*
         * Valid self-borrowed delta decode where the borrowed delta itself IS
         * evicted: construct a literal-only checked delta D whose base_len == D.len
         * (encoded against all-zero bytes so it copies nothing from base), store D
         * in a history_window(0) chain so latest() == D, then decode latest() back
         * into the same chain via both ndelta_chain_read and ndelta_chain_read_ref.
         */
        const char *target = "self-borrowed-read-target-with-no-zero-bytes-1234567890!";
        size_t tlen = strlen(target);
        ndelta_options_t *l0 = ndelta_options_level(0);
        assert(ndelta_options_set_check(l0, true) == NDELTA_OK);
        uint8_t zeros[256];
        memset(zeros, 0, sizeof(zeros));
        size_t cur_len = tlen + 16;
        ndelta_buf_t d_self = {0};
        for (int iter = 0; iter < 4; ++iter) {
            ndelta_buf_free(&d_self);
            assert(cur_len < sizeof(zeros));
            assert(ndelta_encode(zeros, cur_len, (const uint8_t *)target, tlen, l0, &d_self) == NDELTA_OK);
            if (d_self.len == cur_len) break;
            cur_len = d_self.len;
        }
        assert(d_self.len == cur_len);
        ndelta_options_free(l0);

        ndelta_options_t *w0 = ndelta_options_level(3);
        assert(ndelta_options_set_history_window(w0, 0) == NDELTA_OK);

        /* Test ndelta_chain_read with history_window(0) (evicts the borrowed delta itself) */
        ndelta_chain_t *cr = ndelta_chain_new(w0);
        ndelta_buf_t tmp = {0};
        assert(ndelta_chain_push(cr, d_self.data, d_self.len, &tmp) == NDELTA_OK);
        ndelta_buf_free(&tmp);
        assert(ndelta_chain_latest(cr, &lat, &lat_len));
        assert(lat_len == d_self.len);
        ndelta_buf_t r_out = {0};
        assert(ndelta_chain_read(cr, lat, lat_len, NULL, &r_out) == NDELTA_OK);
        assert(r_out.len == tlen && memcmp(r_out.data, target, tlen) == 0);
        ndelta_buf_free(&r_out);
        ndelta_chain_free(cr);

        /* Test ndelta_chain_read_ref with history_window(0) (evicts the borrowed delta itself) */
        ndelta_chain_t *crf = ndelta_chain_new(w0);
        assert(ndelta_chain_push(crf, d_self.data, d_self.len, &tmp) == NDELTA_OK);
        ndelta_buf_free(&tmp);
        assert(ndelta_chain_latest(crf, &lat, &lat_len));
        const uint8_t *ref_out = NULL;
        size_t ref_len = 0;
        assert(ndelta_chain_read_ref(crf, lat, lat_len, NULL, &ref_out, &ref_len) == NDELTA_OK);
        assert(ref_len == tlen && memcmp(ref_out, target, tlen) == 0);
        ndelta_chain_free(crf);

        ndelta_options_free(w0);
        ndelta_buf_free(&d_self);

        ndelta_buf_free(&d0);
        ndelta_buf_free(&d1);
        ndelta_buf_free(&d2);
        ndelta_chain_free(c);
    }
}

static void run_thread_worker(int id) {
    char a[128], b[128];
    snprintf(a, sizeof(a), "thread-%d base payload with repeatable text 0123456789\n", id);
    snprintf(b, sizeof(b), "thread-%d updated payload with repeatable text 0123456789!\n", id);

    /* Verify thread-local error isolation: trigger an error on odd threads only */
    if (id % 2 == 1) {
        assert(ndelta_encode(NULL, 5, NULL, 0, NULL, NULL) == NDELTA_ERR_INVALID_ARGUMENT);
        assert(strlen(ndelta_last_error_message()) > 0);
    } else {
        assert(ndelta_last_error_message()[0] == '\0');
    }

    ndelta_encoder_t *enc = ndelta_encoder_new();
    ndelta_decoder_t *dec = ndelta_decoder_new();
    for (int iter = 0; iter < 10; ++iter) {
        ndelta_buf_t d = {0}, out = {0};
        assert(ndelta_encoder_encode(enc, (const uint8_t *)a, strlen(a),
                                     (const uint8_t *)b, strlen(b), NULL, &d) == NDELTA_OK);
        assert(ndelta_last_error_message()[0] == '\0');
        assert(ndelta_decoder_decode(dec, (const uint8_t *)a, strlen(a),
                                     d.data, d.len, NULL, &out) == NDELTA_OK);
        assert(out.len == strlen(b) && memcmp(out.data, b, out.len) == 0);
        ndelta_buf_free(&d);
        ndelta_buf_free(&out);
    }
    ndelta_encoder_free(enc);
    ndelta_decoder_free(dec);
}

#ifdef _WIN32
static unsigned __stdcall thread_worker_win(void *arg) {
    run_thread_worker(*(int *)arg);
    return 0;
}

static void test_multithreaded_handles(void) {
    HANDLE threads[4];
    int ids[4] = { 0, 1, 2, 3 };
    for (int i = 0; i < 4; ++i) {
        uintptr_t h = _beginthreadex(NULL, 0, thread_worker_win, &ids[i], 0, NULL);
        assert(h != 0);
        threads[i] = (HANDLE)h;
    }
    assert(WaitForMultipleObjects(4, threads, TRUE, INFINITE) == WAIT_OBJECT_0);
    for (int i = 0; i < 4; ++i) {
        assert(CloseHandle(threads[i]) != 0);
    }
}
#else
static void *thread_worker_posix(void *arg) {
    run_thread_worker(*(int *)arg);
    return NULL;
}

static void test_multithreaded_handles(void) {
    pthread_t threads[4];
    int ids[4] = { 0, 1, 2, 3 };
    for (int i = 0; i < 4; ++i) {
        assert(pthread_create(&threads[i], NULL, thread_worker_posix, &ids[i]) == 0);
    }
    for (int i = 0; i < 4; ++i) {
        assert(pthread_join(threads[i], NULL) == 0);
    }
}
#endif

int main(void) {
    test_version_and_errors();
    test_roundtrip_all_levels();
    test_populated_info_features();
    test_empty_and_invalid_args();
    test_options_and_limits();
    test_reusable_and_history_and_chain();
    test_chain_aliasing_regression();
    test_multithreaded_handles();
    printf("C11 tests: all passed!\n");
    return 0;
}
