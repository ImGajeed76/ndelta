//! xz and zstd streams: inflated, and deflated again with the parameters that wrote them.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Decodes the xz stream at the start of `data`: the bytes it takes and its plain text, if it
/// is a complete stream of at most `limit` bytes of plain text; `hit` bit 0 set where it holds
/// more, bit 1 where growing the output failed. What it decoded where it is none is added to
/// `walked` (C25, sweep W168: candidates inside an uncompressed chunk decoded the rest again
/// each, time quadratic in it).
#[cfg(feature = "xz")]
pub(super) fn xz_inflate(data: &[u8], limit: usize, (hit, walked): (&mut u8, &mut usize)) -> Option<(usize, Vec<u8>)> {
    let mut plain = Vec::new();
    let len = ndelta_xz::decode_into(data, limit, hit, &mut plain, walked);
    walked_on(len, plain, walked)
}

#[cfg(not(feature = "xz"))]
pub(super) fn xz_inflate(_: &[u8], _: usize, _: (&mut u8, &mut usize)) -> Option<(usize, Vec<u8>)> {
    None
}

/// Decodes the zstd frame at the start of `data`: the bytes it takes and its content, if it is
/// a complete frame of at most `limit` bytes of content; `hit` bit 0 set where it holds more,
/// bit 1 where growing the output failed. What it read and decoded where it is none is added to
/// `walked` (as [`xz_inflate`]: raw and empty blocks).
#[cfg(feature = "zstd")]
pub(super) fn zstd_inflate(data: &[u8], limits: (usize, u64), (hit, walked): (&mut u8, &mut usize)) -> Option<(usize, Vec<u8>)> {
    let mut plain = Vec::new();
    let mut oom = false;
    let len = ndelta_zstd::decode_frame_walked(data, limits, &mut plain, (&mut oom, walked))
        .map_err(|e| *hit |= u8::from(e == ndelta_zstd::Error::TooLarge) | (u8::from(oom) << 1))
        .ok();
    walked_on(len, plain, walked)
}

#[cfg(not(feature = "zstd"))]
pub(super) fn zstd_inflate(_: &[u8], _: (usize, u64), _: (&mut u8, &mut usize)) -> Option<(usize, Vec<u8>)> {
    None
}

/// The stream of `len` bytes decoded to `plain`, or none, `plain`'s length then added to `walked`
/// (which already holds the input bytes walked).
#[cfg(any(feature = "xz", feature = "zstd"))]
fn walked_on(len: Option<usize>, plain: Vec<u8>, walked: &mut usize) -> Option<(usize, Vec<u8>)> {
    if len.is_none() {
        *walked = walked.saturating_add(plain.len());
    }
    Some((len?, plain))
}

/// The libzstd releases whose frames are rebuilt, by the byte that names them.
#[cfg(feature = "zstd")]
const ZSTD_VERSIONS: [ndelta_zstd::Libzstd; ZSTD_RELEASES as usize] = [ndelta_zstd::Libzstd::V1_5_7, ndelta_zstd::Libzstd::V1_5_6];

/// The zstd frame of `plain` the zstd tool writes at `params`: level and libzstd release (on
/// up to `threads` threads, one per job of the tool's; the frame is the same).
#[cfg(feature = "zstd")]
pub(super) fn zstd_deflate(plain: &[u8], params: &[u8], (threads, limit): (usize, usize)) -> Option<Vec<u8>> {
    let [level, version] = *params else { return None };
    let version = *ZSTD_VERSIONS.get(usize::from(version))?;
    ndelta_zstd::compress_stream_threads(plain, i32::from(level), version, (threads, limit))
}

#[cfg(not(feature = "zstd"))]
pub(super) fn zstd_deflate(_: &[u8], _: &[u8], _: (usize, usize)) -> Option<Vec<u8>> {
    None
}

/// The level and release (as [`zstd_deflate`] takes them) that make the zstd `frame` again
/// from `plain`, if any does: the levels whose window its header names, the latest release
/// first.
#[cfg(feature = "zstd")]
pub(super) fn zstd_params(frame: &[u8], plain: &[u8], threads: usize, slow: bool) -> Option<[u8; 2]> {
    for &level in zstd_levels(frame, slow)? {
        for version in [0u8, 1] {
            let params = [level, version];
            // The first 512 KiB first: a wrong level or release rarely gets past them.
            if ndelta_zstd::stream_starts_as(plain, i32::from(level), ZSTD_VERSIONS[usize::from(version)], frame) == Some(false) {
                continue;
            }
            if zstd_deflate(plain, &params, (threads, usize::MAX)).as_deref() == Some(frame) {
                return Some(params);
            }
        }
    }
    None
}

