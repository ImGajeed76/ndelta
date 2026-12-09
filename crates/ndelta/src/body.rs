//! The core delta's body: one stream, or segments planned over threads, each coded in the
//! layout that pays.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Inputs below this size code the bodies of [`encode_at_least_as_small`] in parallel.
pub(crate) const PARALLEL_BODIES_BELOW: usize = 4 << 20;

/// Encoding time of each level's body in nanoseconds per KiB of new data: medians on one core
/// over text pairs of 64 KiB to 1 MiB of the tuning histories (level 0 0.2-0.3 ns a byte, 1
/// 0.3-0.5, 2 and 3 2.6, 4 8-10, 5 90-110, 6 140-160).
pub(crate) const BODY_NS_PER_KIB: [usize; 7] = [250, 400, 2_600, 2_600, 9_000, 100_000, 150_000];
/// Starting and joining a thread (scoped, on one core: 30 µs).
pub(crate) const THREAD_START_NS: usize = 30_000;
/// A job is given its own thread from this many times [`THREAD_START_NS`]: at most a tenth more
/// processor time for nine tenths of the time it can save. Below that, threads cost more than
/// they gave: level 5 on pairs under 4 KiB took 1.3 times the processor time with threads (and
/// a fresh thread page-faults its tables anew, level 6 1.6 times); splices of a microsecond
/// took 75 µs.
pub(crate) const THREAD_WORTH: usize = 10;

/// Finished deltas of a body that its encoder set aside ([`encode::Shared::take_alternatives`]),
/// with their modelled decoding times: the level chain weighs them with its bodies.
pub(crate) type Alternatives = sync::Lock<Vec<(Vec<u8>, Option<u64>)>>;

/// Adds the codings `shared` set aside to `alternatives` as deltas of `new`.
#[allow(clippy::disallowed_methods)] // encoder: a few deltas set aside, copies of bodies held
fn set_aside(base: &[u8], new: &[u8], shared: &encode::Shared<'_>, alternatives: Option<&Alternatives>) {
    let Some(alternatives) = alternatives else { return };
    if let Some(raw) = shared.take_raw_alternative() {
        alternatives.lock().push((raw, None));
    }
    for ((body, layout), time) in shared.take_alternatives() {
        let mut delta = Vec::with_capacity(16 + body.len());
        coded_header(&mut delta, base, new, layout_code(layout));
        delta.extend_from_slice(&body);
        alternatives.lock().push((delta, Some(time)));
    }
}

