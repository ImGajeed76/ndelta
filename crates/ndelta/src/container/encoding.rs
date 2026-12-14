//! Encoding a container delta: both sides scanned, the streams to expand chosen, the header,
//! maps and skips written.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// The bytes and plain text of a known deflate stream that data starts with, if it has at most
/// so much plain text: what inflating the data would give ([`streams`]). A function: the
/// decoder, which knows none, has none of the code.
pub(super) type Known<'a> = &'a (dyn Fn(&[u8], usize) -> Option<(usize, Vec<u8>)> + Sync);

/// Deflate streams of the base by their first compressed bytes. A stream of the new data that
/// is one of them byte for byte inflates to that one's plain text, which is taken instead
/// (most entries of a new release's zip are its base's, unchanged).
pub(super) struct BaseStreams<'a> {
    base: &'a [u8],
    streams: &'a [Stream],
    /// The first bytes of each, and its index in `streams`; sorted.
    by_start: Vec<([u8; 16], usize)>,
    /// Bytes [`BaseStreams::plain`] compares at most: crafted streams of one start were compared
    /// at every candidate (C26, sweep W123). Past them the data is inflated, which gives the same:
    /// a stream's length is what inflating it reads, so the data starts with one at most.
    left: core::sync::atomic::AtomicUsize,
}

impl<'a> BaseStreams<'a> {
    pub(super) fn new(base: &'a [u8], streams: &'a [Stream]) -> Self {
        let mut by_start: Vec<_> = streams
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == Kind::Deflate)
            .filter_map(|(k, s)| Some((*base[s.start..s.start + s.len].first_chunk()?, k)))
            .collect();
        by_start.sort_unstable();
        Self { base, streams, by_start, left: base.len().saturating_mul(4).saturating_add(64 << 20).into() }
    }

    /// The bytes and plain text of the base's stream `data` starts with, if that has at most
    /// `limit` bytes of plain text: what inflating `data` gives.
    pub(super) fn plain(&self, data: &[u8], limit: usize) -> Option<(usize, Vec<u8>)> {
        let key = data.first_chunk::<16>()?;
        let from = self.by_start.partition_point(|(start, _)| start < key);
        for &(_, k) in self.by_start[from..].iter().take_while(|(start, _)| start == key) {
            let s = &self.streams[k];
            // Threads may each take the same bytes: at most that many times the bytes.
            let left = self.left.load(core::sync::atomic::Ordering::Relaxed).checked_sub(s.len)?;
            self.left.store(left, core::sync::atomic::Ordering::Relaxed);
            if s.plain.len() <= limit && data.starts_with(&self.base[s.start..s.start + s.len]) {
                return Some((s.len, s.plain.clone()));
            }
        }
        None
    }
}

/// The streams of `new` and of `base`, and the scan the layer names: what `wanted` allows and
/// either side holds (a scan without a kind finds the same streams of the other kinds).
pub(super) fn scan_both(base: &[u8], new: &[u8], wanted: Scan, threads: usize) -> (Vec<Stream>, Vec<Stream>, Scan) {
    // A base whose scan fails (32-bit targets: its PNG chunks' index past what a `Vec` holds; or
    // the walk budget on a narrowed rescan) has no streams either side: no container against it,
    // which the decoder, scanning it the same way, would refuse (its streams were taken as none,
    // the new data's set the PNG flag; council round 15, Sol S1; council round 18, M2).
    let Ok(base_streams) = streams_within(base, wanted, threads, None, &[], usize::MAX) else { return (Vec::new(), Vec::new(), wanted) };
    let known = BaseStreams::new(base, &base_streams);
    let found = streams(new, wanted, threads, Some(&|data, limit| known.plain(data, limit)), &[]);
    let (mut used, mut total) = (Scan { big: wanted.big, ..Scan::default() }, 0usize);
    for s in found.iter().chain(&base_streams) {
        used.xz |= wanted.xz && s.kind == Kind::Xz;
        used.pdf |= wanted.pdf && s.pdf;
        used.png |= wanted.png && s.kind == Kind::Png;
        used.zstd |= wanted.zstd && s.kind == Kind::Zstd;
        total = total.saturating_add(s.plain.len());
    }
    if !wanted.big && (wanted.xz || wanted.zstd) && !(used.xz || used.zstd) && total >= MAX_PLAIN {
        // Without xz streams or zstd frames the scan stops at less plain text.
        drop(known);
        drop(found);
        drop(base_streams);
        let Ok(base_streams) = streams_within(base, used, threads, None, &[], usize::MAX) else {
            return (Vec::new(), Vec::new(), wanted);
        };
        let known = BaseStreams::new(base, &base_streams);
        return (streams(new, used, threads, Some(&|data, limit| known.plain(data, limit)), &[]), base_streams, used);
    }
    (found, base_streams, used)
}