#[cfg(not(feature = "zstd"))]
pub(super) fn zstd_params(_: &[u8], _: &[u8], _: usize, _: bool) -> Option<[u8; 2]> {
    None
}

/// The zstd tool's levels that may have written `frame`, by its header (the high ones only if
/// `slow`): none for frames no level rebuilds here.
pub(super) fn zstd_levels(frame: &[u8], slow: bool) -> Option<&'static [u8]> {
    // Frames of the zstd tool reading a pipe: a checksum, no content size, a window.
    let descriptor = *frame.get(4)?;
    if descriptor != 0x04 {
        return None;
    }
    let window_log = u32::from(*frame.get(5)? >> 3) + 10;
    match window_log {
        // Its default level (3) and level 4 rebuild at about 150 MB/s, the high levels at
        // 1–6 MB/s: those only where asked (`Options::zstd_high`).
        21 => Some(&[3, 4]),
        _ if !slow => None,
        22 => Some(&[16]),
        23 => Some(&[19, 18, 17]),
        25 => Some(&[20]),
        26 => Some(&[21]),
        _ => None,
    }
}

/// How an xz stream was made: the preset (`0x80` set for extreme) and integrity check of the
/// xz tools, and the block size of their multithreaded encoder (0: one block, without sizes in
/// its header, as the single-threaded encoder writes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct XzParams {
    pub(super) preset: u8,
    pub(super) check: u8,
    pub(super) block_size: u64,
}

impl XzParams {
    #[allow(clippy::disallowed_methods)] // two bytes
    pub(super) fn write(self, out: &mut Vec<u8>) {
        out.push(self.preset);
        out.push(self.check);
        write_varint(out, self.block_size);
    }

    pub(super) fn read(data: &[u8]) -> Result<Self, Error> {
        let (&preset, rest) = data.split_first().ok_or(Error::Truncated)?;
        let (&check, rest) = rest.split_first().ok_or(Error::Truncated)?;
        let (block_size, used) = read_varint(rest)?;
        if used != rest.len() || preset & 0x7f > 9 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            preset,
            check,
            block_size,
        })
    }
}

/// The xz stream of `plain` made with `params`, on `threads` threads taking up to `memory` more
/// for themselves ([`crate::Limits::xz_memory`]; the output of the multithreaded encoder does
/// not depend on how many).
#[cfg(feature = "xz")]
pub(super) fn xz_deflate(plain: &[u8], params: XzParams, threads: usize, (memory, limit): (usize, usize)) -> Option<Vec<u8>> {
    let params = xz_tool_params(params);
    // Fewer threads rather than gigabytes at the high presets; the output is the same.
    ndelta_xz::encode_threads(plain, params, (threads.max(1), memory), limit)
}

/// The xz tools' settings of `params`.
#[cfg(feature = "xz")]
pub(super) fn xz_tool_params(params: XzParams) -> ndelta_xz::Params {
    ndelta_xz::Params { level: params.preset & 0x7f, extreme: params.preset & 0x80 != 0, check: params.check, block_size: params.block_size }
}

#[cfg(not(feature = "xz"))]
pub(super) fn xz_deflate(_: &[u8], _: XzParams, _: usize, _: (usize, usize)) -> Option<Vec<u8>> {
    None
}

/// The LZMA2 dictionary size byte of a preset ([`XZ_PRESETS`]).
#[cfg(feature = "xz")]
fn xz_dict_byte(preset: u8) -> u8 {
    ndelta_xz::preset_dict_byte(preset & 0x7f, preset & 0x80 != 0)
}

#[cfg(not(feature = "xz"))]
fn xz_dict_byte(_: u8) -> u8 {
    0
}

/// The dictionary size byte of the first block of the xz `stream`.
#[cfg(feature = "xz")]
fn xz_stream_dict_byte(stream: &[u8]) -> Option<u8> {
    ndelta_xz::first_block_dict_byte(stream)
}

#[cfg(not(feature = "xz"))]
fn xz_stream_dict_byte(_: &[u8]) -> Option<u8> {
    None
}


