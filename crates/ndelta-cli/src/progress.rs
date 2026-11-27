//! A progress line on stderr for runs longer than half a second, only where stderr is a
//! terminal: what the run does, how far it is where the tool can tell (bytes of a decode's
//! output written, items of a list), and the time so far; redrawn in place a few times a second,
//! and cleared when the run ends. The library reports no progress: encodes show the time alone.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The line appears after this long.
const AFTER: Duration = Duration::from_millis(500);
/// And is redrawn this often.
const EVERY: Duration = Duration::from_millis(200);

/// What a run counts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    Bytes,
    Items,
}

/// The total a run counts to, found at the first redraw (none: the time alone).
pub(crate) type Total = Box<dyn FnOnce() -> Option<u64> + Send>;

struct Shared {
    stop: AtomicBool,
    done: Arc<AtomicU64>,
}

/// A progress line, drawn by a thread of its own until finished (or dropped).
pub(crate) struct Progress {
    inner: Option<(Arc<Shared>, JoinHandle<()>)>,
}

impl Progress {
    /// A progress line saying `what`, counting `done` (of `total`, in `unit`): none unless stderr
    /// is a terminal and `show`.
    pub(crate) fn start(show: bool, what: String, done: Arc<AtomicU64>, total: Option<Total>, unit: Unit) -> Self {
        if !show || !std::io::stderr().is_terminal() {
            return Self { inner: None };
        }
        let shared = Arc::new(Shared { stop: AtomicBool::new(false), done });
        let seen = Arc::clone(&shared);
        // The default stack (touched pages only are resident): the total reads a delta's
        // headers (`ndelta::decoded_len`), more than 64 KiB allowed for in a debug build, and
        // some systems refuse so small a stack.
        let handle = std::thread::Builder::new().name("progress".into()).spawn(move || draw(&seen, &what, total, unit));
        Self { inner: handle.ok().map(|h| (shared, h)) }
    }

    /// Ends the line (clearing it).
    pub(crate) fn finish(&mut self) {
        if let Some((shared, handle)) = self.inner.take() {
            shared.stop.store(true, Ordering::Relaxed);
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}

fn draw(shared: &Shared, what: &str, total: Option<Total>, unit: Unit) {
    let start = Instant::now();
    let mut total = total;
    let mut known = None;
    let mut drawn = false;
    let st = crate::style::err();
    loop {
        let wait = if drawn { EVERY } else { AFTER.saturating_sub(start.elapsed()) };
        std::thread::park_timeout(wait);
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        if start.elapsed() < AFTER {
            continue;
        }
        if let Some(f) = total.take() {
            known = f();
        }
        let done = shared.done.load(Ordering::Relaxed);
        let width = crate::style::columns().saturating_sub(1);
        let (line, time) = render(what, done, known, unit, start.elapsed(), width);
        let mut stderr = std::io::stderr().lock();
        let _ = write!(stderr, "\r{line}{}\x1b[K", st.dim(&time));
        let _ = stderr.flush();
        drawn = true;
    }
    if drawn {
        let mut stderr = std::io::stderr().lock();
        let _ = write!(stderr, "\r\x1b[K");
        let _ = stderr.flush();
    }
}

/// Formats one progress line `(body, elapsed_suffix)` fitting within `width` columns.
fn render(what: &str, done: u64, total: Option<u64>, unit: Unit, elapsed: Duration, width: usize) -> (String, String) {
    let far = match (unit, total) {
        (Unit::Bytes, Some(t)) if done > 0 && t > 0 => format!("  {}% of {}", (done.min(t) * 100) / t, bytes(t)),
        (Unit::Items, Some(t)) => format!("  {done} of {t}"),
        _ => String::new(),
    };
    let time = format!("  {:.1} s", elapsed.as_secs_f64());
    let mut line = format!("{what}{far}");
    let room = width.saturating_sub(time.len());
    if line.chars().count() > room {
        line = line.chars().take(room).collect();
    }
    (line, time)
}

/// A size in round units: "27.3 MB".
#[allow(clippy::cast_precision_loss)]
fn bytes(n: u64) -> String {
    match n {
        0..1_000 => format!("{n} B"),
        1_000..1_000_000 => format!("{:.1} kB", n as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", n as f64 / 1e6),
        _ => format!("{:.2} GB", n as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_uses_round_units() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_000), "1.0 kB");
        assert_eq!(bytes(250_500), "250.5 kB");
        assert_eq!(bytes(1_000_000), "1.0 MB");
        assert_eq!(bytes(27_300_000), "27.3 MB");
        assert_eq!(bytes(1_000_000_000), "1.00 GB");
        assert_eq!(bytes(2_500_000_000), "2.50 GB");
    }

    #[test]
    fn render_formats_bytes_items_and_truncates_to_width() {
        let d = Duration::from_millis(1250);
        assert_eq!(render("decoding", 500_000, Some(2_000_000), Unit::Bytes, d, 80), ("decoding  25% of 2.0 MB".into(), "  1.2 s".into()));
        // Zero progress or zero/unknown total omits the percentage.
        assert_eq!(render("decoding", 0, Some(2_000_000), Unit::Bytes, d, 80), ("decoding".into(), "  1.2 s".into()));
        assert_eq!(render("decoding", 10, Some(0), Unit::Bytes, d, 80), ("decoding".into(), "  1.2 s".into()));
        assert_eq!(render("encoding", 10, None, Unit::Bytes, d, 80), ("encoding".into(), "  1.2 s".into()));
        // Progress past total clamps to 100%.
        assert_eq!(render("decoding", 3_000_000, Some(2_000_000), Unit::Bytes, d, 80), ("decoding  100% of 2.0 MB".into(), "  1.2 s".into()));
        // Items mode shows counts including 0.
        assert_eq!(render("decoding the list:", 0, Some(5), Unit::Items, d, 80), ("decoding the list:  0 of 5".into(), "  1.2 s".into()));
        assert_eq!(render("decoding the list:", 3, Some(5), Unit::Items, d, 80), ("decoding the list:  3 of 5".into(), "  1.2 s".into()));
        // Width truncation keeps char boundaries and never panics when narrower than time.
        let (line, time) = render("decoding café.bin", 50, Some(100), Unit::Bytes, d, 20);
        assert_eq!(line.chars().count() + time.len(), 20);
        assert_eq!(line, "decoding café");
        assert_eq!(render("decoding", 50, Some(100), Unit::Bytes, d, 3), (String::new(), "  1.2 s".into()));
    }
}
