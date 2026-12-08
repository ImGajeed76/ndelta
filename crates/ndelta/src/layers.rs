//! The grammar of layers inside layers (FORMAT.md, "Layers inside layers"): what a layer's inner
//! delta may be. Each layer checks the layers below it before it decodes its inner delta, with
//! the same splits its decoder uses, in a loop: a delta that breaks the grammar is corrupt before
//! anything recurses, so hostile nesting cannot exhaust the stack.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use crate::{Error, filter, read_varint};

/// A layer kind that may stand once on the way from a delta to its innermost core delta.
#[derive(Clone, Copy)]
#[cfg_attr(not(all(feature = "containers", feature = "base64", feature = "fonts")), allow(dead_code))]
pub(crate) enum Kind {
    /// Filter 8 (the page hashes of code signatures): outside filter 14.
    Signed = 1,
    /// Filter 14 (call-site tables).
    CallSites = 2,
    /// The container layer (`0x40`), and filter 5 around it.
    Container = 4,
    Base64 = 8,
    Font = 16,
    /// A segmented delta's archive entry.
    Archive = 32,
}

/// Checks `inner`, the inner delta of a layer of `kind`, and the layers below it: none of them a
/// checked delta, a history layer or reference, or a kind already open above it; filter 8 not
/// below filter 14; ordinary filters, filter 10 and the word layer around a core delta only.
/// Every inner delta is walked, a segmented core delta's archive entries too (wherever the core
/// delta stands, filter 14's rows' delta included), in a loop. Headers that do not parse are left to the decoders, which refuse
/// them as they always did.
pub(crate) fn check_inner(kind: Kind, inner: &[u8]) -> Result<(), Error> {
    check_from(inner, kind as u8)
}

/// The grammar checked over a whole delta (no check value): a history layer's inner delta as
/// any other, where `past_history`, else only where it reaches back no further than the base
/// (a decoder given the base alone asks for the versions first).
pub(crate) fn check_delta(delta: &[u8], past_history: bool) -> Result<(), Error> {
    let delta = if crate::history::is_layer(delta) {
        let (back, inner) = crate::history::refs(delta)?;
        if !past_history && back != [1] {
            return Ok(());
        }
        inner
    } else {
        delta
    };
    check_from(delta, 0)
}

/// [`check_inner`] of `delta` with the kinds `open` (a mask of [`Kind`]s) open above it. Only
/// the grammar is refused here: a layer of a kind open already by its first byte (and filter
/// number), before its header is read; where a layer's header does not read (a value kept for
/// later versions, a feature this build leaves out, bytes cut short) or its inner delta is
/// missing, the walk stops at it, and that layer's decoder, reading it with the same function,
/// refuses it in its own order. Each layer opens one inner delta, walked next; archive entries,
/// which cannot hold archive entries, are each checked as they are read ([`archive_entries`]):
/// the walk holds a layer at a time (every refusal is the same error, so the order is free).
/// Collected first, 2^27 archive entries of 5 bytes and the stack of them doubled past what a
/// `Vec` holds on 32-bit targets (10 GiB on 64-bit) before any limit (council round 15, Neon M2).
fn check_from(delta: &[u8], open: u8) -> Result<(), Error> {
    let mut next = Some((delta, open));
    while let Some((delta, open)) = next.take() {
        let Some(&first) = delta.first() else { continue };
        // The layer's inner delta and the kind it opens, `None` where its header does not read.
        let below: Option<(&[u8], Option<Kind>)> = match first {
            crate::check::CHECK_BYTE => return Err(Error::Corrupt),
            _ if crate::history::is_layer(delta) => return Err(Error::Corrupt),
            filter::FILTER_BYTE => {
                let Ok((choice, rest)) = filter::split(&delta[1..]) else { continue };
                match choice.filter {
                    filter::MACHO_SIGNATURE if open & Kind::CallSites as u8 != 0 => return Err(Error::Corrupt),
                    filter::MACHO_SIGNATURE => {
                        closed(open, Kind::Signed)?;
                        crate::codesign::read(rest).ok().map(|r| (r.1, Some(Kind::Signed)))
                    }
                    crate::callsite::CALL_SITES => {
                        closed(open, Kind::CallSites)?;
                        match crate::callsite::split(rest) {
                            // The rows' delta, a core delta, is on the way to a core delta too: its
                            // archive entries are walked with this layer open (its first byte is
                            // the decoder's to check, after the inner delta).
                            Ok((rows, inner)) => {
                                archive_entries(rows, open | Kind::CallSites as u8)?;
                                Some((inner, Some(Kind::CallSites)))
                            }
                            Err(_) => None,
                        }
                    }
                    #[cfg(feature = "containers")]
                    filter::CONTAINER_REMAPS => {
                        closed(open, Kind::Container)?;
                        crate::container::split_remaps(rest)
                            .and_then(|(_, container)| crate::container::inner(container))
                            .ok()
                            .map(|inner| (inner, Some(Kind::Container)))
                    }
                    #[cfg(not(feature = "containers"))]
                    filter::CONTAINER_REMAPS => None,
                    filter::DEX_OFFSETS => {
                        let maps = read_varint(rest).ok().and_then(|(len, used)| usize::try_from(len).ok()?.checked_add(used));
                        match maps.and_then(|maps| rest.get(maps..)) {
                            Some(inner) => Some((core_only(inner)?, None)),
                            None => None,
                        }
                    }
                    _ => Some((core_only(rest)?, None)),
                }
            }
            #[cfg(feature = "containers")]
            _ if crate::container::is_layer(delta) => {
                closed(open, Kind::Container)?;
                crate::container::inner(delta).ok().map(|inner| (inner, Some(Kind::Container)))
            }
            #[cfg(feature = "base64")]
            crate::BASE64_BYTE => {
                closed(open, Kind::Base64)?;
                crate::base64::inner(delta).ok().map(|inner| (inner, Some(Kind::Base64)))
            }
            #[cfg(feature = "fonts")]
            crate::font::FONT_BYTE => {
                closed(open, Kind::Font)?;
                crate::font::inner(delta).ok().map(|inner| (inner, Some(Kind::Font)))
            }
            #[cfg(feature = "words")]
            crate::words::WORDS_BYTE => match crate::words::inner(delta) {
                Ok(inner) => Some((core_only(inner)?, None)),
                Err(_) => None,
            },
            _ => {
                archive_entries(delta, open)?;
                None
            }
        };
        next = match below {
            Some((inner, Some(kind))) => Some(open_as(open, kind, inner)?),
            Some((inner, None)) => Some((inner, open)),
            None => None,
        };
    }
    Ok(())
}