/// A stream the encoder expands: the bytes before it, its kind, its plain text's length and
/// the length of what rebuilds it.
type Expanded = (usize, Kind, usize, usize);

#[allow(clippy::disallowed_methods)] // encoder: a few bytes a stream found, and the skips held
fn write_header(out: &mut Vec<u8>, new_len: usize, manifest: &[Expanded], scan: Scan, skips: &[u8]) {
    out.push(CONTAINER_SCAN_BYTE);
    write_varint(out, scan.flags());
    write_varint(out, new_len as u64);
    write_varint(out, manifest.len() as u64);
    for &(gap, kind, plain, corrections) in manifest {
        write_varint(out, gap as u64);
        out.push(kind as u8);
        write_varint(out, plain as u64);
        write_varint(out, corrections as u64);
    }
    if scan.skips {
        out.extend_from_slice(skips);
    }
}

/// Filter 5 in front of a container delta: the maps of `pairs`, whose base streams (at `ranges`
/// in `base_plain`) are remapped in place; none where a DEX's remap walks past its bound (a
/// crafted DEX: no container layer).
#[allow(clippy::disallowed_methods)] // encoder: a few bytes a stream, and its maps (smaller than its plain text held)
fn write_remaps(
    out: &mut Vec<u8>,
    pairs: &[(usize, Maps)],
    base_plain: &mut [u8],
    ranges: &[core::ops::Range<usize>],
) -> Option<()> {
    if pairs.is_empty() {
        return Some(());
    }
    out.push(crate::filter::FILTER_BYTE);
    write_varint(out, crate::filter::CONTAINER_REMAPS);
    write_varint(out, pairs.len() as u64);
    let mut last = 0;
    let mut table = Vec::new();
    for (k, maps) in pairs {
        let range = ranges[*k].clone();
        let remapped = maps.remap(&base_plain[range.clone()]);
        let to = &mut base_plain[range];
        if remapped.len() != to.len() {
            return None;
        }
        to.copy_from_slice(&remapped);
        table.clear();
        maps.write(&mut table);
        write_varint(out, (k - last) as u64);
        out.push(maps.kind());
        write_varint(out, table.len() as u64);
        out.extend_from_slice(&table);
        last = k + 1;
    }
    Some(())
}

/// A container delta of `new` against `base`, if `new` holds deflate streams worth
/// expanding (PNG images' only if `png`): the delta, its modelled decoding time (nanoseconds as
/// [`crate::delta_work`]: the inner delta's and the layer's own, [`DECODE_WORK`]; the start not
/// included), and whether it expands PNG images. `budget`: level 2's plain delta, its size and
/// modelled decoding time, against which containers that cannot pay are not coded.
///
/// At level 2 the base streams the new data holds byte for byte are left compressed
/// ([`skipped`]) where the level's rule says the decoding time that saves is worth the bytes of
/// their ranges ([`skips_pay`]); else the delta is coded again without them. Level 3 skips them
/// always, without weighing and so without a second coding ([`skipped`] decides before the inner
/// coding; research `NDT_L3SKIP=0`: not at level 3).
pub(crate) fn encode(base: &[u8], new: &[u8], options: Options, png: bool, budget: Option<(usize, u64)>) -> Result<(Vec<u8>, u64, bool), bool> {
    let _phase = crate::phases::enter("container", crate::phases::key(&[], &[u64::from(png)]));
    let level = options.tuned().level;
    let skips = (level == 2 && budget.is_some() || level == 3 && crate::tune::get("L3SKIP", 1) == 1) && crate::tune::get("SKIPS", 1) != 0;
    let failed = |e| match e {
        Failed::Png(png) => png,
        Failed::Retry => false,
    };
    match encode_with(base, new, options, (png, skips), budget) {
        Err(Failed::Retry) => encode_with(base, new, options, (png, false), budget).map_err(failed),
        done => done.map_err(failed),
    }
}

