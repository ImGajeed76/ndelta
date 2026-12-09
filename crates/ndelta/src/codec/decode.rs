//! Decoding the operation model's layouts: the output and its room, copies from the base and
//! from the output, the inline and separated layouts.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Output sizes from which [`decode_in`] makes room for a huge page, and its size.
const HUGE_OUTPUT: usize = 1 << 20;
const HUGE_PAGE: usize = 2 << 20;

/// Room that decoded output is written into: a vector's spare capacity ([`decode_in`]), or a
/// segment's place in the whole output (decoded there directly: decoded into buffers of their
/// own and copied into place, segments took a buffer, its memory and its page faults, per
/// thread). The bytes written so far come first, then room not yet written. Writes beyond the
/// room (only a corrupt delta writes more than its output's length) are dropped and mark it
/// over: decoders then fail on the length, as [`Buf::written`] does.
pub(crate) struct Buf<'a> {
    room: &'a mut [MaybeUninit<u8>],
    len: usize,
    over: bool,
}

impl<'a> Buf<'a> {
    pub(crate) fn new(room: &'a mut [MaybeUninit<u8>]) -> Self {
        Self { room, len: 0, over: false }
    }

    /// Room left.
    #[inline(always)]
    fn spare(&self) -> usize {
        self.room.len() - self.len
    }

    #[inline]
    pub(crate) fn push(&mut self, byte: u8) {
        if let Some(slot) = self.room.get_mut(self.len) {
            slot.write(byte);
            self.len += 1;
        } else {
            self.over = true;
        }
    }

    #[inline]
    #[allow(unsafe_code)]
    pub(crate) fn extend_from_slice(&mut self, bytes: &[u8]) {
        let Some(to) = self.room.get_mut(self.len..self.len + bytes.len()) else {
            self.over = true;
            return;
        };
        // SAFETY: `to` holds `bytes.len()` bytes, and no shared slice overlaps it: it is
        // borrowed mutably.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), to.as_mut_ptr().cast::<u8>(), bytes.len());
        }
        self.len += bytes.len();
    }

    /// Appends the written bytes `range` again.
    #[inline]
    #[allow(unsafe_code)]
    pub(crate) fn extend_from_within(&mut self, range: core::ops::Range<usize>) {
        let n = range.len();
        let (done, room) = self.room.split_at_mut(self.len);
        let (Some(from), Some(to)) = (done.get(range), room.get_mut(..n)) else {
            self.over = true;
            return;
        };
        // SAFETY: `from` and `to` hold `n` bytes each, in two disjoint parts of the room.
        unsafe {
            core::ptr::copy_nonoverlapping(from.as_ptr(), to.as_mut_ptr(), n);
        }
        self.len += n;
    }

    /// Appends the first `len` bytes of `chunk` (at most [`SHORT_COPY`]), as one fixed-size move
    /// where the room has it.
    #[inline]
    #[allow(unsafe_code)]
    fn extend_short(&mut self, chunk: &[u8; SHORT_COPY], len: usize) {
        if let Some(to) = self.room.get_mut(self.len..self.len + SHORT_COPY) {
            // SAFETY: `to` holds `SHORT_COPY` bytes, and no shared slice overlaps it: it is
            // borrowed mutably.
            unsafe {
                core::ptr::copy_nonoverlapping(chunk.as_ptr(), to.as_mut_ptr().cast::<u8>(), SHORT_COPY);
            }
            self.len += len;
        } else {
            self.extend_from_slice(&chunk[..len]);
        }
    }

    /// Appends `n` bytes, the `k`th `byte(k)`.
    #[inline]
    pub(crate) fn extend_with(&mut self, n: usize, mut byte: impl FnMut(usize) -> u8) {
        let Some(to) = self.room.get_mut(self.len..self.len + n) else {
            self.over = true;
            return;
        };
        for (k, to) in to.iter_mut().enumerate() {
            to.write(byte(k));
        }
        self.len += n;
    }

    /// Appends `n` zeros, returned to be written over.
    #[inline]
    pub(crate) fn zeroed(&mut self, n: usize) -> &mut [u8] {
        let at = self.len;
        let n = n.min(self.spare());
        self.room[at..at + n].fill(MaybeUninit::new(0));
        self.len += n;
        &mut self[at..]
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
        self.over = false;
    }

    /// Has the system back the next `n` bytes of room with memory now ([`crate::prepare_output`]).
    pub(crate) fn prepare(&mut self, n: usize) {
        let room = self.room.len();
        crate::prepare_output(&mut self.room[self.len.min(room)..self.len.saturating_add(n).min(room)]);
    }

    /// Whether the room starts at `at`.
    pub(crate) fn is_at(&self, at: *const MaybeUninit<u8>) -> bool {
        core::ptr::eq(self.room.as_ptr(), at)
    }

    /// The bytes written: all of them, or an error where writes went beyond the room.
    pub(crate) fn written(&self) -> Result<usize, Error> {
        if self.over { Err(Error::Corrupt) } else { Ok(self.len) }
    }
}

impl core::ops::Deref for Buf<'_> {
    type Target = [u8];

    #[inline(always)]
    #[allow(unsafe_code)]
    fn deref(&self) -> &[u8] {
        // SAFETY: the first `len` bytes of the room have been written.
        unsafe { core::slice::from_raw_parts(self.room.as_ptr().cast::<u8>(), self.len) }
    }
}

impl core::ops::DerefMut for Buf<'_> {
    #[inline(always)]
    #[allow(unsafe_code)]
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `deref`, borrowed mutably.
        unsafe { core::slice::from_raw_parts_mut(self.room.as_mut_ptr().cast::<u8>(), self.len) }
    }
}

/// Where decoders append bytes: a vector, or a [`Buf`].
pub(crate) trait Sink: core::ops::DerefMut<Target = [u8]> {
    fn push(&mut self, byte: u8);
    fn extend_from_slice(&mut self, bytes: &[u8]);
}

#[allow(clippy::disallowed_methods)] // the encoder's word forms and tests: a word's bytes at most
impl Sink for Vec<u8> {
    fn push(&mut self, byte: u8) {
        Vec::push(self, byte);
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        Vec::extend_from_slice(self, bytes);
    }
}

impl Sink for Buf<'_> {
    #[inline]
    fn push(&mut self, byte: u8) {
        Buf::push(self, byte);
    }

    #[inline]
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        Buf::extend_from_slice(self, bytes);
    }
}

/// Room after the output's end for [`Buf::extend_short`]'s fixed-size moves.
const SLACK: usize = SHORT_COPY;

