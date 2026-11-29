#!/usr/bin/env bash
# Runs all Kani bounded model-checking proofs across the ndelta workspace and prints one
# summary line per harness: name, crate, bound, result, seconds.
#
# Environment knobs:
#   KANI_CORES        CPU affinity list for taskset (default: 0-3; set "none" to disable)
#   CARGO_TARGET_DIR  Kani build cache directory (default: $ROOT/target/kani)
#   TMPDIR            Temporary directory (never uses /tmp; default: $CARGO_TARGET_DIR/tmp)
#   CARGO_BUILD_JOBS  Parallel rustc jobs (default: 2)
#   KANI_RAW_LOG      Optional path to append raw `cargo kani` output

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/kani}"
export TMPDIR="${TMPDIR:-$CARGO_TARGET_DIR/tmp}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
mkdir -p "$CARGO_TARGET_DIR" "$TMPDIR"

KANI_CORES="${KANI_CORES:-0-3}"
RUN_PREFIX=()
if [[ "$KANI_CORES" != "none" ]] && command -v taskset >/dev/null 2>&1; then
    RUN_PREFIX=(taskset -c "$KANI_CORES")
fi

declare -A BOUNDS=(
    # ndelta (Areas 1-6)
    [prove_read_varint]="len<=12B, unwind=13"
    [prove_raw_varint_agreement]="len<=11B, unwind=12"
    [prove_rans_read_varint]="len<=6B, unwind=7"
    [prove_bitreader_exp_golomb]="len<=2B, start_bit<8, unwind=18"
    [prove_splice_header]="base_len<=15, delta<=2B, unwind=18"
    [prove_fast_read_number]="len<=10B, unwind=12"
    [prove_fast_read_gamma]="len<=8B, unwind=34"
    [prove_rc_prob_update_bounds]="all valid Prob/FineProb, unwind=2"
    [prove_rc_renorm_bits]="len<=10B, 2 ops x 5 kinds, unwind=6"
    [prove_rc_renorm_direct_small]="len<=6B, count<=2, all u32 state, unwind=5"
    [prove_rc_ended]="len<=12B, all pos/range/code, unwind=6"
    [prove_layers_depth_and_core_only]="all 6 Kind masks, 7 steps, len<=12B, unwind=8"
    [prove_filter_and_callsite_split]="len<=12B, unwind=12"
    [prove_words_and_font_header]="len<=12B, all base_len/limit, unwind=12"
    [prove_segment_header_bounds]="all u64 log/layout/head, all usize"
    [prove_zip_local_header_len]="len<=34B (full 30B local hdr)"
    [prove_zip_zip64]="extra<=12B, wanted=1, unwind=5"
    [prove_png_idat_chunks]="len<=28B, all i:usize, unwind=5"
    [prove_container_read_scan]="len<=11B, unwind=12"
    [prove_container_deflate_and_pdf_start]="len<=34B, all i<=len, unwind=36"
    [prove_container_xz_params]="len<=12B, unwind=12"
    [prove_sync_room_and_alloc_room]="all usize sync::room, small<=32 & >isize::MAX, unwind=34"
    [prove_alloc_size_computations]="all usize inputs, these<=4B, unwind=12"
    [prove_rans_read_table]="len<=6B, all block_len, unwind=8"
    [prove_fse_entry_and_table_index]="all f/at/x/u64, 3-sym buckets, unwind=6"
    [prove_fse_reader]="len<=10B, n1<=16, n2<=63, unwind=10"
    # ndelta-deflate (Area 7)
    [prove_deflate_bits_refill_and_take]="len<=16B, n1,n2<=32, unwind=10"
    [prove_deflate_codes_and_pack]="all len 3..=258, dist 1..=32768, width 1..=15"
    [prove_deflate_decode_long]="all u64 buf, canonical len 11..=15, unwind=10"
    [prove_deflate_stored_block]="len<=12B, pre_bits<=7, all limit, unwind=10"
    [prove_deflate_copy_back]="pos<=6, 1<=dist<=pos, 3<=clen<=8, unwind=10"
    # ndelta-xz (Areas 5 & 7)
    [prove_xz_read_varint]="len<=10B (complete 9B varint), unwind=12"
    [prove_xz_first_block_dict_byte]="len<=32B, unwind=12"
    [prove_xz_encode_memory_and_bounds]="all usize plain/limit, all Params/u64 size"
    [prove_xz_range_decoder_and_props]="all u8 props, len<=10B, prob 31..=2017, unwind=6"
    # ndelta-zstd (Areas 5 & 7)
    [prove_zstd_frame_header]="len<=18B (complete frame hdr), all grow, unwind=10"
    [prove_zstd_after_size]="len<=18B (complete frame hdr), unwind=10"
    [prove_zstd_stream_memory_and_codes]="all usize plain_len, all i32 level, all LL/ML/OF"
    [prove_zstd_repeat_offset]="all reps>=1, offset_value>=1, all lit_len"
    [prove_zstd_copy_sequence]="hist=16, run=1, len=18, offset 1..=18"
    [prove_zstd_bits_readers]="len<=16B, Forward/Container/Backward"
)