/// Why [`encode_with`] gave no delta: as [`encode`]'s error (whether it expands PNG images),
/// or the skipped streams did not pay (code again without them).
enum Failed {
    Png(bool),
    Retry,
}

/// [`encode`], with skipped base streams if `skips`.
#[allow(clippy::disallowed_methods)] // encoder: one entry a stream found (each some bytes of the data), the body within `BODY_MOST` (checked above), the corrections no larger than their streams
#[allow(clippy::too_many_lines)]
fn encode_with(base: &[u8], new: &[u8], options: Options, (png, skips): (bool, bool), budget: Option<(usize, u64)>) -> Result<(Vec<u8>, u64, bool), Failed> {
    let _phase = crate::phases::enter("pass", crate::phases::key(&[], &[u64::from(png), u64::from(skips)]));
    // Rebuilding an xz stream means compressing it again at the xz tools' slow presets: at
    // level 6, and below only where asked (`Options::xz_high`), as the zstd tool's high levels.
    let xz = cfg!(feature = "xz") && options.xz && Options::layer(options.switch(crate::SW_XZ_HIGH), options.tuned().level >= Options::MAX_LEVEL);
    // zstd frames as well (the tool's high levels only where asked: `zstd_params`).
    let zstd = cfg!(feature = "zstd") && options.zstd;
    let big = options.big_streams;
    let threads = options.thread_count();
    let (mut found, mut base_streams, mut scan) = crate::phases::during("scan", crate::phases::key(&[], &[u64::from(png), u64::from(xz), u64::from(zstd)]), || scan_both(base, new, Scan { xz, pdf: true, png, zlib: false, correct: false, follow: false, zstd, big, skips: false }, threads));
    if found.is_empty() {
        return Err(Failed::Png(false));
    }
    // Streams the base holds byte for byte are left as they are (by their bytes: one length's
    // were compared each with each; C26, sweep W121).
    let mut bytes: BTreeMap<&[u8], usize> = BTreeMap::new();
    for (k, s) in base_streams.iter().enumerate() {
        bytes.insert(&base[s.start..s.start + s.len], k);
    }
    let changed: Vec<usize> = (0..found.len()).filter(|&k| !bytes.contains_key(&new[found[k].start..found[k].start + found[k].len])).collect();
    let (skips, skipped_work) = if skips { crate::phases::during("skips", 0, || skipped((base, &mut base_streams), (new, &found), &changed, scan)) } else { (Vec::new(), 0) };
    scan.skips = !skips.is_empty();
    let budget = budget.filter(|_| options.tuned().level == 2);
    let Ok((changed, least)) = crate::phases::during("probes", crate::phases::key(&[], &[changed.len() as u64, changed.first().map_or(0, |&k| found[k].start as u64)]), || weigh_early(budget, (base, &base_streams), (new, &found, changed), options)) else { return Err(Failed::Png(scan.png)) };
    #[cfg(ndelta_knobs)]
    let residual: usize = changed.iter().map(|&k| found[k].len).sum();
    let others: Vec<(usize, Option<usize>)> = changed.iter().copied().zip(counterparts((base, &base_streams), (new, &found), &changed, false)).collect();
    // What their expansions' trials code at most (C26, sweep W120): many small streams of one
    // large counterpart coded it each.
    let fair = fair(others.iter().map(|&(k, other)| (found[k].plain.len(), other.map_or(0, |b| base_streams[b].plain.len()))), &base_streams);
    let analysed = parallel_map(&others, threads, |&(k, other)| analyse(&found[k], (base, &base_streams, other), new, (options, budget, fair), threads));
    // The body within what a `Vec` holds, else not this layer (32-bit targets: Opus r14 S1).
    let mut body_max = new.len();
    for (&k, a) in changed.iter().zip(&analysed) {
        if let Some((_, these, _)) = a {
            let Some(next) = body_max.checked_add(found[k].plain.len() + these.len()).filter(|&n| n <= BODY_MOST) else {
                return Err(Failed::Png(false));
            };
            body_max = next;
        }
    }
    let mut body = Vec::with_capacity(new.len());
    let mut corrections = Vec::new();
    let mut manifest = Vec::new();
    // `held`: what the body holds where every room is given (shorter: one was not).
    let (mut raw_from, mut held) = (0, new.len());
    let mut plain_ranges = Vec::new();
    let (mut new_names, mut works, mut followed, mut followed_plain) = (Vec::new(), Vec::new(), Vec::new(), 0);
    for (&k, these) in changed.iter().zip(analysed) {
        let Some((kind, these, work)) = these else { continue };
        // A PNG stream starts 4 bytes before its `IDAT` signature and can overlap the previous
        // stream's tail by 1–4 bytes; leave an overlapping stream as raw bytes rather than
        // slicing backwards (`raw_from..s.start`).
        if found[k].start < raw_from {
            continue;
        }
        works.push(work);
        if let Some(b) = followed_stream(kind, &these) {
            followed.push(b);
            followed_plain += found[k].plain.len();
        }
        scan.zlib |= matches!(kind, Kind::Zlib | Kind::ZlibPng | Kind::ZlibFollowed);
        scan.correct |= kind.corrected();
        scan.follow |= matches!(kind, Kind::Followed | Kind::FollowedPng);
        let s = &mut found[k];
        s.kind = kind;
        new_names.push(s.name.clone());
        held = held - s.len + s.plain.len();
        append(&mut body, &new[raw_from..s.start], BODY_MOST);
        let at = body.len();
        append_plain(&mut body, core::mem::take(&mut s.plain), BODY_MOST);
        plain_ranges.push(at..body.len());
        manifest.push((s.start - raw_from, s.kind, body.len() - at, these.len()));
        #[cfg(ndelta_knobs)]
        research::print_piece(s.start);
        corrections.extend_from_slice(&these);
        raw_from = s.start + s.len;
    }
    drop(found);
    if manifest.is_empty() || !follows_within((&followed, followed_plain), &|k| base_streams.get(k).map_or(0, |s| s.len.saturating_add(s.plain.len())), base.len()) {
        return Err(Failed::Png(false));
    }
    append(&mut body, &new[raw_from..], BODY_MOST);
    append(&mut body, &corrections, BODY_MOST);
    // The decoder's bound: corrections pay against a stream's delta, not its length; and the
    // body whole, not shorter where the system did not give its room (C22).
    if body.len() != held + corrections.len() || body.len() > limits(scan).1.saturating_add(new.len()) { return Err(Failed::Png(false)); }
    let base_names: Vec<Option<core::ops::Range<usize>>> =
        base_streams.iter().map(|s| s.name.clone()).collect();
    let layer = layer_work(base_streams.iter().map(|s| s.len).sum(), new.len(), &works) + layer_kernel_work(&base_streams, &plain_ranges);
    let Some((mut base_plain, ranges)) = expanded(base, &mut base_streams) else { return Err(Failed::Png(false)) };
    drop(base_streams);
    let pairs = if options.jvm_maps() {
        let base_plains: Vec<&[u8]> = ranges.iter().map(|r| &base_plain[r.clone()]).collect();
        let plains: Vec<&[u8]> = plain_ranges.iter().map(|r| &body[r.clone()]).collect();
        let base_names: Vec<Option<&[u8]>> = base_names
            .iter()
            .map(|r| r.clone().map(|r| &base[r]))
            .collect();
        let names: Vec<Option<&[u8]>> = new_names
            .iter()
            .map(|r| r.clone().map(|r| &new[r]))
            .collect();
        jvm_pairs((&base_plains, &base_names), (&plains, &names), threads)
    } else {
        Vec::new()
    };
    let mut out = Vec::new();
    write_remaps(&mut out, &pairs, &mut base_plain, &ranges).ok_or(Failed::Png(false))?;
    if least.zip(budget).is_some_and(|(least, budget)| cannot_pay(least, layer, budget, new.len())) {
        return Err(Failed::Png(scan.png));
    }
    // The cap on the inner coding's decoding time counts the layer's work on both sides: also the
    // work the skipped streams would have taken, so that it is the decode skipping replaces that
    // anchors the cap (hist r60; research `NDT_SKIPCAP=0`: the layer's own). Without it a layer made
    // cheap by skipping refused approximate copies over a zip's headers that were within the cap
    // before (a slide deck's delta came to 1,108 bytes instead of 582).
    let options = options.containers(false).outer_work((layer + skipped_work * u64::from(crate::tune::get("SKIPCAP", 1) == 1)) * 9 / 2000).expanded_from(base.len() + new.len());
    let inner = crate::phases::during("inner", crate::phases::key(&[&base_plain, &body], &[]), || crate::encode_mut(&mut base_plain, &mut body, options));
    #[cfg(ndelta_research)]
    if crate::sync::env("NDREBUILD") {
        eprintln!("rebuild: base {} delta {} layer {layer}", base_plain.len(), inner.len());
    }
    let time = layer / 1000 + crate::delta_work(&inner, base_plain.len(), body.len());
    write_header(&mut out, new.len(), &manifest, scan, &skips);
    #[cfg(ndelta_knobs)]
    research::print_residual((png, scan.skips), (residual, changed.len()), (out.len(), inner.len()));
    out.extend_from_slice(&inner);
    if let Some((_, plain_time)) = budget.filter(|_| scan.skips)
        && !skips_pay((out.len(), ranges_len(scan, &skips)), (crate::decode_time(time), plain_time), skipped_work)
    {
        return Err(Failed::Retry);
    }
    Ok((out, time, scan.png))
}

