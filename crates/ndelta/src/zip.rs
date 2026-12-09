//! Zip structure for streams: local headers read as new data arrives, and the base's central
//! directory, so that a changed entry can be expanded against its counterpart in the base.
//! The container layer reads local headers too; the rest serves streams (std) only.
#![cfg_attr(not(feature = "std"), allow(dead_code))]

use crate::prelude::*;

/// A zip entry: where its local header and its data start, and what the headers say of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name: Vec<u8>,
    pub(crate) header: u64,
    pub(crate) method: u16,
    pub(crate) crc: u32,
    pub(crate) compressed: u64,
    pub(crate) size: u64,
}

const LOCAL: &[u8; 4] = b"PK\x03\x04";
const CENTRAL: &[u8; 4] = b"PK\x01\x02";
const END: &[u8; 4] = b"PK\x05\x06";
const END64_LOCATOR: &[u8; 4] = b"PK\x06\x07";
const END64: &[u8; 4] = b"PK\x06\x06";

/// Bytes a local header takes before its name.
pub(crate) const LOCAL_FIXED: usize = 30;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// The ZIP64 extra field's values for the fields that were `0xffff_ffff`, in their order.
fn zip64(extra: &[u8], wanted: usize) -> Option<Vec<u64>> {
    let mut at = 0usize;
    while at + 4 <= extra.len() {
        let (id, len) = (u16_at(extra, at)?, usize::from(u16_at(extra, at + 2)?));
        if id == 1 {
            let field = extra.get(at + 4..at + 4 + len)?;
            return (0..wanted).map(|k| u64_at(field, 8 * k)).collect();
        }
        at += 4 + len;
    }
    None
}

/// The length of the local header at the start of `data` (its fixed part, name and extra), if
/// `data` holds that much.
pub(crate) fn local_header_len(data: &[u8]) -> Option<usize> {
    if data.get(..4)? != LOCAL {
        return None;
    }
    Some(LOCAL_FIXED + usize::from(u16_at(data, 26)?) + usize::from(u16_at(data, 28)?))
}

/// The entry whose local header starts `data` (found at `header`), if its sizes are in the
/// header (not only in a data descriptor after the data).
pub(crate) fn local_entry(data: &[u8], header: u64) -> Option<Entry> {
    let len = local_header_len(data)?;
    let fixed = data.get(..len)?;
    let flags = u16_at(fixed, 6)?;
    let (mut compressed, mut size) = (u64::from(u32_at(fixed, 18)?), u64::from(u32_at(fixed, 22)?));
    let name_len = usize::from(u16_at(fixed, 26)?);
    let name = fixed.get(LOCAL_FIXED..LOCAL_FIXED + name_len)?.to_vec();
    let extra = fixed.get(LOCAL_FIXED + name_len..)?;
    if size == u64::from(u32::MAX) || compressed == u64::from(u32::MAX) {
        let values = zip64(extra, 2)?;
        (size, compressed) = (values[0], values[1]);
    }
    if flags & 8 != 0 && compressed == 0 {
        return None;
    }
    Some(Entry { name, header, method: u16_at(fixed, 8)?, crc: u32_at(fixed, 14)?, compressed, size })
}

