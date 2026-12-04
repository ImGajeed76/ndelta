#!/bin/bash
# The Miri set: tests that run the code with `unsafe` (and the safe code around it) under Miri's
# checks, on small inputs (cfg(miri) shrinks them). From anywhere in the repository:
#   research/tools/verify/miri.sh                    # the plain, simd and seeds sets
#   SETS="plain" research/tools/verify/miri.sh       # one set
#   SETS="slow" research/tools/verify/miri.sh        # the opt-in slow set (over half an hour)
# Needs a nightly toolchain with Miri (`rustup +nightly component add miri`; TOOLCHAIN=nightly-...
# picks another). Sets, each in its own target directory under MIRI_TARGET (default
# target/miri-verify):
#   plain  default features, and no_std where it differs, as the processor-independent build runs
#   simd   built with AVX2, SSSE3, SSE4.1 and SHA (-C target-feature): the SIMD versions Miri can
#          run, which the plain set's run-time detection leaves out
#   seeds  the threaded tests again on many schedules (-Zmiri-many-seeds=$SEEDS; the threaded
#          segmented decode on $SEGMENT_SEEDS), weak memory reorderings included
#   slow   sais' fetch-ahead scans at 128 KiB
# What Miri cannot run (mmap, signals, inline assembly, the C libraries the differential tests
# compare with, Windows) is listed in the verification report, not here. Exit status 1 if any run
# fails; each run's log is kept in $LOGS (default $MIRI_TARGET/logs).
set -u
cd "$(dirname "$0")/../../.."
TOOLCHAIN=${TOOLCHAIN:-nightly}
TARGET=${MIRI_TARGET:-$PWD/target/miri-verify}
LOGS=${LOGS:-$TARGET/logs}
SETS=${SETS:-plain simd seeds}
SEEDS=${SEEDS:-0..16}
SEGMENT_SEEDS=${SEGMENT_SEEDS:-0..2}
mkdir -p "$LOGS"
FAIL=0
START=$(date +%s)

# run <set> <name> <extra MIRIFLAGS> <cargo miri test arguments...>
run() {
    local set=$1 name=$2 flags=$3
    shift 3
    local rustflags="" s
    [ "$set" = simd ] && rustflags="-C target-feature=+avx2,+ssse3,+sse4.1,+sha"
    s=$(date +%s)
    if RUSTFLAGS="$rustflags" CARGO_TARGET_DIR="$TARGET/$set" MIRIFLAGS="-Zmiri-strict-provenance $flags" \
        cargo "+$TOOLCHAIN" miri test "$@" > "$LOGS/$set-$name.log" 2>&1; then
        echo "PASS $set $name ($(( $(date +%s) - s )) s)"
    else
        echo "FAIL $set $name ($(( $(date +%s) - s )) s): $LOGS/$set-$name.log"
        FAIL=1
    fi
}

# Unit tests of the library that call its SIMD and threaded code directly.
LIB_UNITS=(approx::tests::lead_mask_is_can_lead fast_approx::tests::hot_masks_by_nibbles_equal_looked_up
    words::tests::masks_agree words::tests::rewrite_restores codec::tests::packed_priors_expand_exactly
    codec::canon_tests::copies_to_the_end_take_the_rest_flag sync::tests tests::in_place_changes_are_undone_on_panic)
# Hostile deltas Miri decodes in seconds each, by every entry point (one and two threads among them);
# some read the test data files, so these runs (and the round trips) have isolation disabled.
HOSTILE=(base64_lengths_meet_the_limit_before_the_runs container_manifests_name_a_stream
    counts_past_the_bytes_left_are_truncated describe_lists_a_scan_feature_left_out
    describe_lists_layers_left_out describe_refuses_what_decoded_len_refuses
    faults_are_met_in_the_same_order filter10_map_length_reads_on_to_2_pow_64
    filter8_fields_are_checked_as_they_are_read filters_5_8_14_take_at_least_one
    font_lengths_and_versions_read_alike_on_every_target font_v2_glyph_map_run_overflow_is_corrupt
    font_v2_runs_that_go_on_are_one_run glyph_map_positions_do_not_overflow
    history_rebuilds_count_what_they_lack
    history_references_that_give_the_version_back_are_the_byte_alone
    history_single_versions_have_their_own_forms layers_cut_after_their_header_are_truncated
    level0_segments_canonical level0_tail_copies_stay_in_the_base mapped_filter8_cut_short_is_truncated
    missing_versions_are_counted_alike numbers_past_64_bits_are_corrupt
    open_kinds_are_refused_by_their_first_byte oversized_splices_are_too_large_first
    references_wrap_no_history reserved_map_kinds_are_unsupported segmented_log_is_the_least
    segmented_streams_name_the_first_fault_on_any_thread_count separated_mode7_names_a_model
    splice_canonical_form splice_padding_bits_are_zero stored_rans_blocks_are_not_one_byte
    the_grammar_walk_leaves_headers_to_the_decoders transforming_layers_bound_their_inner_data
    varints_are_in_their_shortest_form word_escapes_come_before_code_bytes
    word_layer_bases_are_below_4_gib xz_entries_without_a_scan_flag_need_the_xz_feature
    zlib_recipes_are_among_the_encoders zstd_after_blocks_give_a_byte
    zstd_after_header_is_the_one_the_encoder_writes zstd_blocks_stay_within_the_content_size
    zstd_layers_are_one_frame_with_its_size zstd_past_its_content_size_is_corrupt_at_any_limit)