/// Decodes `new_len` bytes with `decode` into `out`, in its buffer's memory (its contents are
/// dropped). Large output reserves 2 MB more of address space (what is never written is never
/// mapped), so that a 2 MB huge page fits inside it where the system gives anonymous memory huge
/// pages (transparent huge pages "always"): a segment of exactly 2 MB otherwise never contains an
/// aligned one, and its 512 pages were faulted in one by one (a 14.6 MB catalog in 2 MB segments:
/// page faults 5,000 → 2,500, decode 55 → 48 ms).
pub(crate) fn decode_in(
    out: &mut Output,
    new_len: usize,
    decode: impl FnOnce(&mut Out<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut buf = core::mem::take(&mut out.buf);
    buf.clear();
    out.holes.clear();
    out.skipped = 0;
    let done = decode_into_room(&mut buf, new_len, out.holing, decode);
    out.buf = buf;
    let (holes, skipped) = done?;
    (out.holes, out.skipped) = (holes, skipped);
    Ok(())
}

/// [`decode_in`] into the spare capacity of `buf` (empty), giving its holes.
fn decode_into_room(
    buf: &mut Vec<u8>,
    new_len: usize,
    holing: bool,
    decode: impl FnOnce(&mut Out<'_>) -> Result<(), Error>,
) -> Result<(Vec<Hole>, usize), Error> {
    let room = new_len.checked_add(SLACK).ok_or(Error::TooLarge)?;
    buf.try_reserve_exact(if room >= HUGE_OUTPUT { room.saturating_add(HUGE_PAGE) } else { room })
        .map_err(|_| Error::TooLarge)?;
    let spare = &mut buf.spare_capacity_mut()[..room];
    let at = spare.as_ptr();
    let mut output = Out::new(Buf::new(spare), holing);
    decode(&mut output)?;
    let len = output.buf.written()?;
    assert!(output.buf.is_at(at) && len <= room, "decoded into the room given");
    let Out { holes, skipped, .. } = output;
    #[allow(unsafe_code)]
    // SAFETY: the first `len` bytes of the spare capacity were written through the `Buf` over
    // it (the same room, checked above).
    unsafe {
        buf.set_len(len);
    }
    Ok((holes, skipped))
}

/// [`decode_in`] into plain output (no holes) of exactly `new_len` bytes in `buf`'s memory.
pub(crate) fn decode_plain(
    buf: Vec<u8>,
    new_len: usize,
    decode: impl FnOnce(&mut Out<'_>) -> Result<(), Error>,
) -> Result<Vec<u8>, Error> {
    let mut out = Output::plain(buf);
    decode_in(&mut out, new_len, decode)?;
    if out.buf.len() == new_len { Ok(out.buf) } else { Err(Error::Corrupt) }
}

/// Appends `len` bytes copied from `dist` (at least 1, at most `out.len()`) back in `out`. A
/// copy longer than its distance repeats its first `dist` bytes: copied in growing pieces of
/// whole periods (4 MB of zeros and 3 MB of `abc` inserted: levels 2 and 3 decode in 7 ms
/// instead of 14 a byte at a time).
#[inline]
pub(crate) fn copy_back(out: &mut Buf<'_>, dist: usize, len: usize) {
    let start = out.len() - dist;
    if dist >= len {
        out.extend_from_within(start..start + len);
        return;
    }
    let end = out.len() + len;
    if len > out.spare() {
        out.over = true;
        return;
    }
    while out.len() < end {
        let piece = (out.len() - start).min(end - out.len());
        out.extend_from_within(start..start + piece);
    }
}

/// Appends the `len` bytes copy `src` names, whose base offset is `offset` (`None` for a
/// target copy), checking every bound.
#[inline]
pub(crate) fn copy_from(
    out: &mut Buf<'_>,
    base: &[u8],
    offset: Option<usize>,
    src: Src,
    len: usize,
) -> Result<(), Error> {
    if let Src::Target(dist) = src {
        if dist == 0 || dist > out.len() {
            return Err(Error::Corrupt);
        }
        let start = out.len() - dist;
        if len <= SHORT_COPY && dist >= SHORT_COPY {
            // As below, from the output.
            let mut chunk = [0u8; SHORT_COPY];
            chunk.copy_from_slice(&out[start..start + SHORT_COPY]);
            out.extend_short(&chunk, len);
        } else {
            copy_back(out, dist, len);
        }
        return Ok(());
    }
    let offset = offset.ok_or(Error::Corrupt)?;
    let source = offset
        .checked_add(len)
        .and_then(|end| base.get(offset..end))
        .ok_or(Error::Corrupt)?;
    // Short copies move a fixed number of bytes, without a call, and drop the excess.
    if len <= SHORT_COPY
        && let Some(chunk) = base
            .get(offset..offset + SHORT_COPY)
            .and_then(|c| c.first_chunk::<SHORT_COPY>())
    {
        out.extend_short(chunk, len);
    } else {
        out.extend_from_slice(source);
    }
    Ok(())
}

/// Copies up to this long are made as one fixed-size move.
const SHORT_COPY: usize = 64;

/// Appends `bytes`, the start of `from` (which goes on after them): a short run as one
/// fixed-size move where `from` holds that many bytes, as [`copy_from`] makes its copies.
#[inline(always)]
pub(crate) fn append_from(out: &mut Buf<'_>, bytes: &[u8], from: &[u8]) {
    if bytes.len() <= SHORT_COPY
        && let Some(chunk) = from.first_chunk::<SHORT_COPY>()
    {
        out.extend_short(chunk, bytes.len());
    } else {
        out.extend_from_slice(bytes);
    }
}

/// [`copy_back`], a short copy from at least [`SHORT_COPY`] back as one fixed-size move.
#[inline(always)]
pub(crate) fn copy_back_short(out: &mut Buf<'_>, dist: usize, len: usize) {
    if len <= SHORT_COPY && dist >= SHORT_COPY {
        let start = out.len() - dist;
        let mut chunk = [0u8; SHORT_COPY];
        chunk.copy_from_slice(&out[start..start + SHORT_COPY]);
        out.extend_short(&chunk, len);
    } else {
        copy_back(out, dist, len);
    }
}

/// A stretch of base bytes an [`Output`] leaves out: where in its `buf` it goes, how much the
/// holes before it leave out, and where in the base it is.
#[derive(Clone, Copy)]
struct Hole {
    at: usize,
    skipped: usize,
    from: usize,
    len: usize,
}

impl Hole {
    /// Where it starts and ends in the output.
    fn span(&self) -> (usize, usize) {
        (self.at + self.skipped, self.at + self.skipped + self.len)
    }
}

/// Decoded output. For a writer, long base copies may be left out of it as holes that the
/// writer fills from the base: a light edit of a large file is then not built in memory (copying
/// the base into fresh pages, and the write reading them back, were most of such a decode).
/// Without holes it is the plain output buffer. Decoders write it through an [`Out`]
/// ([`decode_in`]); its buffer's memory is reused by the next decode into it.
pub(crate) struct Output {
    pub(crate) buf: Vec<u8>,
    holes: Vec<Hole>,
    /// Bytes the holes stand for.
    skipped: usize,
    holing: bool,
}

impl Output {
    /// The output `buf`, without holes.
    pub(crate) const fn plain(buf: Vec<u8>) -> Self {
        Self { buf, holes: Vec::new(), skipped: 0, holing: false }
    }

    /// Output that leaves long base copies out if `holing`.
    pub(crate) const fn new(holing: bool) -> Self {
        Self::reusing(Vec::new(), holing)
    }

    /// [`Output::new`] in the memory of `buf`.
    pub(crate) const fn reusing(buf: Vec<u8>, holing: bool) -> Self {
        Self { buf, holes: Vec::new(), skipped: 0, holing }
    }

    /// The output's length, holes included.
    pub(crate) fn len(&self) -> usize {
        self.buf.len() + self.skipped
    }

    /// The output in order: pieces of `buf` and the base bytes of the holes.
    #[cfg(feature = "std")]
    #[allow(clippy::disallowed_methods)] // within its room: two a hole and one
    pub(crate) fn pieces<'a>(&'a self, base: &'a [u8]) -> Vec<&'a [u8]> {
        let mut pieces = Vec::with_capacity(2 * self.holes.len() + 1);
        let mut done = 0;
        for h in &self.holes {
            pieces.push(&self.buf[done..h.at]);
            pieces.push(&base[h.from..h.from + h.len]);
            done = h.at;
        }
        pieces.push(&self.buf[done..]);
        pieces
    }
}

/// An [`Output`] being decoded: its bytes in a [`Buf`], and its holes.
pub(crate) struct Out<'a> {
    pub(crate) buf: Buf<'a>,
    holes: Vec<Hole>,
    /// Bytes the holes stand for.
    skipped: usize,
    holing: bool,
}

/// Base copies from this long become holes but for their last [`HOLE_TAIL`] bytes, kept for
/// what reads the output just before a position. A page: the least whose fresh memory and copy
/// a hole saves, and below the writer's buffer, where a short piece is copied anyway.
pub(crate) const HOLE_MIN: usize = 4 << 10;
const HOLE_TAIL: usize = 64;

impl<'a> Out<'a> {
    /// The output `buf`, without holes.
    pub(crate) const fn plain(buf: Buf<'a>) -> Self {
        Self::new(buf, false)
    }

    /// Output into `buf` that leaves long base copies out if `holing`.
    pub(crate) const fn new(buf: Buf<'a>, holing: bool) -> Self {
        Self { buf, holes: Vec::new(), skipped: 0, holing }
    }

    /// Starts the output (with `buf` cleared) for `new_len` bytes from `base` and a stream of
    /// `stream_len` bytes, preparing room for what it may hold; without holes if not `holes`
    /// (copies that change what they copy, contexts that read far back).
    pub(crate) fn start(&mut self, base: &[u8], stream_len: usize, new_len: usize, holes: bool) {
        // As level 0's pieces: only where the stream averages long stretches of output (light
        // edits); heavily changed data has few long copies and pays the checks of each.
        self.holing &= holes && new_len / crate::raw::MIN_PIECE >= stream_len;
        self.buf.clear();
        // With holes, room for what the stream can write but its long base copies.
        let base_len = if self.holing { 0 } else { base.len() };
        // Saturating: shifted, a stream past 64 MiB wrapped on 32-bit targets (less memory backed
        // ahead, the decode slower; council round 13 sweep).
        self.buf.prepare(new_len.min(base_len.saturating_add(stream_len.saturating_mul(64)).saturating_add(1 << 16)));
    }

    /// The output's length, holes included.
    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.buf.len() + self.skipped
    }

    /// The length `buf` reaches when the output is `len` bytes long (with the holes so far).
    #[inline(always)]
    pub(crate) fn in_buf_at(&self, len: usize) -> usize {
        len - self.skipped
    }

    /// Appends the base bytes `source`, which start at `offset` in the base.
    #[inline]
    pub(crate) fn extend_from_base(&mut self, source: &[u8], offset: usize) {
        if self.holing && source.len() >= HOLE_MIN {
            self.hole(source, offset);
        } else {
            self.buf.extend_from_slice(source);
        }
    }

    #[cold]
    #[inline(never)]
    fn hole(&mut self, source: &[u8], offset: usize) {
        let left_out = source.len() - HOLE_TAIL;
        #[allow(clippy::disallowed_methods)] // one a base copy of `HOLE_MIN` bytes at least of the output
        self.holes.push(Hole { at: self.buf.len(), skipped: self.skipped, from: offset, len: left_out });
        self.skipped += left_out;
        self.buf.extend_from_slice(&source[left_out..]);
    }

    /// Whether the last `dist` bytes are all in `buf`: no hole is that close.
    #[inline(always)]
    fn in_buf(&self, dist: usize) -> bool {
        !self.holing || dist <= self.buf.len() - self.holes.last().map_or(0, |h| h.at)
    }

    /// Appends `len` bytes copied from `dist` back (1 to [`Out::len`]), as [`copy_back`].
    #[inline]
    pub(crate) fn copy_back(&mut self, base: &[u8], dist: usize, len: usize) {
        if self.in_buf(dist) {
            copy_back(&mut self.buf, dist, len);
        } else {
            self.copy_over_holes(base, dist, len);
        }
    }

    /// [`copy_from`] of a base copy (`offset` given) into `buf` even where it could be a hole:
    /// for a copy that is changed once in place.
    #[inline]
    pub(crate) fn copy_from_plain(&mut self, base: &[u8], offset: Option<usize>, src: Src, len: usize) -> Result<(), Error> {
        copy_from(&mut self.buf, base, offset, src, len)
    }

    /// The output's length so far, holes included, if `buf` is sound ([`Buf::written`]).
    pub(crate) fn written(&self) -> Result<usize, Error> {
        Ok(self.buf.written()? + self.skipped)
    }

    /// [`copy_from`] into this output.
    #[inline]
    pub(crate) fn copy_from(&mut self, base: &[u8], offset: Option<usize>, src: Src, len: usize) -> Result<(), Error> {
        if self.holing {
            return self.copy_from_holing(base, offset, src, len);
        }
        copy_from(&mut self.buf, base, offset, src, len)
    }

    /// [`Out::copy_from`] where there may be holes.
    fn copy_from_holing(&mut self, base: &[u8], offset: Option<usize>, src: Src, len: usize) -> Result<(), Error> {
        match (src, offset) {
            (Src::Target(dist), _) if dist <= self.len() && !self.in_buf(dist) => {
                self.copy_over_holes(base, dist, len);
                Ok(())
            }
            (_, Some(offset)) if len >= HOLE_MIN => {
                let source = offset.checked_add(len).and_then(|end| base.get(offset..end)).ok_or(Error::Corrupt)?;
                self.hole(source, offset);
                Ok(())
            }
            _ => copy_from(&mut self.buf, base, offset, src, len),
        }
    }

    /// The byte `dist` back (none before the start).
    #[inline]
    pub(crate) fn byte_back(&self, base: &[u8], dist: usize) -> Option<u8> {
        if self.in_buf(dist) {
            return self.buf.len().checked_sub(dist).map(|p| self.buf[p]);
        }
        self.byte_at(base, self.len().checked_sub(dist)?)
    }

    /// The byte at output position `at` (below [`Out::len`]).
    #[cold]
    #[inline(never)]
    fn byte_at(&self, base: &[u8], at: usize) -> Option<u8> {
        let k = self.holes.partition_point(|h| h.span().1 <= at);
        match self.holes.get(k) {
            Some(h) if at >= h.span().0 => base.get(h.from + at - h.span().0).copied(),
            h => self.buf.get(at - h.map_or(self.skipped, |h| h.skipped)).copied(),
        }
    }

    /// [`Out::copy_back`] from where holes are: a piece at a time, each from the base or `buf`.
    #[cold]
    #[inline(never)]
    fn copy_over_holes(&mut self, base: &[u8], dist: usize, len: usize) {
        let mut left = len;
        while left > 0 {
            // A copy longer than its distance repeats what it has just written.
            let n = left.min(dist);
            let (mut at, end) = (self.len() - dist, self.len() - dist + n);
            // The holes there are (copying base bytes may add more, after them).
            let (holes, skipped) = (self.holes.len(), self.skipped);
            let mut k = self.holes.partition_point(|h| h.span().1 <= at);
            while at < end {
                let next = self.holes.get(k).filter(|_| k < holes).copied();
                let (hole_start, before) = next.map_or((usize::MAX, skipped), |h| (h.span().0, h.skipped));
                if at < hole_start {
                    let p = at - before;
                    let take = hole_start.min(end) - at;
                    self.buf.extend_from_within(p..p + take);
                    at += take;
                } else if let Some(h) = next {
                    let (from, take) = (h.from + at - hole_start, (h.span().1 - at).min(end - at));
                    self.extend_from_base(&base[from..from + take], from);
                    at += take;
                    k += 1;
                }
            }
            left -= n;
        }
    }
}

/// Decodes the distance of a target copy in operation context `s`, after the output `out`
/// (weighing fresh distances' lowest raw bits by `soft` where given).
pub(super) fn decode_target_dist(
    dec: &mut Decoder<'_>,
    (p, soft): (&mut OpProbs, Option<&mut Soft>),
    st: &State,
    s: usize,
    out: &[u8],
) -> Result<u64, Error> {
    if TARGET_REP && dec.bit(&mut p.is_target_rep[s]) {
        return Ok(st.target_dist as u64);
    }
    let again = st.target_again();
    if let Some(again) = again
        && dec.bit(&mut p.is_target_again[s])
    {
        return Ok(again as u64);
    }
    let older_on = st.older_targets[0] != 0;
    if older_on && dec.bit(&mut p.is_target_old[s]) {
        let k = p.target_old_index.decode(dec);
        return match st.older_targets.get(k) {
            // Never the target distance (`State`'s older distances leave it out); the again
            // distance has its own flag (`Model::encode_target_dist`).
            Some(&d) if d != 0 && again != Some(d as usize) => Ok(u64::from(d)),
            _ => Err(Error::Corrupt),
        };
    }
    let near_on = p.near && st.target_dist != 0;
    let (v, near) = if near_on && dec.bit(&mut p.is_target_near[s]) {
        let k = p.target_near_index.decode(dec);
        let below = dec.bit(&mut p.target_near_below);
        let gap = p.target_near_gap.decode(dec);
        let recent = match k {
            0 => st.target_dist as u64,
            k => u64::from(st.older_targets[k - 1]),
        };
        if recent == 0 {
            return Err(Error::Corrupt);
        }
        let v = if below {
            recent.checked_sub(gap as u64 + 1).ok_or(Error::Corrupt)?
        } else {
            recent + gap as u64 + 1
        };
        (v, Some((k, gap, below)))
    } else if let Some(soft) = soft {
        let at = Candidates { src: out, from: out.len(), back: true, before: before(out) };
        (decode_soft(dec, (&mut p.target_dist, soft), at)? as u64, None)
    } else {
        (p.target_dist.decode(dec) + 1, None)
    };
    // The encoder's order (`Model::encode_target_dist`): no earlier form codes `v`, and a near
    // code is the one `State::near_target` picks. A value beyond the address space is past the
    // output, corrupt anyway.
    let d = usize::try_from(v).map_err(|_| Error::Corrupt)?;
    if d == st.target_dist
        || again == Some(d)
        || (older_on && st.older_target(d).is_some())
        || (near_on && st.near_target(d) != near)
    {
        return Err(Error::Corrupt);
    }
    Ok(v)
}

/// How many distances of `ops`, coded from base cursor `cursor` (with near target codes if
/// `near`), soft source weights would code: the fresh ones with raw bits.
pub(crate) fn soft_distances(ops: &[(Option<Src>, usize)], cursor: usize, near: bool) -> usize {
    let raw = |d: usize| d >> (crate::soft::LOW_BITS + 1) != 0;
    let mut st = State::at(cursor);
    let mut n = 0;
    for &(src, len) in ops {
        match src {
            None => st.push_literals(len),
            Some(src) => {
                n += usize::from(match src {
                    _ if word_ref(src).is_some() => false,
                    Src::Base(offset) => Some(offset) != st.repeat_delta() && raw(offset.abs_diff(st.reps[0])),
                    Src::Target(dist) => {
                        !(TARGET_REP && dist == st.target_dist)
                            && st.target_again() != Some(dist)
                            && st.older_target(dist).is_none()
                            && !(near && st.target_dist != 0 && st.near_target(dist).is_some())
                            && raw(dist)
                    }
                    Src::Rep(_) => false,
                });
                st.apply(src, len);
            }
        }
    }
    n
}

/// The byte before a copy at the end of `out` (the data starts after a newline).
pub(super) fn before(out: &[u8]) -> u8 {
    out.last().copied().unwrap_or(b'\n')
}

/// Codes distance `dist` (at least 1) with `coder`, its lowest raw bits by `soft` over the
/// candidates `at` (see [`crate::soft`]).
#[inline(never)]
pub(super) fn encode_soft(enc: &mut Encoder, (coder, soft): (&mut NumCoder, &mut Soft), dist: usize, at: Candidates<'_>) {
    let low = coder.encode_above(enc, dist as u64 - 1, crate::soft::LOW_BITS);
    if low == 0 {
        return;
    }
    let (n, lo) = (1 << low, dist >> low << low);
    soft.encode(enc, at, (lo, n), dist - lo);
}

/// Decodes a distance coded by [`encode_soft`].
#[inline(never)]
fn decode_soft(dec: &mut Decoder<'_>, (coder, soft): (&mut NumCoder, &mut Soft), at: Candidates<'_>) -> Result<usize, Error> {
    let (lo, low) = coder.decode_above(dec, crate::soft::LOW_BITS);
    let lo = usize::try_from(lo).map_err(|_| Error::Corrupt)?;
    if low == 0 {
        return Ok(lo);
    }
    let k = soft.decode(dec, at, (lo, 1 << low)).ok_or(Error::Corrupt)?;
    Ok(lo + k)
}

/// Decodes one copy (its `is_copy` decision already made) and appends its bytes.
fn decode_copy(
    dec: &mut Decoder<'_>,
    model: &mut Model,
    st: &mut State,
    base: &[u8],
    out: &mut Out<'_>,
    new_len: usize,
) -> Result<Option<usize>, Error> {
    let s = st.ctx();
    let last = st.last();
    let remaining = (new_len - out.len()) as u64;
    let p = &mut model.p;
    let (copy, len) = if dec.bit(&mut p.is_rep0[s]) {
        let len = match model.decode_predicted(dec, (st, base), st.reps[0], (0, 1))? {
            Some(len) => len as u64,
            None => model.p.len[0].decode(dec) + 1,
        };
        (Src::Rep(0), len)
    } else if dec.bit(&mut p.is_rep[s]) {
        let i = p.rep_index[last].decode(dec) + 1;
        if i == DIAGONAL && st.diagonal().is_none() {
            return Err(Error::Corrupt);
        }
        let offset = st.base_offset(Src::Rep(i)).unwrap_or(0);
        let len = match model.decode_predicted(dec, (st, base), offset, (1, 1))? {
            Some(len) => len as u64,
            None => model.p.len[1].decode(dec) + 1,
        };
        (Src::Rep(i), len)
    } else if dec.bit(&mut p.is_target[s]) {
        if model.words && dec.bit(&mut model.word_p.is_word[s]) {
            let rank = model.word_p.rank.decode(dec);
            let form = model.word_p.form.decode(dec);
            let word = usize::try_from(rank).ok().and_then(crate::dict::word).ok_or(Error::Corrupt)?;
            let at = out.buf.len();
            if !crate::dict::put_form(&word, form, &mut out.buf) || (out.buf.len() - at) as u64 > remaining {
                return Err(Error::Corrupt);
            }
            st.apply_word(out.buf.len() - at);
            model.after_copy();
            return Ok(None);
        }
        let dist = decode_target_dist(dec, (&mut model.p, model.soft.as_deref_mut().map(|s| &mut s[0])), st, s, &out.buf)?;
        let p = &mut model.p;
        #[allow(clippy::cast_possible_truncation)]
        let len = if st.repeats_target(dist as usize) {
            p.len_target_rep.decode(dec).saturating_add(1)
        } else {
            p.len[3].decode(dec).saturating_add(MIN_TARGET_COPY as u64)
        };
        if dist == 0 || dist > out.len() as u64 || len > remaining {
            return Err(Error::Corrupt);
        }
        #[allow(clippy::cast_possible_truncation)]
        let (dist, len) = (dist as usize, len as usize);
        out.copy_back(base, dist, len);
        st.apply(Src::Target(dist), len);
        model.after_copy();
        return Ok(None);
    } else if let Some(repeat) = st.repeat_delta()
        && dec.bit(&mut p.is_delta_rep[s])
    {
        let len = match model.decode_predicted(dec, (st, base), repeat, (2, MIN_BASE_COPY))? {
            Some(len) => len as u64,
            None => model.p.len[2].decode(dec).saturating_add(MIN_BASE_COPY as u64),
        };
        (Src::Base(repeat), len)
    } else {
        let back = dec.bit(&mut p.sign[usize::from(last == Class::Lit as usize)]);
        let dist = match model.soft.as_deref_mut() {
            Some([_, soft]) => {
                let at = Candidates { src: base, from: st.reps[0], back, before: before(&out.buf) };
                decode_soft(dec, (&mut p.base_dist, soft), at)? as u64
            }
            None => p.base_dist.decode(dec).saturating_add(1),
        };
        let cursor = st.reps[0] as u64;
        let offset = if back {
            cursor.checked_sub(dist).ok_or(Error::Corrupt)?
        } else {
            cursor.saturating_add(dist)
        };
        // Beyond the address space (32-bit targets): past any base, so corrupt below.
        let offset = usize::try_from(offset.min(u64::MAX >> 1)).unwrap_or(usize::MAX >> 1);
        // The repeat delta's position has its own flag (`Model::encode_copy_body`).
        if Some(offset) == st.repeat_delta() {
            return Err(Error::Corrupt);
        }
        let len = match model.decode_predicted(dec, (st, base), offset, (2, MIN_BASE_COPY))? {
            Some(len) => len as u64,
            None => model.p.len[2].decode(dec).saturating_add(MIN_BASE_COPY as u64),
        };
        (Src::Base(offset), len)
    };
    if len > remaining || len == model.not_rest as u64 {
        return Err(Error::Corrupt);
    }
    #[allow(clippy::cast_possible_truncation)]
    let len = len as usize;
    let offset = st.base_offset(copy).ok_or(Error::Corrupt)?;
    let source = offset
        .checked_add(len)
        .and_then(|end| base.get(offset..end))
        .ok_or(Error::Corrupt)?;
    out.extend_from_base(source, offset);
    st.apply(copy, len);
    model.after_copy();
    Ok(Some(offset))
}

/// Decodes a delta whose literals are coded inline with the operations into `out`.
pub(crate) fn decode_output(
    base: &[u8],
    stream: &[u8],
    new_len: usize,
    cursor: usize,
    out: &mut Out<'_>,
    spare: &mut Spare,
) -> Result<(), Error> {
    decode_inline(base, stream, (new_len, cursor), None, InlineModels::PLAIN, (out, spare))
}

/// What a [`crate::Decoder`] keeps from one decode for the next: the model of inline and
/// separated deltas, whose literal tables are a decode's largest allocation; and within a
/// history decode, the buffers of the versions it no longer needs, for the next ones.
#[derive(Debug, Default)]
pub(crate) struct Spare {
    /// Boxed: inline, every decode's frame held it (eight stack pages first touched), also the
    /// fast layout's, which never uses it.
    model: Option<Box<Model>>,
    versions: Vec<Vec<u8>>,
}

/// A copy holds nothing: what it holds is only memory to reuse.
impl Clone for Spare {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Spare {
    /// An empty buffer for a version of `len` bytes, in the memory of one given back if there
    /// is one: the smallest that holds it, else the largest, grown with an eighth more room so
    /// that the next versions, a little longer, still fit (room never written costs no memory).
    /// Where that cannot be had, exactly the room (32-bit targets: past half of what a `Vec`
    /// holds the eighth more failed, the room stayed short, and the copies into it doubled it
    /// past what a `Vec` holds; council round 15, Neon L2); else the decode reports it.
    pub(crate) fn version(&mut self, len: usize) -> Vec<u8> {
        let need = len.saturating_add(SLACK);
        let fit = |b: &Vec<u8>| match b.capacity() {
            c if c >= need => (false, c),
            c => (true, usize::MAX - c),
        };
        let best = (0..self.versions.len()).min_by_key(|&i| fit(&self.versions[i]));
        let mut buf = best.map(|i| self.versions.swap_remove(i)).unwrap_or_default();
        buf.clear();
        if buf.capacity() < need && buf.try_reserve(need.saturating_add(len / 8)).is_err() {
            let _ = buf.try_reserve_exact(need);
        }
        buf
    }

    /// Gives back the buffer of a version no longer needed.
    pub(crate) fn give_version(&mut self, buf: Vec<u8>) {
        #[allow(clippy::disallowed_methods)] // one a version held, given back
        self.versions.push(buf);
    }

    /// Drops the version buffers given back: a decoder keeps them only within a decode.
    pub(crate) fn drop_versions(&mut self) {
        self.versions = Vec::new();
    }

    /// A model as [`Model::new`] makes it, in the memory of the last one. The decoding loops
    /// take it as an argument: moved into a local and back, it cost 2-4K instructions a decode.
    fn model(&mut self) -> &mut Model {
        if let Some(model) = self.model.as_mut() {
            model.renew();
        }
        self.model.get_or_insert_with(new_model)
    }
}

/// A new model, out of line: its construction's frame stays out of the decodes that need none
/// (and made where it lives, not on the stack first).
#[cold]
#[inline(never)]
fn new_model() -> Box<Model> {
    Box::write(Box::new_uninit(), Model::new())
}

/// Decodes inline-coded operations whose base copies are approximate if `approx` is given,
/// with the models `models` says.
fn decode_inline(
    base: &[u8],
    stream: &[u8],
    (new_len, cursor): (usize, usize),
    approx: Option<crate::approx::Approx>,
    models: InlineModels,
    (out, spare): (&mut Out<'_>, &mut Spare),
) -> Result<(), Error> {
    let model = spare.model();
    // Binary contexts get a loop of their own: the plain one stays as lean as before.
    if models.binary {
        decode_inline_with::<true>(base, stream, (new_len, cursor), approx, models, (out, model))
    } else {
        decode_inline_with::<false>(base, stream, (new_len, cursor), approx, models, (out, model))
    }
}

/// [`decode_inline`] with binary contexts if `BINARY`, in `model` (an argument, as for
/// [`decode_separated_ops`]).
fn decode_inline_with<const BINARY: bool>(
    base: &[u8],
    stream: &[u8],
    (new_len, cursor): (usize, usize),
    mut approx: Option<crate::approx::Approx>,
    models: InlineModels,
    (out, model): (&mut Out<'_>, &mut Model),
) -> Result<(), Error> {
    let mut dec = Decoder::new(stream);
    model.set_up_decoding(models, base, new_len);
    // Soft distances and binary contexts read the output far back.
    out.start(base, stream.len(), new_len, approx.is_none() && !BINARY && model.soft.is_none());
    model.predict_lengths(approx.is_none());
    let arm64 = model.p.arm64;
    let mut st = State::at(cursor);
    // Binary contexts: the x86 state (rebuilt from the output after copies, when a literal
    // needs it) and the byte two back.
    let mut x86 = X86State::default();
    let mut x86_current = true;
    let mut earlier = 0u8;
    let mut tally = crate::tune::Tally::default();
    // Where `buf` ends, holes left out: it changes only with copies.
    let mut end = new_len;
    while out.buf.len() < end {
        if dec.overrun() {
            return Err(Error::Truncated);
        }
        let before = out.buf.last().copied().unwrap_or(0);
        let ctx = if BINARY {
            u16::from(earlier) << 8 | u16::from(before)
        } else {
            u16::from(before)
        };
        if dec.bit(model.p.copy_flag(&st, ctx)) {
            let at = out.buf.len();
            let offset = decode_copy(&mut dec, model, &mut st, base, out, new_len)?;
            end = out.in_buf_at(new_len);
            tally.copy();
            if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
                approx.decode(&mut dec, base, offset, &mut out.buf, at)?;
            }
            if BINARY {
                x86_current = false;
                earlier = out.buf.len().checked_sub(2).map_or(0, |i| out.buf[i]);
            }
        } else {
            model.seed_literals(base);
            let matched = st.match_byte_by(base, |dist| out.byte_back(base, dist));
            let key = if BINARY && arm64 {
                literal_key(u16::from(before), arm64_slot(out.len()))
            } else if BINARY {
                if !x86_current {
                    x86 = X86State::of(&out.buf);
                    x86_current = true;
                }
                literal_key(u16::from(before), x86.slot())
            } else {
                u16::from(before)
            };
            let byte = if model.lit.mixes() {
                let buf = &out.buf;
                let earlier = buf.len().checked_sub(2).map_or(0, |i| buf[i]);
                model.lit.decode_mixed(&mut dec, key, (before, earlier, older_bytes(buf, buf.len())), matched)
            } else {
                model.lit.decode(&mut dec, key, matched)
            };
            out.buf.push(byte);
            if BINARY {
                x86 = x86.step(byte);
                earlier = before;
            }
            st.push_literal();
            tally.literal_bytes(1);
        }
    }
    #[cfg(ndelta_knobs)]
    {
        let layout = match (&approx, BINARY, model.lit.mixes()) {
            (Some(_), true, _) => "iapb",
            (Some(_), false, _) => "iapx",
            (None, true, _) => "inlb",
            (None, false, true) => "inlm",
            (None, false, false) => "inl",
        };
        tally.report(layout, out.len(), stream.len());
        crate::tune::work::add(layout, &[("seeded", u64::from(model.lit.is_seeded()))]);
        if model.lit.mixes_cm() {
            crate::tune::work::add(layout, &[("cm_segs", 1), ("cm_out", out.len() as u64)]);
        }
        if let Some(approx) = &approx {
            approx.report_work(BINARY);
        }
    }
    let _ = tally;
    if dec.ended() { Ok(()) } else { Err(Error::Corrupt) }
}

/// Models of an inline-coded stream beyond the plain ones, named by the literal count of the
/// separated layout's inline modes (bit 0 `mixed`, bit 1 `binary`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct InlineModels {
    /// Literals mix in the second model of binary literals ([`LitCoder::mix_binary`]).
    pub(crate) mixed: bool,
    /// The second model's contexts are both bytes before (text) rather than the byte two
    /// before and the class of the byte before.
    pub(crate) order2: bool,
    /// Copy flags are in the contexts of binary data ([`binary_flag_class`]).
    pub(crate) binary: bool,
    /// Target distances are coded only as they are, never as near a recent one (binary
    /// data: its near distances cost more than they saved, vim +30%).
    pub(crate) exact_targets: bool,
    /// Encoder only (approximate copies code it themselves): whether their flags know the
    /// maps' predictions ([`crate::approx::Approx::predicting`]).
    pub(crate) predicted: bool,
    /// Literals of the mixed model are coded by context mixing ([`crate::cm`]).
    pub(crate) cm: bool,
    /// Target copies may be words of the static dictionary ([`crate::dict`]).
    pub(crate) words: bool,
    /// The lowest raw bits of fresh copy distances are coded by the candidates' learned
    /// weights ([`crate::soft`]).
    pub(crate) soft: bool,
}

impl InlineModels {
    pub(crate) const PLAIN: Self = Self {
        mixed: false,
        order2: false,
        binary: false,
        exact_targets: false,
        predicted: false,
        cm: false,
        words: false,
        soft: false,
    };

    pub(crate) const fn bits(self) -> u64 {
        self.mixed as u64
            | (self.binary as u64) << 1
            | (self.order2 as u64) << 2
            | (self.exact_targets as u64) << 3
            | (self.cm as u64) << 4
            | (self.words as u64) << 5
            | (self.soft as u64) << 6
    }

    const fn from_bits(bits: usize) -> Option<Self> {
        // The order-2 contexts and context mixing belong to the mixed model.
        if bits > 127 || bits & 5 == 4 || bits & 0x11 == 0x10 {
            return None;
        }
        Some(Self {
            mixed: bits & 1 == 1,
            order2: bits & 4 == 4,
            binary: bits & 2 == 2,
            exact_targets: bits & 8 == 8,
            predicted: false,
            cm: bits & 16 == 16,
            words: bits & 32 == 32,
            soft: bits & 64 == 64,
        })
    }

    /// Whether these are only the plain models.
    pub(crate) const fn plain(self) -> bool {
        !self.mixed && !self.binary && !self.exact_targets && !self.words && !self.soft
    }
}

/// How the separated layout stores its literals and copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiteralMode {
    /// The literal bytes themselves.
    Raw = 0,
    /// Each literal minus the base byte on the diagonal of the last copy.
    Diffs = 1,
    /// Raw literals, and base copies may be approximate (`approx.rs`).
    Approximate = 2,
    /// As `Approximate`, with change flags also looking at the base byte after.
    ApproximateAhead = 3,
    /// As `Approximate`, with change flags and differences also predicted from the previous
    /// cluster of changes (records of a fixed layout, such as archive headers).
    ApproximateClusters = 4,
    /// Approximate copies as in `Approximate`, with the literals coded inline as in the
    /// inline layout (none in the separate stream).
    InlineApproximate = 5,
    /// The same with `ApproximateAhead`'s flags.
    InlineApproximateAhead = 6,
    /// The inline layout, behind this header for its literal count, which says (as for the
    /// other inline modes) whether literals mix in the second model of binary literals.
    Inline = 7,
}

/// Bits of the separated layout's header that hold the literal mode.
pub(crate) const MODE_BITS: u32 = 3;

/// Whether a separated layout's `body` codes its literals inline by context mixing (tests).
#[cfg(all(test, feature = "cm"))]
pub(crate) fn mixes_contexts(body: &[u8]) -> bool {
    crate::read_varint(body).is_ok_and(|(head, _)| {
        LiteralMode::from_bits(head & ((1 << MODE_BITS) - 1)).is_ok_and(LiteralMode::inline)
            && usize::try_from(head >> MODE_BITS).ok().and_then(InlineModels::from_bits).is_some_and(|m| m.cm)
    })
}

/// Whether a separated layout's `body` codes its literals by context mixing, from its header:
/// what a decoder built without `cm` refuses ([`decode_separated_output`]); for [`crate::inspect`].
pub(crate) fn declares_cm(body: &[u8]) -> bool {
    crate::read_varint(body).is_ok_and(|(head, _)| {
        LiteralMode::from_bits(head & ((1 << MODE_BITS) - 1)).is_ok_and(LiteralMode::inline)
            && usize::try_from(head >> MODE_BITS).ok().and_then(InlineModels::from_bits).is_some_and(|m| m.cm)
    })
}

impl LiteralMode {
    pub(crate) fn from_bits(bits: u64) -> Result<Self, Error> {
        match bits {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Diffs),
            2 => Ok(Self::Approximate),
            3 => Ok(Self::ApproximateAhead),
            4 => Ok(Self::ApproximateClusters),
            5 => Ok(Self::InlineApproximate),
            6 => Ok(Self::InlineApproximateAhead),
            7 => Ok(Self::Inline),
            _ => Err(Error::Corrupt),
        }
    }

    /// Whether literals are coded inline with the operations.
    pub(crate) fn inline(self) -> bool {
        matches!(
            self,
            Self::InlineApproximate | Self::InlineApproximateAhead | Self::Inline
        )
    }

    /// Whether base copies may be approximate.
    pub(crate) fn approximates(self) -> bool {
        matches!(
            self,
            Self::Approximate
                | Self::ApproximateAhead
                | Self::ApproximateClusters
                | Self::InlineApproximate
                | Self::InlineApproximateAhead
        )
    }

    /// For approximate copies, the model that codes their differences.
    pub(crate) fn approximate(self) -> Option<crate::approx::Approx> {
        self.approximate_reusing(None)
    }

    /// [`LiteralMode::approximate`] in the memory of `old`, a model that is done, if given.
    pub(crate) fn approximate_reusing(self, old: Option<crate::approx::Approx>) -> Option<crate::approx::Approx> {
        use crate::approx::Approx;
        let (ahead, clusters) = match self {
            Self::Approximate | Self::InlineApproximate => (false, false),
            Self::ApproximateAhead | Self::InlineApproximateAhead => (true, false),
            Self::ApproximateClusters => (false, true),
            Self::Raw | Self::Diffs | Self::Inline => return None,
        };
        Some(match old {
            Some(old) => old.renewed(ahead, clusters),
            None => Approx::new(ahead, clusters),
        })
    }
}