/// A delta without its version byte, with its modelled decoding time where known (cycles
/// beyond the delta's start, [`encode::Shared::encode_whole`]); a suffix array of `base` and
/// `new` comes from `sa`.
pub(crate) fn encode_body(base: &[u8], new: &[u8], options: Options, (sa, memo): (&encode::SaCell, Option<&encode::ParseMemo>), (over_cap, unpriced, alternatives): (&core::sync::atomic::AtomicBool, &core::sync::atomic::AtomicBool, Option<&Alternatives>)) -> (Vec<u8>, Option<u64>) {
    let _samples = model::cache_samples(options.level >= Options::MAX_LEVEL && options.cm);
    #[cfg(feature = "cm")]
    let _spare = cm::keep_spare(options.level >= Options::MAX_LEVEL && options.cm && encode::looks_textual(new));
    let prefix = encode::match_len(base, new);
    let suffix = encode::common_suffix(&base[prefix..], &new[prefix..]);
    let inserted = new.len() - prefix - suffix;
    let simple = (inserted <= SPLICE_MAX && tune::get("NOSPLICE", 0) == 0)
        .then(|| splice(base, new, prefix, suffix));
    if let Some(simple) = &simple
        && inserted <= SPLICE_ALWAYS
    {
        let time = encode::Work::splice_time(base.len(), new.len(), inserted, simple.len());
        return (simple.clone(), Some(time));
    }
    let threads = options.thread_count();
    let cfg = options.config().for_changed(inserted);
    // Small edits mostly need only the base around them: try that first, and index all of the
    // base only when the result is big enough for distant matches to matter.
    let changed = base.len().saturating_sub(prefix + suffix);
    let mut near = None;
    if base.len() >= LAZY_INDEX_MIN_BASE
        && times(changed, 8) <= base.len() as u64
        && inserted <= LAZY_INDEX_MAX_INSERTED
    {
        let index =
            encode::Shared::build_sharing(base, new, (prefix, suffix), cfg.near_only(), threads, sa).with_abandon().sharing_parses(memo).stretching_high(options.stretch_high);
        let index = if alternatives.is_some() { index.keeping_alternatives() } else { index };
        let coded = code(
            base,
            new,
            &index,
            threads,
            simple.as_deref(),
            (prefix, suffix),
        );
        if index.over_cap() {
            over_cap.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        if index.unpriced() {
            unpriced.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        set_aside(base, new, &index, alternatives);
        if !index.abandoned() {
            if coded.0.len() <= LAZY_INDEX_ACCEPT {
                return coded;
            }
            near = Some(coded);
        }
    }
    let shared = encode::Shared::build_sharing(base, new, (prefix, suffix), cfg, threads, sa).sharing_parses(memo).stretching_high(options.stretch_high);
    let shared = if alternatives.is_some() { shared.keeping_alternatives() } else { shared };
    let coded = code(
        base,
        new,
        &shared,
        threads,
        simple.as_deref(),
        (prefix, suffix),
    );
    if shared.over_cap() {
        over_cap.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    if shared.unpriced() {
        unpriced.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    set_aside(base, new, &shared, alternatives);
    // Distant candidates can also mislead the parse: keep whichever came out smaller, where
    // both decoding times are modelled within the level's cap of the faster
    // ([`encode::Config::chosen_body`]; an ARM64 rg build at level 4: the coding from the
    // nearby base kept approximate copies at 2.2x the cycles of the whole base's, which had
    // refused them, by 40% fewer bytes).
    let Some(near) = near else {
        return coded;
    };
    let chosen = match (near.1, coded.1) {
        (Some(nt), Some(ct)) => cfg.chosen_body(&[(near.0.len(), nt), (coded.0.len(), ct)], base.len()),
        _ => None,
    };
    if chosen.map_or(near.0.len() < coded.0.len(), |k| k == 0) { near } else { coded }
}

/// Level 0: the fastest level's parse, written raw ([`raw`]); large inputs are parsed in
/// windows on all threads, as level 1 parses them.
pub(crate) fn encode_raw(base: &[u8], new: &[u8], options: Options, whole: bool) -> Vec<u8> {
    let prefix = encode::match_len(base, new);
    let suffix = encode::common_suffix(&base[prefix..], &new[prefix..]);
    // One changed region of a few bytes: a splice, decoded with two copies (the raw operations
    // took 12.1 bytes for a one-character change in 119 text files, the splice 4.0).
    let inserted = new.len() - prefix - suffix;
    if inserted <= SPLICE_ALWAYS {
        return splice(base, new, prefix, suffix);
    }
    let cfg = Options::level(1).config().raw();
    let threads = options.thread_count();
    let shared = encode::Shared::build(
        base,
        Some(new),
        Some((prefix, suffix)),
        new.len(),
        cfg,
        threads,
    );
    let textual = shared.looks_textual(new);
    // The plan (segments, windows) from the data and [`RAW_PLAN_JOBS`] logical jobs, the
    // workers only running it (exec round 64; the default since core round 36). Research
    // (knobs builds, [`raw_plan_mode`]): 1 the serial plan, 0 the workers.
    let plan = match raw_plan_mode() {
        _ if whole => 1,
        1 => 1,
        2..=4 => RAW_PLAN_JOBS,
        _ => threads,
    };
    let (plan, missing) = if textual { shared.work_threads(new, plan) } else { (shared.binary_work_threads(new, plan), 0) };
    let min_log = if textual { MIN_SEGMENT_LOG } else { MIN_BINARY_SEGMENT_LOG };
    let mut segment_log = (new.len() / (2 * plan).max(1)).max(1).ilog2().max(min_log);
    // 32-bit targets: no stream longer than its tables hold ([`stream_held`]).
    let held = stream_held(new.len());
    if !held {
        segment_log = segment_log.min(HELD_SEGMENT_LOG);
    }
    let segment = 1usize << segment_log;
    let split = !held || plan > 1 && new.len() >= 2 * segment;
    // Text the level would parse as one stream, parsed instead in windows that also copy from
    // the new data before them, as level 1 does where that pays ([`prefixed_text`]), and
    // written as one stream.
    // (Where the level splits text in segments, prefixed windows were 0.7-10.8% smaller and
    // 1.0-1.38x slower: fair12-14 0->4 pairs of 4-22 MB on two threads.)
    let prefixed = (textual && !split)
        .then(|| prefixed_starts(new, &shared, plan, missing))
        .flatten()
        .and_then(|(starts, cursors)| shared.prefixed_raw_ops(new, &starts, &cursors, threads));
    let parts = if let Some(ops) = prefixed {
        vec![(0, ops)]
    } else if split {
        parallel(new.len().div_ceil(segment), threads, |k| {
            let start = k * segment;
            let window = &new[start..(start + segment).min(new.len())];
            let cursor = shared.cursor_for(window, start);
            (cursor, shared.raw_ops(window, start, cursor))
        })
    } else {
        vec![(0, shared.raw_ops(new, 0, 0))]
    };
    // Research (`NDT_RAWPLAN=3`): windows written as one stream where that one decodes as
    // pieces (the direct path), else segmented.
    let raw = if parts.len() > 1 && raw_plan_mode() == 3 {
        let one = raw::encode_one(base, new, &parts, (prefix, suffix));
        if matches!(raw::pieces(base, &one, Lim::none(usize::MAX)), Ok(Some(_))) { one } else { raw::encode(base, new, &parts, (prefix, suffix)) }
    } else if parts.len() > 1 && raw_plan_mode() == 4 {
        // Research (`NDT_RAWPLAN=4`): segmented, unless one stream is smaller by the near tie
        // (`1/JOIN_MARGIN`). One stream saves at most the segments' framing and each first
        // operation's base offset ([`RAW_SEGMENT_FRAMING`] each), so it is written only for
        // deltas where that can be the margin.
        let segmented = raw::encode(base, new, &parts, (prefix, suffix));
        if segmented.len() <= RAW_SEGMENT_FRAMING * parts.len() * JOIN_MARGIN {
            let one = raw::encode_one(base, new, &parts, (prefix, suffix));
            if one.len() + one.len() / JOIN_MARGIN < segmented.len() { one } else { segmented }
        } else {
            segmented
        }
    } else {
        raw::encode(base, new, &parts, (prefix, suffix))
    };
    if inserted <= SPLICE_MAX {
        let simple = splice(base, new, prefix, suffix);
        if simple.len() <= raw.len() {
            return simple;
        }
    }
    raw
}

/// Codes `new` with the index `shared`, or as a splice or stored bytes when smaller.
#[allow(clippy::disallowed_methods)] // encoder: the bodies coded, held, copied after a header
fn code(
    base: &[u8],
    new: &[u8],
    shared: &encode::Shared<'_>,
    threads: usize,
    simple: Option<&[u8]>,
    (prefix, suffix): (usize, usize),
) -> (Vec<u8>, Option<u64>) {
    let inserted = new.len() - prefix - suffix;
    // About two segments per logical job ([`plan_jobs`]: the plan's, not the workers'), each at
    // least the level's smallest segment; `threads` only runs the jobs.
    let textual = shared.looks_textual(new);
    let plan = plan_jobs(threads);
    let (plan, missing) = if textual { shared.work_threads(new, plan) } else { (plan, 0) };
    // New text mostly not in the base copies from itself, also across segments: parsed
    // apart, they lost that (a 4 MB YAML from a 71 KB one: 307 → 368 KB in 1 MiB segments).
    let min_log = if textual && base.len() * 2 >= new.len() {
        shared.text_segment_log()
    } else if textual {
        MIN_SEGMENT_LOG
    } else {
        shared.min_binary_segment_log(MIN_BINARY_SEGMENT_LOG)
    };
    let mut segment_log = (new.len() / (2 * plan).max(1))
        .max(1)
        .ilog2()
        .max(min_log);
    if !textual && shared.small_binary_segments() {
        segment_log = min_log;
    }
    // 32-bit targets: data longer than one stream's tables hold is coded in segments that hold
    // theirs, and never joined ([`stream_held`]).
    let held = stream_held(new.len());
    if !held {
        segment_log = segment_log.min(HELD_SEGMENT_LOG);
    }
    let segment = 1usize << segment_log;
    let one_stream = held && new.len() >= 2 * segment && shared.one_stream(new, textual, segment);
    // Binary data the level would code as one stream is coded so only, not also in the plan's
    // segments to keep the smaller: with 8 logical jobs one thread coded both, and the stream
    // won on most pairs (tuning executables at levels 4-6: 1.51-1.69x the encode instructions
    // of a one-job plan; coded so only, 1.000x, the bytes the same on 88 of 99 pair-levels and
    // 0.04-0.56% larger in total; core round 36). Research: `NDT_BINPLAN=0` codes both.
    let plan = if !textual && one_stream && tune::get("BINPLAN", 1) == 1 { 1 } else { plan };
    let mut coded = Vec::with_capacity(16 + new.len() / 8);
    let time;
    // Text whose segments would decode on one thread anyway: parsed in windows on the threads
    // its work pays for, each window copying also from the new data before it, as one stream,
    // where each window's parse pays for that (not light edits: 22 MB of JSON at level 3,
    // 3,588 bytes as one stream, 4,220 so).
    let prefixed = (held && textual && !one_stream && new.len().div_ceil(segment) <= SEGMENTS_PER_THREAD)
        .then(|| prefixed_text(new, shared, (plan, threads), missing))
        .flatten();
    if let Some(((body, layout), prefixed_time)) = prefixed {
        coded_header(&mut coded, base, new, layout_code(layout));
        coded.extend_from_slice(&body);
        time = prefixed_time;
    } else if held && plan > 1 && new.len() >= 2 * segment && textual && !one_stream {
        // Text is parsed in windows on all threads, then coded both ways: as independent
        // segments (decoded in parallel) and as one stream, whose model keeps learning across
        // the windows. One stream must be clearly smaller to give up parallel decoding.
        let count = new.len().div_ceil(segment);
        let starts: Vec<usize> = (0..count).map(|k| k * segment).collect();
        let window = |k: usize| &new[starts[k]..(starts[k] + segment).min(new.len())];
        let cursors: Vec<usize> = (0..count)
            .map(|k| shared.cursor_for(window(k), starts[k]))
            .collect();
        let windows = shared.encode_windows(new, &starts, &cursors, threads);
        let mut segmented = Vec::with_capacity(16 + new.len() / 8);
        coded_header(&mut segmented, base, new, LAYOUT_SEGMENTED);
        write_varint(&mut segmented, u64::from(segment_log));
        for ((body, layout), cursor) in windows.segments.iter().zip(&cursors) {
            write_varint(&mut segmented, *cursor as u64);
            write_varint(
                &mut segmented,
                ((body.len() as u64) << 2) | layout_code(*layout),
            );
            segmented.extend_from_slice(body);
        }
        let (body, layout) = windows.joined;
        // The segments would decode on one thread per `SEGMENTS_PER_THREAD` of them: below
        // that, joining gives up no decoding thread and keeps whatever it saves, less what the
        // level prices its decoding more slowly (`Shared::join_weights`).
        let parallel = count.div_ceil(SEGMENTS_PER_THREAD).min(plan).max(1);
        let margin = if parallel == 1 { 0 } else { body.len() / JOIN_MARGIN };
        let (wj, ws) = shared.join_weights(new, windows.times.0, windows.times.1, parallel > 1);
        // Windows that copy from the ones before have only the joined stream.
        if windows.segments.is_empty() || (body.len() + margin) as u128 * wj < segmented.len() as u128 * ws {
            coded_header(&mut coded, base, new, layout_code(layout));
            coded.extend_from_slice(&body);
            time = windows.times.0;
        } else {
            coded = segmented;
            time = windows.times.1;
        }
    } else if !held
        || ((plan > 1 && (!one_stream || !textual)) || (shared.small_binary_segments() && !textual))
            && new.len() >= 2 * segment
    {
        (coded, time) = binary_segments(base, new, shared, (plan, threads), segment_log, one_stream);
    } else {
        let ((body, layout), whole_time) = shared.encode_whole(new);
        coded_header(&mut coded, base, new, layout_code(layout));
        coded.extend_from_slice(&body);
        time = whole_time;
    }
    // A splice decodes in two copies and its stored bytes.
    let splice_time = |len: usize| Some(encode::Work::splice_time(base.len(), new.len(), inserted, len));
    match simple {
        Some(simple) if simple.len() <= coded.len() => (simple.to_vec(), splice_time(simple.len())),
        _ if coded.len() > inserted + STORED_MARGIN => {
            let stored = splice(base, new, prefix, suffix);
            if stored.len() < coded.len() {
                let time = splice_time(stored.len());
                (stored, time)
            } else {
                (coded, time)
            }
        }
        _ => (coded, time),
    }
}

/// Text parsed in windows on `threads` threads, each window copying also from the new data
/// before it, and coded as one stream; `None` where the level has no such windows, `new` is
/// less than two, there is one thread or the windows' parse does not pay for their prefill
/// (`missing`: the share of unmatched samples, [`encode::Shared::missing_share`]) for any window
/// size giving two. The windows are about two per thread, at least the level's `parse_window`
/// bytes, larger where those do not pay: each indexes what is before it, and 1 MiB windows of
/// 22 MB of JSON on two threads took twice as long as two per thread at level 3.
fn prefixed_text(new: &[u8], shared: &encode::Shared<'_>, (plan, threads): (usize, usize), missing: usize) -> Option<encode::Coding> {
    let (starts, cursors) = prefixed_starts(new, shared, plan, missing)?;
    shared.prefixed_windows(new, &starts, &cursors, threads, &[])
}

/// The starts and base cursors of [`prefixed_text`]'s windows, if it has them.
fn prefixed_starts(new: &[u8], shared: &encode::Shared<'_>, jobs: usize, missing: usize) -> Option<(Vec<usize>, Vec<usize>)> {
    let least = shared.parse_window();
    if least == 0 || new.len() < 2 * least || jobs < 2 {
        return None;
    }
    // About two per logical job, at least the floor; at levels 2-3 larger while a window's
    // parse does not pay for its prefill, as long as there are two.
    let mut window = 1usize << (new.len() / (2 * jobs)).max(1).ilog2().max(least.ilog2());
    while !shared.prefix_pays(new.len(), window, missing) {
        if !shared.windows_grow() {
            return None;
        }
        window *= 2;
        if 2 * window > new.len() {
            return None;
        }
    }
    let count = new.len().div_ceil(window);
    let starts: Vec<usize> = (0..count).map(|k| k * window).collect();
    let cursors: Vec<usize> = starts.iter().map(|&s| shared.cursor_for(&new[s..(s + window).min(new.len())], s)).collect();
    Some((starts, cursors))
}

/// The logical jobs a coding's plan is made for (its windows, segments and starts, and the
/// decoding threads its joins assume): [`PLAN_JOBS`], whatever the worker count, so that the
/// delta's bytes do not depend on the thread count or the machine (user's decision 2026-11-12,
/// thread policy D). The size floors of segments and windows bound the jobs by the data;
/// `threads` only runs them. Research (knobs builds, `NDT_PLAN`): 0 the workers (before core
/// round 36), 1 one job (the one-thread plan on any number of workers), 2 the default.
pub(crate) fn plan_jobs(threads: usize) -> usize {
    match plan_mode() {
        1 => 1,
        2 => PLAN_JOBS,
        _ => threads,
    }
}

/// The plan's mode ([`plan_jobs`]): 2 in every build but a knobs build that sets `NDT_PLAN`.
fn plan_mode() -> usize {
    tune::get("PLAN", 2)
}

/// Level 0's raw plan ([`encode_raw`]): it follows the coded plan ([`plan_mode`]); a knobs build
/// may set it apart (`NDT_RAWPLAN`, research values 3 and 4 included).
pub(crate) fn raw_plan_mode() -> usize {
    tune::get("RAWPLAN", plan_mode())
}

/// The logical jobs of every plan: segments, windows, streamed rounds and the container probe's
/// pieces are cut for 8 jobs on any number of workers (core rounds 32-33 and 36, exec round 64).
const PLAN_JOBS: usize = 8;

/// Binary data coded in segments of `1 << segment_log` bytes; where the level would code it as
/// one stream (`one_stream`), also so, kept where smaller by `1/JOIN_MARGIN`.
#[allow(clippy::disallowed_methods)] // encoder: the bodies coded, held, copied after a header (32-bit targets: into room made for them at once)
fn binary_segments(
    base: &[u8],
    new: &[u8],
    shared: &encode::Shared<'_>,
    (plan, threads): (usize, usize),
    segment_log: u32,
    one_stream: bool,
) -> (Vec<u8>, Option<u64>) {
    let segment = 1usize << segment_log;
    let mut coded = Vec::with_capacity(16 + new.len() / 8);
    // Binary data at the levels with small segments is coded alike on any number of
    // threads: one stream lost to segments on gh by 33%.
    coded_header(&mut coded, base, new, LAYOUT_SEGMENTED);
    write_varint(&mut coded, u64::from(segment_log));
    let count = new.len().div_ceil(segment);
    let window = |k: usize| &new[k * segment..((k + 1) * segment).min(new.len())];
    let cursors: Vec<usize> = (0..count)
        .map(|k| shared.cursor_for(window(k), k * segment))
        .collect();
    let parsed = shared.parse_segments(new, segment, &cursors, threads);
    let (parts, shift, segments_time) = shared.encode_segments(new, segment, &cursors, threads, &parsed);
    let mut chosen_time = segments_time;
    if shift > 0 {
        coded.clear();
        coded_header(&mut coded, base, new, LAYOUT_SEGMENTED);
        write_varint(&mut coded, u64::from(segment_log + shift));
    }
    // 32-bit targets: room for the bodies and their headers (30 bytes at most each) at once, or
    // none to be had, as memory (doubled past 1 GiB it asked for more than a `Vec` holds and
    // panicked; council round 16, Neon M2).
    if !stream_held(new.len()) {
        exact_room(&mut coded, parts.iter().map(|p| p.0.len() + 30).sum());
    }
    for (body, layout, cursor, units) in &parts {
        write_varint(&mut coded, *cursor as u64);
        if *units == 1 {
            write_varint(&mut coded, ((body.len() as u64) << 2) | layout_code(*layout));
        } else {
            // A group of segments coded as one: its size in segments and its layout.
            write_varint(&mut coded, ((body.len() as u64) << 2) | LAYOUT_SEGMENTED);
            write_varint(&mut coded, *units as u64);
            write_varint(&mut coded, layout_code(*layout));
        }
        coded.extend_from_slice(body);
    }
    // Heavily changed data whose segments decode on one thread anyway: the windows parsed in
    // parallel, each copying also from the new data before it, coded as one stream, kept
    // where smaller (at level 3 priced by its decoding time, `Shared::join_weights`). Fonts and images of 2-32 MiB from earlier sets at level 3 (170 pairs):
    // -1.4%, encode +21%; packages -0.8% (1.9x); executables -0.17% (+31%). A 6 MB CFF font
    // adding 10,000 glyphs: 2,051,823 -> 1,866,108 bytes (LOG 2026-10-30). Level 3 only
    // (`binary_window_prefix`; tuning sets 2026-11-02: packages -0.4% and decoded 9x faster).
    // Research (`NDT_BINWIN=2`): at any segment count, the sizes printed.
    let every = tune::get("BINWIN", 1) == 2;
    if !one_stream
        && stream_held(new.len())
        && (count <= SEGMENTS_PER_THREAD || every)
        && shared.binary_window_prefix()
        && times(coded.len(), encode::PREFIX_NEW_SHARE) >= new.len() as u64
        && tune::get("BINWIN", 1) >= 1
    {
        let starts: Vec<usize> = (0..count).map(|k| k * segment).collect();
        // The first window sees no data before it: its parse as a segment is the same.
        let kept: Vec<_> = parsed.iter().take(1).map(|(ops, cfg, _)| Some((ops, *cfg))).collect();
        if let Some(((body, layout), time)) = shared.prefixed_windows(new, &starts, &cursors, threads, &kept) {
            let mut joined = Vec::with_capacity(16 + body.len());
            coded_header(&mut joined, base, new, layout_code(layout));
            joined.extend_from_slice(&body);
            #[cfg(ndelta_research)]
            if every {
                let (whole, _) = shared.encode_segment(new, 0, 0);
                eprintln!("binwin: {count} segments {} prefixed windows joined {} one stream {}", coded.len(), joined.len(), whole.len());
            }
            let (wj, ws) = shared.join_weights(new, time, segments_time, count > SEGMENTS_PER_THREAD);
            if joined.len() as u128 * wj < coded.len() as u128 * ws {
                coded = joined;
                chosen_time = time;
            }
        }
    }
    if one_stream {
        // Binary data the level would code as one stream: coded so too, and kept where smaller
        // by `1/JOIN_MARGIN` when it gives up decoding on several threads (and priced by its
        // decoding time at level 3).
        let ((body, layout), time) = shared.encode_segment_timed(new, 0, 0);
        let parallel = count.div_ceil(SEGMENTS_PER_THREAD).min(plan).max(1);
        let margin = if parallel == 1 { 0 } else { body.len() / JOIN_MARGIN };
        let (wj, ws) = shared.join_weights(new, time, segments_time, parallel > 1);
        if (body.len() + margin) as u128 * wj < coded.len() as u128 * ws {
            coded.clear();
            coded_header(&mut coded, base, new, layout_code(layout));
            coded.extend_from_slice(&body);
            chosen_time = time;
        }
    }
    (coded, chosen_time)
}

#[cfg(test)]
mod tests {
    /// `len` bytes of printable text that repeats little: most of it literals.
    #[cfg(target_pointer_width = "32")]
    fn unmatched_text(len: usize) -> crate::Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut text = crate::Vec::with_capacity(len + 8);
        while text.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            text.extend(x.to_le_bytes().map(|b| if b % 64 == 0 { b'\n' } else { b' ' + b % 95 }));
        }
        text.truncate(len);
        text
    }

    /// The rule's bound: a stream of `isize::MAX / 48` bytes is held, one a byte longer only on
    /// 64-bit targets, and the segments of data past it are held (C20 sweep N11, N12).
    #[test]
    fn streams_are_held_up_to_48_bytes_a_byte() {
        let most = isize::MAX as usize / 48;
        assert!(crate::stream_held(most));
        assert_eq!(crate::stream_held(most + 1), cfg!(target_pointer_width = "64"));
        assert!(crate::stream_held(1 << crate::HELD_SEGMENT_LOG));
        assert!(1usize << (crate::HELD_SEGMENT_LOG + 1) > most);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(crate::HELD_SEGMENT_LOG, 25);
    }

    /// 300 MB of text that repeats little, at level 3: its joined stream's items (8 bytes a
    /// literal) are more than a `Vec` holds on 32-bit targets ("capacity overflow" before; C20
    /// sweep N11). Run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "300 MB of text, 2.4 GB asked for before the fix: run alone"]
    fn text_past_what_one_stream_holds_is_coded_in_segments() {
        let new = unmatched_text(300 << 20);
        let delta = crate::encode_with(&[0u8; 0][..], &new, crate::Options::level(3).threads(2));
        assert!(delta.len() < new.len());
        assert_eq!(crate::decode(&[0u8; 0][..], &delta), Ok(new));
    }

    /// 32-bit targets: past what one stream holds, the segments' bodies are copied into room made
    /// for them at once, exactly their bytes (doubled past 1 GiB, room for incompressible data asked
    /// for more than a `Vec` holds and panicked; council round 16, Neon M2).
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn segments_past_what_a_stream_holds_are_joined_in_exact_room() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let new: alloc::vec::Vec<u8> = (0..(48usize << 20))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect();
        assert!(!crate::stream_held(new.len()));
        let segment = 1usize << crate::HELD_SEGMENT_LOG;
        let parts: alloc::vec::Vec<(usize, crate::encode::Ops)> = new.chunks(segment).map(|w| (0, alloc::vec![(None, w.len())])).collect();
        let delta = crate::raw::encode(&[], &new, &parts, (0, 0));
        assert_eq!(delta.capacity(), delta.len());
        assert_eq!(crate::decode(&[0u8; 0][..], &delta), Ok(new));
    }
}