/// The entries of the central directory at the end of `data`, if it has one.
pub(crate) fn central_directory(data: &[u8]) -> Option<Vec<Entry>> {
    let tail = data.len().saturating_sub(65_536 + 22);
    let end = (tail..data.len().saturating_sub(21)).rev().find(|&i| &data[i..i + 4] == END)?;
    let (mut count, mut offset) = (u64::from(u16_at(data, end + 10)?), u64::from(u32_at(data, end + 16)?));
    if offset == u64::from(u32::MAX) || count == 0xffff {
        let locator = end.checked_sub(20)?;
        if data.get(locator..locator + 4)? != END64_LOCATOR {
            return None;
        }
        let at = usize::try_from(u64_at(data, locator + 8)?).ok()?;
        let rec = data.get(at..)?;
        if rec.get(..4)? != END64 {
            return None;
        }
        (count, offset) = (u64_at(rec, 32)?, u64_at(rec, 48)?);
    }
    let mut at = usize::try_from(offset).ok()?;
    let cap = usize::try_from(count).unwrap_or(usize::MAX).min(data.len() / 46).min(1 << 20);
    #[allow(clippy::disallowed_methods)] // at most 2^20 (past that grown fallibly below)
    let mut entries = Vec::with_capacity(cap);
    for _ in 0..count {
        let rec = data.get(at..)?;
        if rec.get(..4)? != CENTRAL {
            return None;
        }
        let (name_len, extra_len, comment_len) =
            (usize::from(u16_at(rec, 28)?), usize::from(u16_at(rec, 30)?), usize::from(u16_at(rec, 32)?));
        let name = rec.get(46..46 + name_len)?.to_vec();
        let extra = rec.get(46 + name_len..46 + name_len + extra_len)?;
        let (mut size, mut compressed, mut header) =
            (u64::from(u32_at(rec, 24)?), u64::from(u32_at(rec, 20)?), u64::from(u32_at(rec, 42)?));
        // ZIP64 holds, in order, those of these that did not fit.
        let big = [size, compressed, header].iter().filter(|&&v| v == u64::from(u32::MAX)).count();
        if big > 0 {
            let mut values = zip64(extra, big)?.into_iter();
            for v in [&mut size, &mut compressed, &mut header] {
                if *v == u64::from(u32::MAX) {
                    *v = values.next()?;
                }
            }
        }
        // Grown as the push grows it, where that can be had: else no index (32-bit targets: 2^25
        // entries, 44 bytes each, doubled past what a `Vec` holds; council round 15, Sol L1).
        entries.try_reserve(1).ok()?;
        #[allow(clippy::disallowed_methods)] // room made just above
        entries.push(Entry { name, header, method: u16_at(rec, 10)?, crc: u32_at(rec, 16)?, compressed, size });
        at = at.checked_add(46 + name_len + extra_len + comment_len)?;
    }
    Some(entries)
}