/// Presets to try, the likeliest first (`xz -6e` makes the Linux kernel's tarballs).
const XZ_PRESETS: [u8; 20] = [
    0x86, 0x89, 6, 9, 0x87, 0x88, 0x85, 0x84, 7, 8, 5, 4, 3, 2, 1, 0, 0x83, 0x82, 0x81, 0x80,
];
/// Candidates are first compared on the stream of this much plain text, in the first bytes of
/// their compressed data (inside the first LZMA2 chunk, which spans at most 2 MiB).
const XZ_PROBE: usize = 5 << 19;
const XZ_PROBE_BYTES: usize = 1 << 14;

/// Where the compressed data of the first block of an xz stream starts.
fn xz_data_start(stream: &[u8]) -> Option<usize> {
    Some(12 + (usize::from(*stream.get(12)?) + 1) * 4)
}

/// The uncompressed size of the first block in the index of the xz `stream`, if it has more
/// than one block.
fn xz_first_block(stream: &[u8]) -> Option<u64> {
    let footer = stream.len().checked_sub(12)?;
    let backward = u32::from_le_bytes(stream.get(footer + 4..footer + 8)?.try_into().ok()?);
    let index = footer.checked_sub(usize::try_from(backward).ok()?.checked_add(1)?.checked_mul(4)?)?;
    let records = stream.get(index + 1..footer)?;
    let (count, used) = read_varint(records).ok()?;
    let (_, unpadded) = read_varint(records.get(used..)?).ok()?;
    let (size, _) = read_varint(records.get(used + unpadded..)?).ok()?;
    (count > 1).then_some(size)
}

/// The parameters that make `stream` again from `plain`, if the xz tools' presets do.
pub(super) fn xz_params(stream: &[u8], plain: &[u8], threads: usize, memory: usize) -> Option<XzParams> {
    let check = *stream.get(7)? & 0x0f;
    let sizes = *stream.get(13)? & 0x80 != 0;
    let block_size = if sizes {
        xz_first_block(stream).unwrap_or(plain.len() as u64).max(1)
    } else {
        0
    };
    let original = stream.get(xz_data_start(stream)?..)?;
    let probe_len = plain.len().min(XZ_PROBE);
    let probe = &plain[..probe_len];
    let original_dict = xz_stream_dict_byte(stream);
    let found = XZ_PRESETS.into_iter().find(|&preset| {
        let params = XzParams {
            preset,
            check,
            block_size,
        };
        // Research (`NDT_XZDICT=2`): only presets of the stream's dictionary size, which finds
        // streams the search misses (gmp and findutils `.tar.xz`: deltas 43x and 5x smaller at
        // level 4); `NDT_XZDICT=0` without the check after it.
        if crate::tune::get("XZDICT", 1) == 2 && original_dict.is_some_and(|d| xz_dict_byte(preset) != d) {
            return false;
        }
        let Some(made) = xz_deflate(probe, params, 1, (memory, usize::MAX)) else {
            return false;
        };
        if probe_len == plain.len() {
            return made == stream;
        }
        let Some(data) = xz_data_start(&made).and_then(|at| made.get(at..)) else {
            return false;
        };
        let n = XZ_PROBE_BYTES.min(data.len()).min(original.len());
        n > 0 && data[..n] == original[..n]
    })?;
    // The probe compares the coded data, not the block header: a preset of another dictionary
    // size codes the first 2.5 MiB alike but never makes the stream (its header names its own
    // size): no rebuild of all of it to find out (coreutils, findutils and gmp `.tar.xz`, made
    // at presets 7-9: 100-260G instructions per encode for nothing).
    if original_dict.is_some_and(|d| xz_dict_byte(found) != d) && crate::tune::get("XZDICT", 1) >= 1 {
        return None;
    }
    let params = XzParams {
        preset: found,
        check,
        block_size,
    };
    (xz_deflate(plain, params, threads, (memory, usize::MAX))? == stream).then_some(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An xz footer's Backward Size of 2^30 is past the stream (32-bit targets: the index's size,
    /// four times it, wrapped to 4, and the index was read from the footer's last bytes; C21
    /// sweep).
    #[test]
    fn index_sizes_past_4_gib_are_past_the_stream() {
        let mut stream = vec![0u8; 64];
        let footer = stream.len() - 12;
        stream[footer + 4..footer + 8].copy_from_slice(&0x4000_0000u32.to_le_bytes());
        stream[footer - 3..footer].copy_from_slice(&[2, 1, 5]);
        assert_eq!(xz_first_block(&stream), None);
    }
}