/// Refuses a layer of `kind` where that kind is open already: by its first byte (and filter
/// number), before its header is read, so that the grammar needs no header to be readable.
fn closed(open: u8, kind: Kind) -> Result<(), Error> {
    if open & kind as u8 != 0 { Err(Error::Corrupt) } else { Ok(()) }
}

/// `at` with `kind` open as well, unless it is open already.
fn open_as(open: u8, kind: Kind, at: &[u8]) -> Result<(&[u8], u8), Error> {
    if open & kind as u8 != 0 { Err(Error::Corrupt) } else { Ok((at, open | kind as u8)) }
}

/// `inner` if it is a core delta (its archive entries are walked next), else corrupt; none at
/// all (the delta cut short after the layer's header) stops the walk there, as a header that
/// does not read does, and the layer's decoder refuses it (truncated, [`crate::core_inner`]).
fn core_only(inner: &[u8]) -> Result<&[u8], Error> {
    if inner.is_empty() { Ok(inner) } else { crate::core_inner(inner) }
}

/// Checks the deltas of the archive entries of `delta` if it is a segmented core delta (after
/// each entry's base slice length), with `open` and an archive open, as [`check_from`] checks
/// an inner delta; read as [`crate::segment_parts`] reads the entries, to the end of the data
/// (a valid delta's entries end there), none where the entries do not parse. An entry's own
/// archive entries are refused as read (an archive open already), so this recurses once.
fn archive_entries(delta: &[u8], open: u8) -> Result<(), Error> {
    let Ok(body) = crate::versioned(delta) else { return Ok(()) };
    if body.first().is_none_or(|&b| b & 3 != 0b10) {
        return Ok(());
    }
    let mut pos = 0;
    let next = |pos: &mut usize| -> Option<u64> {
        let (value, used) = read_varint(body.get(*pos..)?).ok()?;
        *pos += used;
        Some(value)
    };
    let Some(head) = next(&mut pos) else { return Ok(()) };
    if crate::parse_header(head).0 != crate::LAYOUT_SEGMENTED || next(&mut pos).is_none() {
        return Ok(());
    }
    while pos < body.len() {
        let (Some(_cursor), Some(word)) = (next(&mut pos), next(&mut pos)) else { break };
        let archive = if word & 3 == crate::LAYOUT_SEGMENTED {
            let (Some(_units), Some(layout)) = (next(&mut pos), next(&mut pos)) else { break };
            layout == crate::LAYOUT_SEGMENTED
        } else {
            false
        };
        let Some(len) = usize::try_from(word >> 2).ok() else { break };
        let Some(entry) = body.get(pos..pos.saturating_add(len)) else { break };
        pos += len;
        if archive && let Ok((_, used)) = read_varint(entry) {
            let (entry, open) = open_as(open, Kind::Archive, &entry[used..])?;
            check_from(entry, open)?;
        }
    }
    Ok(())
}

#[cfg(kani)]
pub(crate) mod kani_access {
    use super::{Error, Kind, closed, core_only, open_as};

    pub(crate) fn closed_check(open: u8, kind: Kind) -> Result<(), Error> {
        closed(open, kind)
    }

    pub(crate) fn open_as_check(open: u8, kind: Kind, at: &[u8]) -> Result<(&[u8], u8), Error> {
        open_as(open, kind, at)
    }

    pub(crate) fn core_only_check(inner: &[u8]) -> Result<&[u8], Error> {
        core_only(inner)
    }
}