/// The base streams whose DEX and class files filter 5 remaps, with their maps: DEX files'
/// first, then class files' not taken already.
fn jvm_pairs(base: (&[&[u8]], &[Option<&[u8]>]), new: (&[&[u8]], &[Option<&[u8]>]), threads: usize) -> Vec<(usize, Maps)> {
    let mut pairs: Vec<(usize, Maps)> = dex_pairs(base.0, new.0, threads)
        .into_iter()
        .map(|(k, maps)| (k, Maps::Dex(maps)))
        .collect();
    let taken: alloc::collections::BTreeSet<usize> = pairs.iter().map(|p| p.0).collect();
    pairs.extend(class_pairs(base, new, threads).into_iter().filter(|p| !taken.contains(&p.0)));
    // Each base stream once (class pairs are deduplicated and skip those taken).
    let order = crate::order_by_key(pairs.len(), |j| pairs[j].0 as u64);
    crate::in_order(pairs, &order)
}

/// The bytes the skip list `skips` adds to a container delta's header (its flag too).
fn ranges_len(scan: Scan, skips: &[u8]) -> usize {
    let varint = |mut v: u64| {
        let mut n = 1usize;
        while v >= 0x80 {
            v >>= 7;
            n += 1;
        }
        n
    };
    let extra = if scan.skips { skips.len() } else { 0 };
    extra + varint(scan.flags()) - varint(Scan { skips: false, ..scan }.flags())
}