/// Decodes a delta whose literals are a separate block-coded stream (the operations only say
/// how many of them come before each copy) into `out`.
pub(crate) fn decode_separated_output(
    base: &[u8],
    data: &[u8],
    new_len: usize,
    cursor: usize,
    out: &mut Out<'_>,
    spare: &mut Spare,
) -> Result<(), Error> {
    let (header, used) = crate::read_varint(data)?;
    let mode = LiteralMode::from_bits(header & ((1 << MODE_BITS) - 1))?;
    trace!("literal mode", header & ((1 << MODE_BITS) - 1));
    let count = header >> MODE_BITS;
    if mode.inline() {
        // Mode 7 names a model at least: without, it is the inline layout behind a header
        // (FORMAT.md, "Separated layout").
        if count == 0 && mode == LiteralMode::Inline {
            return Err(Error::Corrupt);
        }
        // Inline modes code no separate literals; their count says which models they use (from
        // 128 on: kept for later versions, on any target; the pairs `from_bits` refuses are
        // invalid).
        let models = usize::try_from(count)
            .ok()
            .and_then(InlineModels::from_bits)
            .ok_or(if count > 127 { Error::UnsupportedVersion } else { Error::Corrupt })?;
        for bit in 0..7 {
            if count >> bit & 1 == 1 {
                trace!("inline model bit", bit);
            }
        }
        if models.cm && !cfg!(feature = "cm") {
            return Err(Error::MissingFeature("cm"));
        }
        return decode_inline(base, &data[used..], (new_len, cursor), mode.approximate(), models, (out, spare));
    }
    let count = usize::try_from(count).map_err(|_| Error::Corrupt)?;
    if count > new_len {
        return Err(Error::Corrupt);
    }
    let mut pos = used;
    let literals = crate::rans::decode(data, &mut pos, count)?;
    let stream = &data[pos..];
    decode_separated_ops(base, (stream, &literals), (new_len, cursor), mode, (out, spare.model()))
}