# Round trips small enough for Miri (the threaded segmented decode, every level, and more).
ROUNDTRIP=(least_segments_decode_alike_on_threads small_text_round_trips_at_every_level empty_inputs
    checked_deltas_inside_layers_are_corrupt checked_deltas_under_6_bytes_are_truncated
    container_streams_naming_later_values_are_unsupported segment_cursor_past_the_base_is_corrupt
    stream_decoders_retry_interrupted_reads values_kept_for_later_versions_at_any_width
    missing_features_are_named dex_map_shifts_out_of_range_are_errors
    chunk_counts_a_png_stream_cannot_hold_are_refused)
# The command-line tool's tables read by its signal and exception handlers, and its page advice.
CLI=(sys::temps sys::views sys::tests::release_leaves_memory_read_in sys::tests::advised_pages_stay_inside_the_part)

for set in $SETS; do
    case $set in
    plain)
        run plain memmem "" -p ndelta-memmem
        run plain memmem-nostd "" -p ndelta-memmem --no-default-features
        run plain sha256 "" -p ndelta-sha256
        run plain sais "" -p ndelta-sais
        # One xz encoder kept through a stream's blocks, its tables cleared as a new one's (C12).
        run plain xz-reuse "" -p ndelta-xz --lib -- --exact encode::reuse_tests::blocks_through_one_encoder_are_as_through_new_ones
        run plain inflate "" -p ndelta-deflate --lib -- inflate::tests::stored_fixed_and_dynamic inflate::tests::errors \
            inflate::tests::racing_threads_share_one_fixed_table inflate::tests::huffman_trees_reject_oversubscribed_and_incomplete_lengths
        run plain lib "" -p ndelta --lib -- "${LIB_UNITS[@]}"
        run plain lib-nostd "" -p ndelta --lib --no-default-features -- sync::tests
        run plain hostile "-Zmiri-disable-isolation" -p ndelta --test hostile -- --exact "${HOSTILE[@]}"
        run plain roundtrip "-Zmiri-disable-isolation" -p ndelta --test roundtrip -- --exact "${ROUNDTRIP[@]}"
        run plain regress "-Zmiri-disable-isolation" -p ndelta --test regress -- --exact overflowing_literal_run
        run plain cli "-Zmiri-disable-isolation" -p ndelta-cli --bin ndelta -- "${CLI[@]}"
        ;;
    simd)
        run simd memmem "" -p ndelta-memmem
        run simd memmem-nostd "" -p ndelta-memmem --no-default-features
        run simd sha256 "" -p ndelta-sha256
        run simd lib "" -p ndelta --lib -- approx::tests::lead_mask_is_can_lead fast_approx::tests::hot_masks_by_nibbles_equal_looked_up \
            words::tests::masks_agree words::tests::rewrite_restores
        ;;
    seeds)
        run seeds sync "-Zmiri-many-seeds=$SEEDS" -p ndelta --lib -- sync::tests
        run seeds sync-nostd "-Zmiri-many-seeds=$SEEDS" -p ndelta --lib --no-default-features -- sync::tests
        run seeds inflate-race "-Zmiri-many-seeds=$SEEDS" -p ndelta-deflate --lib -- inflate::tests::racing_threads_share_one_fixed_table
        run seeds cli-views "-Zmiri-many-seeds=$SEEDS" -p ndelta-cli --bin ndelta -- sys::views
        run seeds segments "-Zmiri-many-seeds=$SEGMENT_SEEDS" -p ndelta --test roundtrip -- --exact least_segments_decode_alike_on_threads
        ;;
    slow)
        run slow sais-far "" -p ndelta-sais -- --include-ignored --exact tests::far_scans_like_divsufsort
        ;;
    *)
        echo "unknown set $set (plain, simd, seeds, slow)"
        FAIL=1
        ;;
    esac
done

echo "Miri sets ($SETS) done in $(( $(date +%s) - START )) s"
[ "$FAIL" -eq 0 ]