/// Whether a container delta of `len` bytes, `ranges` of them its skipped streams' ranges,
/// decoding in `time` (nanoseconds, [`crate::decode_time`]), beats the same without them as level
/// 2 weighs size and decoding time against the plain delta's (`plain_time`;
/// [`crate::rebuild_charge`]): that one `ranges` bytes smaller, decoding `saved` (thousandths of
/// a nanosecond: inflating the skipped streams and their expanded memory) more slowly. The bytes
/// the other one might gain as copy sources are not guessed. Research: `NDT_SKIPPAY=0` takes them
/// wherever found, `NDT_SKIPPRINT=1` prints each.
fn skips_pay((len, ranges): (usize, usize), (time, plain_time): (u64, u64), saved: u64) -> bool {
    let other = len.saturating_sub(ranges);
    let with = len.saturating_add(crate::rebuild_charge(len, time.saturating_sub(plain_time), plain_time));
    let without = other.saturating_add(crate::rebuild_charge(other, time.saturating_add(saved / 1000).saturating_sub(plain_time), plain_time));
    #[cfg(ndelta_knobs)]
    if crate::tune::get("SKIPPRINT", 0) == 1 {
        std::eprintln!("SKIPPAY len {len} ranges {ranges} time {time} saved {saved} plain {plain_time}: {with} against {without}");
    }
    with < without || crate::tune::get("SKIPPAY", 1) == 0
}