/// The operations of a separated delta (`stream`, its literals `literals`), coded in `mode`. The
/// model is an argument, not a reference fetched from the spare: through one (whose stores the
/// compiler cannot tell from the output's), the inline loop took 0.4% more instructions.
fn decode_separated_ops(
    base: &[u8],
    (stream, literals): (&[u8], &[u8]),
    (new_len, cursor): (usize, usize),
    mode: LiteralMode,
    (out, model): (&mut Out<'_>, &mut Model),
) -> Result<(), Error> {
    let mut approx = mode.approximate();
    out.start(base, stream.len(), new_len, approx.is_none());
    let mut dec = Decoder::new(stream);
    model.p.near = mode == LiteralMode::Raw;
    let mut st = State::at(cursor);
    model.predict_lengths(approx.is_none());
    let mut next = 0usize;
    let mut tally = crate::tune::Tally::default();
    while out.len() < new_len {
        if dec.overrun() {
            return Err(Error::Truncated);
        }
        let run = model.p.lit_run[st.last()].decode(&mut dec);
        let run = usize::try_from(run).map_err(|_| Error::Corrupt)?;
        let run_end = next.checked_add(run).ok_or(Error::Corrupt)?;
        let lits = literals.get(next..run_end).ok_or(Error::Corrupt)?;
        if out.len() + run > new_len {
            return Err(Error::Corrupt);
        }
        if mode == LiteralMode::Diffs {
            let from = st.diagonal_start();
            out.buf.extend_with(lits.len(), |k| {
                lits[k].wrapping_add(base.get(from.wrapping_add(k)).copied().unwrap_or(0))
            });
        } else {
            out.buf.extend_from_slice(lits);
        }
        next = run_end;
        if run > 0 {
            st.push_literals(run);
        }
        tally.run(run);
        if out.len() == new_len {
            break;
        }
        let at = out.buf.len();
        let offset = decode_copy(&mut dec, model, &mut st, base, out, new_len)?;
        tally.copy();
        if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
            approx.decode(&mut dec, base, offset, &mut out.buf, at)?;
        }
    }
    if next != literals.len() {
        return Err(Error::Corrupt);
    }
    #[cfg(ndelta_knobs)]
    {
        let layout = match (&approx, mode) {
            (Some(_), _) => "sapx",
            (None, LiteralMode::Diffs) => "sdif",
            _ => "sep",
        };
        tally.literal_bytes(literals.len());
        tally.report(layout, out.len(), stream.len());
        if let Some(approx) = &approx {
            approx.report_work(false);
        }
    }
    let _ = tally;
    if dec.ended() { Ok(()) } else { Err(Error::Corrupt) }
}