#[cfg(kani)]
pub(crate) fn kani_zip64(extra: &[u8], wanted: usize) -> Option<Vec<u64>> {
    zip64(extra, wanted)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A zip of stored `files` (name, data): its bytes and where each local header starts.
    #[allow(clippy::cast_possible_truncation)] // test files are small
    fn zip(files: &[(&[u8], &[u8])]) -> (Vec<u8>, Vec<u64>) {
        let (mut out, mut central, mut at) = (Vec::new(), Vec::new(), Vec::new());
        for &(name, data) in files {
            at.push(out.len() as u64);
            let crc = 0x1234_5678u32 ^ data.len() as u32;
            let fixed = |sig: &[u8]| {
                let mut h = sig.to_vec();
                h.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                h.extend_from_slice(&crc.to_le_bytes());
                h.extend_from_slice(&(data.len() as u32).to_le_bytes());
                h.extend_from_slice(&(data.len() as u32).to_le_bytes());
                h.extend_from_slice(&(name.len() as u16).to_le_bytes());
                h
            };
            let mut local = fixed(LOCAL);
            local.extend_from_slice(&[0, 0]);
            local.extend_from_slice(name);
            let mut c = CENTRAL.to_vec();
            c.extend_from_slice(&[20, 0]);
            c.extend_from_slice(&fixed(LOCAL)[4..]);
            c.extend_from_slice(&[0; 12]);
            c.extend_from_slice(&(*at.last().unwrap() as u32).to_le_bytes());
            c.extend_from_slice(name);
            out.extend_from_slice(&local);
            out.extend_from_slice(data);
            central.extend_from_slice(&c);
        }
        let offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(END);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        (out, at)
    }

    #[test]
    fn local_headers_and_central_directory_agree() {
        let (data, at) = zip(&[(b"a.txt", b"hello"), (b"dir/b.bin", &[7; 300])]);
        let central = central_directory(&data).unwrap();
        assert_eq!(central.len(), 2);
        for (entry, &header) in central.iter().zip(&at) {
            let local = local_entry(&data[usize::try_from(header).unwrap()..], header).unwrap();
            assert_eq!(&local, entry);
        }
        assert_eq!(central[1].name, b"dir/b.bin");
        assert_eq!(central[1].compressed, 300);
    }

    #[test]
    fn hostile_zip64_offsets_return_none() {
        // ZIP64 locator with END64 offset = u64::MAX - 2 (would overflow at + 4).
        let mut buf = Vec::new();
        buf.extend_from_slice(END64_LOCATOR);
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(u64::MAX - 2).to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(END);
        buf.extend_from_slice(&[0; 4]);
        buf.extend_from_slice(&0xffffu16.to_le_bytes());
        buf.extend_from_slice(&0xffffu16.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        buf.extend_from_slice(&[0, 0]);
        assert_eq!(central_directory(&buf), None);

        // Valid END64 record at 0 claiming count = u64::MAX and central dir offset = u64::MAX - 2.
        let mut buf2 = Vec::new();
        buf2.extend_from_slice(END64);
        buf2.extend_from_slice(&44u64.to_le_bytes());
        buf2.extend_from_slice(&[0; 20]);
        buf2.extend_from_slice(&u64::MAX.to_le_bytes()); // count at +32
        buf2.extend_from_slice(&0u64.to_le_bytes()); // size at +40
        buf2.extend_from_slice(&(u64::MAX - 2).to_le_bytes()); // offset at +48
        buf2.extend_from_slice(END64_LOCATOR);
        buf2.extend_from_slice(&0u32.to_le_bytes());
        buf2.extend_from_slice(&0u64.to_le_bytes()); // END64 at 0
        buf2.extend_from_slice(&1u32.to_le_bytes());
        buf2.extend_from_slice(END);
        buf2.extend_from_slice(&[0; 4]);
        buf2.extend_from_slice(&0xffffu16.to_le_bytes());
        buf2.extend_from_slice(&0xffffu16.to_le_bytes());
        buf2.extend_from_slice(&u32::MAX.to_le_bytes());
        buf2.extend_from_slice(&u32::MAX.to_le_bytes());
        buf2.extend_from_slice(&[0, 0]);
        assert_eq!(central_directory(&buf2), None);
    }

    /// A ZIP64 central directory of 2^25 + 1 records (1.5 GiB): its entries (44 bytes each on
    /// 32-bit targets, doubled: 2.75 GiB) cannot be held, so the directory gives no index and the
    /// segmented path goes on (it panicked with "capacity overflow"; council round 15, Sol L1).
    /// 1.5 GiB written, 2.9 GiB before the fix: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "2.9 GB: run alone"]
    fn central_directories_past_what_a_vec_holds_give_no_index() {
        let count = (1usize << 25) + 1;
        let dir = 46 * count;
        let (locator, end) = (dir + 56, dir + 76);
        let mut data = alloc::vec![0u8; end + 22];
        for record in data[..dir].as_chunks_mut::<46>().0 {
            record[..4].copy_from_slice(CENTRAL);
        }
        data[dir..dir + 4].copy_from_slice(END64);
        data[dir + 32..dir + 40].copy_from_slice(&(count as u64).to_le_bytes());
        data[locator..locator + 4].copy_from_slice(END64_LOCATOR);
        data[locator + 8..locator + 16].copy_from_slice(&(dir as u64).to_le_bytes());
        data[end..end + 4].copy_from_slice(END);
        data[end + 10..end + 12].copy_from_slice(&0xffffu16.to_le_bytes());
        data[end + 16..end + 20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(central_directory(&data).is_none());
    }
}