CRATES=(ndelta ndelta-deflate ndelta-xz ndelta-zstd)

printf "%-42s | %-14s | %-56s | %-6s | %s\n" "harness" "crate" "bound" "result" "seconds"
printf "%-42s-+-%-14s-+-%-56s-+-%-6s-+-%s\n" \
    "------------------------------------------" \
    "--------------" \
    "--------------------------------------------------------" \
    "------" \
    "-------"

total=0
passed=0
failed=0
rc=0

for crate in "${CRATES[@]}"; do
    out_file="$TMPDIR/kani-${crate}.$$.log"
    if "${RUN_PREFIX[@]}" cargo kani -p "$crate" --output-format=terse >"$out_file" 2>&1; then
        crate_rc=0
    else
        crate_rc=$?
        rc=1
    fi

    if [[ -n "${KANI_RAW_LOG:-}" ]]; then
        {
            echo "=== crate: $crate (rc=$crate_rc) ==="
            cat "$out_file"
        } >> "$KANI_RAW_LOG"
    fi

    cur_harness=""
    cur_result=""
    while IFS= read -r line; do
        if [[ "$line" =~ ^Checking\ harness\ (.*)\.\.\.$ ]]; then
            cur_harness="${BASH_REMATCH[1]}"
            cur_harness="${cur_harness##*::}"
            cur_result=""
        elif [[ "$line" == "VERIFICATION:- SUCCESSFUL" ]]; then
            cur_result="PASS"
        elif [[ "$line" == "VERIFICATION:- FAILED" ]]; then
            cur_result="FAIL"
        elif [[ "$line" =~ ^Verification\ Time:\ ([0-9.]+)s$ ]] && [[ -n "$cur_harness" ]]; then
            secs="${BASH_REMATCH[1]}"
            result="${cur_result:-FAIL}"
            bound="${BOUNDS[$cur_harness]:-unlisted}"
            printf "%-42s | %-14s | %-56s | %-6s | %.2f\n" \
                "$cur_harness" "$crate" "$bound" "$result" "$secs"
            total=$((total + 1))
            if [[ "$result" == "PASS" ]]; then
                passed=$((passed + 1))
            else
                failed=$((failed + 1))
                rc=1
            fi
            cur_harness=""
            cur_result=""
        fi
    done < "$out_file"

    if [[ "$crate_rc" -ne 0 ]] && [[ -n "$cur_harness" ]]; then
        bound="${BOUNDS[$cur_harness]:-unlisted}"
        printf "%-42s | %-14s | %-56s | %-6s | %s\n" \
            "$cur_harness" "$crate" "$bound" "ERROR" "-"
        total=$((total + 1))
        failed=$((failed + 1))
    fi

    rm -f "$out_file"
done

echo ""
echo "Summary: $passed/$total passed, $failed failed (rc=$rc)"
exit "$rc"