#[cfg(test)]
mod prepare_tests {
    use super::*;

    /// `Buf::prepare` takes any count, also past the room from bytes already written (council
    /// round 2: Neon #12).
    #[test]
    fn prepare_takes_any_count() {
        let mut room = [MaybeUninit::new(0u8); 64];
        let mut buf = Buf::new(&mut room);
        buf.zeroed(10);
        buf.prepare(usize::MAX);
        buf.prepare(0);
        assert_eq!(buf.written(), Ok(10));
    }

    /// A version buffer that cannot have its room with an eighth more has exactly its room, where
    /// that can be had, else it is left to the decode (council round 15, Neon L2).
    #[test]
    fn version_buffers_have_their_room_or_are_too_large() {
        let mut spare = Spare::default();
        spare.give_version(Vec::with_capacity(64));
        assert_eq!(spare.version(isize::MAX.unsigned_abs() - 4).capacity(), 64);
        assert!(spare.version(100).capacity() >= 100 + SLACK);
    }

    /// On 32-bit targets a buffer of 1,100 MiB given back, asked for 1,200 MiB: an eighth more
    /// cannot be held (doubled from 1,100 MiB), exactly what is needed can. Address space only
    /// (2.3 GB): run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "2.3 GB of address space: run alone"]
    fn version_buffers_past_half_a_vec_have_exactly_their_room() {
        let mut spare = Spare::default();
        spare.give_version(Vec::with_capacity(1100 << 20));
        let buf = spare.version(1200 << 20);
        assert!(buf.capacity() >= (1200 << 20) + SLACK, "{} bytes of room", buf.capacity());
    }
}