/// Base streams the new data holds byte for byte, taken out of `base_streams` (but those the
/// new data's other streams take as their counterparts), named in a skip list ([`skip_list`])
/// so that the decoder's scan does not try them and does not inflate them. Unchanged entries of a zip are copied from the base's compressed bytes; their plain
/// texts were inflated only as a source of rare copies (a jar's decode spent 62% of its
/// instructions inflating the base). Only where the scan's plain text budget never ran short:
/// then with less of it taken, the decoder's scan finds the same streams at every other place.
/// Returns the list (empty: none skipped) and the decoding work (thousandths of a nanosecond)
/// skipping saves: inflating the skipped streams and their expanded memory ([`PACKED_WORK`],
/// [`KERNEL_BASE_PLAIN_WORK`]).
#[allow(clippy::disallowed_methods)] // encoder: one a stream found, held
pub(super) fn skipped((base, base_streams): (&[u8], &mut Vec<Stream>), (new, found): (&[u8], &[Stream]), changed: &[usize], scan: Scan) -> (Vec<u8>, u64) {
    let (stream_max, max_plain) = limits(scan);
    let widest = if scan.xz || scan.zstd { stream_max.max(MAX_XZ_PLAIN) } else { stream_max };
    let total = base_streams.iter().fold(0usize, |n, s| n.saturating_add(s.plain.len()));
    if total.saturating_add(widest) > max_plain {
        return (Vec::new(), 0);
    }
    // By their bytes: one length's were compared each with each (C26, sweep W122).
    let mut bytes: BTreeMap<&[u8], usize> = BTreeMap::new();
    for (k, s) in found.iter().enumerate() {
        bytes.insert(&new[s.start..s.start + s.len], k);
    }
    let partners: alloc::collections::BTreeSet<usize> = counterparts((base, base_streams), (new, found), changed, false).into_iter().flatten().collect();
    let skip: Vec<bool> = base_streams
        .iter()
        .enumerate()
        .map(|(k, b)| !partners.contains(&k) && bytes.contains_key(&base[b.start..b.start + b.len]))
        .collect();
    // Nothing skipped where the list cannot be made (the decoder's scan then finds them all).
    let Some(list) = skip_list(base, scan, base_streams, &skip) else { return (Vec::new(), 0) };
    let work = base_streams
        .iter()
        .zip(&skip)
        .filter(|s| *s.1)
        .map(|(b, _)| PACKED_WORK * b.len as u64 + KERNEL_BASE_PLAIN_WORK * b.plain.len() as u64)
        .sum();
    let mut k = 0;
    base_streams.retain(|_| {
        k += 1;
        !skip[k - 1]
    });
    (list, work)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gzip member inflating to `zeros` zero bytes (1 literal zero + fixed-Huffman length-258
    /// distance-1 matches: ~1.65 MiB for 250 MiB of zeros).
    #[cfg(target_pointer_width = "64")]
    fn gzip_zeros(zeros: usize) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0];
        let (mut bits, mut nbits) = (0u64, 0u32);
        let mut push = |val: u32, len: u32| {
            bits |= u64::from(val) << nbits;
            nbits += len;
            while nbits >= 8 {
                out.push(bits.to_le_bytes()[0]);
                bits >>= 8;
                nbits -= 8;
            }
        };
        // BFINAL=1, BTYPE=01 (fixed Huffman).
        push(0b011, 3);
        // Literal 0: code 48 (00110000), MSB-first => reversed 8-bit 00001100 = 0x0c.
        push(0x0c, 8);
        let mut left = zeros - 1;
        while left >= 258 {
            // Length 258: symbol 285 -> code 11000101 (8 bits), reversed = 10100011 = 0xa3; dist 1 = 00000 (5 bits).
            push(0xa3, 8);
            push(0, 5);
            left -= 258;
        }
        for _ in 0..left {
            push(0x0c, 8);
        }
        // End-of-block: symbol 256 -> 7 zero bits.
        push(0, 7);
        if nbits > 0 {
            out.push(bits.to_le_bytes()[0]);
        }
        out.extend_from_slice(&[0u8; 8]);
        out
    }

    /// When `scan_both` narrows away xz/zstd (dropping `max_plain` from 4 GiB to 1 GiB) and the
    /// narrowed base scan hits `Error::TooLarge` (walk budget exceeded on a leftover stream),
    /// `scan_both` must decline container encoding instead of treating `base` as having no
    /// streams and writing a delta the decoder refuses (council round 18, Opus M2 / Opus2 M1).
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn scan_both_refuses_container_when_narrowed_base_rescan_is_too_large() {
        // 3 x 250 MiB + 1 x 100 MiB + 1 x 200 MiB = 1050 MiB plain in ~6.9 MiB compressed base.
        // First scan (xz=true, 4 GiB cap): accepts all 5 streams (`walked = 0`), finds no xz.
        // Narrowed scan (xz=false, 1 GiB cap): accepts 4 (850 MiB, left = 174 MiB); 5th stream
        // (200 MiB) hits `left = 174 MiB` (> `most_walked` ~115 MiB) -> `Error::TooLarge`.
        let s250 = gzip_zeros(250 << 20);
        let s100 = gzip_zeros(100 << 20);
        let s200 = gzip_zeros(200 << 20);
        let mut base = Vec::with_capacity(s250.len() * 3 + s100.len() + s200.len());
        base.extend_from_slice(&s250);
        base.extend_from_slice(&s250);
        base.extend_from_slice(&s250);
        base.extend_from_slice(&s100);
        base.extend_from_slice(&s200);
        let new = gzip_zeros(1024);
        let wanted = Scan { xz: true, ..Scan::default() };
        let (found, base_streams, used) = scan_both(&base, &new, wanted, 1);
        let bplain: usize = base_streams.iter().map(|s| s.plain.len()).sum();
        assert!(found.is_empty() && base_streams.is_empty(), "narrowed TooLarge must decline container (flags={}, found={}, base={}, bplain={}, base_len={})", used.flags(), found.len(), base_streams.len(), bplain, base.len());
    }

    /// A PNG stream's 4-byte chunk length precedes its `IDAT` signature and can overlap the tail
    /// of a preceding gzip stream by 1–4 bytes; the encoder must leave the overlapping PNG stream
    /// raw rather than panicking on backwards slice `raw_from..s.start` (council r19 Astra A2;
    /// stored 64-byte IDAT payload so the scan actually admits both streams, council r20 Astra B1).
    #[test]
    fn overlapping_png_after_gzip_encodes_without_panic() {
        let png_plain = vec![b'P'; 64];
        let png_len = u16::try_from(png_plain.len()).expect("fits u16");
        let mut zlib = vec![0x78, 0x01, 0x01];
        zlib.extend_from_slice(&png_len.to_le_bytes());
        zlib.extend_from_slice(&(!png_len).to_le_bytes());
        zlib.extend_from_slice(&png_plain);
        zlib.extend_from_slice(&adler32(&png_plain).to_be_bytes());
        let zlen_be = u32::try_from(zlib.len()).expect("fits u32").to_be_bytes();
        let zcrc = crc32(&[b"IDAT", &zlib]).to_be_bytes();
        // Test overlaps of 1, 2, 3, and 4 bytes plus adjacent (0 overlap).
        for overlap in 0usize..=4 {
            let mut gzip_plain = vec![b'G'; 64];
            gzip_plain.extend_from_slice(&zlen_be[..overlap]);
            // Stored deflate block (`0x01`, len, !len, literal bytes) ends with `zlen_be[..overlap]`.
            let plen = u16::try_from(gzip_plain.len()).expect("fits u16");
            let mut new = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0, 1];
            new.extend_from_slice(&plen.to_le_bytes());
            new.extend_from_slice(&(!plen).to_le_bytes());
            new.extend_from_slice(&gzip_plain);
            // Remaining bytes of the 4-byte IDAT chunk length prefix, then `IDAT` + zlib + CRC.
            new.extend_from_slice(&zlen_be[overlap..]);
            new.extend_from_slice(b"IDAT");
            new.extend_from_slice(&zlib);
            new.extend_from_slice(&zcrc);
            let found = streams_within(&new, Scan { png: true, ..Scan::default() }, 1, None, &[], usize::MAX).expect("scan ok");
            assert_eq!(found.len(), 2, "overlap={overlap} must find both gzip and PNG streams");
            assert!(matches!(found[0].kind, Kind::Deflate));
            assert!(matches!(found[1].kind, Kind::Png));
            assert_eq!(found[0].start + found[0].len, found[1].start + overlap, "overlap={overlap}");
            let base = vec![0u8; new.len()];
            let delta = crate::encode_with(&base, &new, Options::level(3).threads(1));
            assert_eq!(crate::decode(&base, &delta).expect("decode ok"), new, "overlap={overlap}");
        }
    }
}
