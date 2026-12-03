//! The long-frame line: one line for a frame that was much longer than the ones around it, with
//! what the counters of the layer did during exactly that frame.
//!
//! Every other line of the log is an average over one or five seconds, so a single long frame
//! cannot be split into its parts there: a 100 ms frame in a second of 30 ms ones moves each
//! average by a few milliseconds and no part leads. This reads the same counters at every
//! present, keeps the previous reading, and prints the difference when the frame was long.
//!
//! On unless `VICTORY_LONG_FRAMES=0` (`toggled!`, read once). It is on by default because it is a
//! diagnostic whose use is to be in the next run's log without anyone asking for it (the plan
//! for the streaming stutter, section 4, asks for it always on); it changes no behaviour. Off,
//! [`LongFrames::present`] is one flag test. The counters it reads outside this module
//! (`crate::watch::REMAP`, `READ_WAITED`, `crate::loading::DSTORAGE_DONE`) are written whatever
//! the switch says: a few clock reads per mapping change and per finished request.
//!
//! Cost and threads: [`LongFrames::present`] and [`LongFrames::emptied`] run on the thread that
//! presents ([`super::Meter::frame`]), outside every submission. A present is some sixty relaxed
//! loads into two fixed arrays on the stack and a subtraction: no lock and no allocation unless a
//! line is written, at most [`MOST_LINES`] between two frame-rate lines. The counters are written
//! by other threads while a frame runs, so a part belongs to the frame by the time it is counted,
//! not by the frame it was caused by: work of the submitting thread that straddles a present is
//! split between two frames, and the card's idle time ([`super::CARD_CLOCK_US`]) is credited when
//! its stretch ends, so it can land a frame late.
//!
//! Two kinds of counter are read. Those the frame-rate lines empty (the submitting thread's
//! split, the card's clock, the settles, the queue's waits, the translating threads) count from
//! 0 after the frame-rate line that emptied them: [`LongFrames::emptied`] reads every counter
//! again once the lines have run, so the next difference starts from what is there then, whether
//! or not a given counter's line ran; a reading lower than the one before is a counter put back
//! to 0 in between. Those that only grow (the storage requests, the mapping changes, the
//! textures uploaded) are differences of two readings.

use std::fmt::Write;
use std::sync::atomic::Ordering::Relaxed;

use super::{
    AFTER_SEND, CARD_CLOCK_US, LATE_STATS, LATE_WAITED, SPLIT, WHY_CARD_DONE, WHY_FENCE, WHY_MOST, WHY_READ, WHY_RUN,
    WHY_STALE, WHY_SYNC, WHY_VALUE, WHY_WRITES,
};

/// A frame is long when it is over this many milliseconds ...
const OVER_MS: f64 = 50.0;
/// ... and over this many times the usual frame.
const LONG_TIMES: f64 = 1.5;
/// Presents before the usual frame is known well enough to judge by.
const WARM: u64 = 64;
/// The weight of a frame in the usual one is 1 over this.
const WEIGHT: f64 = 16.0;
/// Lines written between two frame-rate lines at most; the rest are counted and said in the next.
const MOST_LINES: u32 = 4;

// Places in [`Reading::emptied`]: the counters the frame-rate lines put back to 0.
/// [`SPLIT`], 16 places, nanoseconds.
const SPLIT_AT: usize = 0;
/// [`AFTER_SEND`], nanoseconds.
const AFTER_AT: usize = 16;
/// [`CARD_CLOCK_US`], 3 places, microseconds.
const CARD_AT: usize = 17;
/// [`LATE_WAITED`], 11 places by reason, microseconds.
const WAITED_AT: usize = 20;
/// [`LATE_STATS`] from 0 to 10: the settles, by reason from [`WHY_SYNC`].
const SETTLED_AT: usize = 31;
/// `crate::queue::behind_waits`, 4 places, microseconds.
const BEHIND_AT: usize = 42;
/// `crate::list::thin::translated_us`, microseconds.
const TRANSLATED_AT: usize = 46;
const EMPTIED: usize = 47;

// Places in [`Reading::growing`]: the counters that are never put back.
/// `crate::draw::HEAP_TEXTURES` and `HEAP_TEXTURE_BYTES`.
const HEAP_AT: usize = 0;
/// `crate::loading::DSTORAGE_DONE`, 3 places.
const DONE_AT: usize = 2;
/// `crate::watch::REMAP`, 3 places.
const REMAP_AT: usize = 5;
/// `crate::watch::READ_WAITED`, 4 places.
const READ_AT: usize = 8;
/// `super::FENCE_BY`, 2 places: the fence settles for a refused descriptor table and for a bake.
const FENCE_AT: usize = 12;
/// `crate::loading::DSTORAGE_NOTICED`, 2 places.
const NOTICED_AT: usize = 14;
const GROWING: usize = 16;

/// The parts of the submitting thread's work, as the frame-rate line adds them up: its place in
/// [`SPLIT`] and the name.
const PARTS: [(usize, &str); 11] = [
    (11, "waiting for the submission lock"),
    (12, "planning steps on the card"),
    (13, "waiting for flights"),
    (14, "the heaps' records and sweep"),
    (15, "waiting for the heaps' records"),
    (0, "asking the write watch"),
    (1, "bytes under flights' writes"),
    (2, "the lists' steps"),
    (3, "snapshots"),
    (4, "copies in the card's memory"),
    (5, "sending the lists"),
];

/// Why the submitting thread stood for the card: its place in [`LATE_WAITED`] and [`LATE_STATS`],
/// and the name.
const REASONS: [(usize, &str); 9] = [
    (WHY_SYNC, "a synchronous submission or present"),
    (WHY_CARD_DONE, "the card had run the flights"),
    (WHY_VALUE, "a memory value"),
    (WHY_STALE, "title memory changed under shader writes"),
    (WHY_READ, "title memory read"),
    (WHY_RUN, "a step of ours"),
    (WHY_MOST, "lists in the air"),
    (WHY_WRITES, "bottom-of-pipe writes"),
    (WHY_FENCE, "a blocking fence wait"),
];

/// Every counter the line reads, at one moment.
#[derive(Clone, Copy)]
struct Reading {
    emptied: [u64; EMPTIED],
    growing: [u64; GROWING],
}

/// What a counter that the frame-rate line empties did since `before`: `now` less `before`, or
/// all of `now` when the counter was put back to 0 in between (`now` is lower).
fn since_emptied(before: u64, now: u64) -> u64 {
    if now < before { now } else { now - before }
}

/// What a counter that only grows did since `before`.
fn since_growing(before: u64, now: u64) -> u64 {
    now.saturating_sub(before)
}

impl Reading {
    /// Loads every counter. Any thread; relaxed loads and nothing else.
    fn take() -> Self {
        let mut r = Reading { emptied: [0; EMPTIED], growing: [0; GROWING] };
        for (i, n) in SPLIT.iter().enumerate() {
            r.emptied[SPLIT_AT + i] = n.load(Relaxed);
        }
        r.emptied[AFTER_AT] = AFTER_SEND.load(Relaxed);
        for (i, n) in CARD_CLOCK_US.iter().enumerate() {
            r.emptied[CARD_AT + i] = n.load(Relaxed);
        }
        for (i, n) in LATE_WAITED.iter().enumerate() {
            r.emptied[WAITED_AT + i] = n.load(Relaxed);
        }
        for (i, n) in LATE_STATS.iter().take(WHY_FENCE + 1).enumerate() {
            r.emptied[SETTLED_AT + i] = n.load(Relaxed);
        }
        let behind = crate::queue::behind_waits();
        r.emptied[BEHIND_AT..BEHIND_AT + 4].copy_from_slice(&behind);
        r.emptied[TRANSLATED_AT] = crate::list::thin::translated_us();
        r.growing[HEAP_AT] = crate::draw::HEAP_TEXTURES.load(Relaxed);
        r.growing[HEAP_AT + 1] = crate::draw::HEAP_TEXTURE_BYTES.load(Relaxed);
        for (i, n) in crate::loading::DSTORAGE_DONE.iter().enumerate() {
            r.growing[DONE_AT + i] = n.load(Relaxed);
        }
        for (i, n) in crate::watch::REMAP.iter().enumerate() {
            r.growing[REMAP_AT + i] = n.load(Relaxed);
        }
        for (i, n) in crate::watch::READ_WAITED.iter().enumerate() {
            r.growing[READ_AT + i] = n.load(Relaxed);
        }
        for (i, n) in super::FENCE_BY.iter().enumerate() {
            r.growing[FENCE_AT + i] = n.load(Relaxed);
        }
        for (i, n) in crate::loading::DSTORAGE_NOTICED.iter().enumerate() {
            r.growing[NOTICED_AT + i] = n.load(Relaxed);
        }
        r
    }

    /// What every counter did between `before` and this reading.
    fn since(&self, before: &Reading) -> Reading {
        Reading {
            emptied: std::array::from_fn(|i| since_emptied(before.emptied[i], self.emptied[i])),
            growing: std::array::from_fn(|i| since_growing(before.growing[i], self.growing[i])),
        }
    }
}

/// The submitting thread's work in a frame from its [`PARTS`] (milliseconds, each by name) and
/// their sum. What it did after the sending is apart from them.
fn work_parts(d: &Reading) -> ([f64; PARTS.len()], f64) {
    let ms: [f64; PARTS.len()] = std::array::from_fn(|i| d.emptied[SPLIT_AT + PARTS[i].0] as f64 / 1e6);
    (ms, ms.iter().sum())
}

/// The line for a long frame of `ms` against the `usual` one, frame number `n` of the run, from
/// what the counters did in it (`d`), with `more` long frames since the last line that were not
/// written.
fn describe(n: u64, ms: f64, usual: f64, d: &Reading, more: u32) -> String {
    let e = &d.emptied;
    let g = &d.growing;
    let (parts, work) = work_parts(d);
    let mut s = String::with_capacity(768);
    let _ = write!(s, "long frame {n}: {ms:.1} ms against a usual {usual:.1}; the submitting thread worked {work:.1} ms");
    let named: Vec<String> = PARTS
        .iter()
        .zip(parts)
        .filter(|(_, v)| *v > 0.0)
        .map(|((_, name), v)| format!("{v:.1} {name}"))
        .collect();
    if !named.is_empty() {
        let _ = write!(s, " ({})", named.join(", "));
    }
    let _ = write!(s, " and {:.1} ms after the sending", e[AFTER_AT] as f64 / 1e6);
    let _ = write!(s, "; it stood waiting for the card {:.1} ms", e[CARD_AT + 2] as f64 / 1e3);
    let reasons: Vec<String> = REASONS
        .iter()
        .filter(|(why, _)| e[WAITED_AT + why] > 0 || e[SETTLED_AT + why] > 0)
        .map(|(why, name)| format!("{:.1} ms for {name} ({}x)", e[WAITED_AT + why] as f64 / 1e3, e[SETTLED_AT + why]))
        .collect();
    if !reasons.is_empty() {
        let _ = write!(s, " ({})", reasons.join(", "));
    }
    // of the fence settles, the ones the layer asked for itself (the rest are the title's)
    if g[FENCE_AT] > 0 || g[FENCE_AT + 1] > 0 {
        let _ = write!(
            s,
            "; of the fence settles {} for a refused descriptor table and {} before a bake",
            g[FENCE_AT],
            g[FENCE_AT + 1]
        );
    }
    let _ = write!(
        s,
        "; the card had nothing of ours queued {:.1} ms, {:.1} ms of that while the submitting thread worked; the line's thread \
         worked {:.1} ms and the title waited {:.1} ms at presents and {:.1} ms for room in the line; lists translated {:.1} ms",
        e[CARD_AT] as f64 / 1e3,
        e[CARD_AT + 1] as f64 / 1e3,
        e[BEHIND_AT] as f64 / 1e3,
        e[BEHIND_AT + 1] as f64 / 1e3,
        e[BEHIND_AT + 2] as f64 / 1e3,
        e[TRANSLATED_AT] as f64 / 1e3,
    );
    let _ = write!(
        s,
        "; textures picked by index uploaded {} ({:.1} MB); storage finished {} requests, {:.1} MB, {:.1} ms of its workers, and its notices were {} and took {:.1} ms of them; \
         title memory changed {} times, waiting {:.1} ms for the lock (readers in place and other changes) and holding \
         {:.1} ms; {} reads under the lock met a change and waited {:.1} ms, and {} reads in place retried after a change \
         and waited {:.1} ms",
        g[HEAP_AT],
        g[HEAP_AT + 1] as f64 / 1e6,
        g[DONE_AT],
        g[DONE_AT + 1] as f64 / 1e6,
        g[DONE_AT + 2] as f64 / 1e6,
        g[NOTICED_AT],
        g[NOTICED_AT + 1] as f64 / 1e6,
        g[REMAP_AT],
        g[REMAP_AT + 1] as f64 / 1e6,
        g[REMAP_AT + 2] as f64 / 1e6,
        g[READ_AT],
        g[READ_AT + 1] as f64 / 1e6,
        g[READ_AT + 2],
        g[READ_AT + 3] as f64 / 1e6,
    );
    crate::stream_pace::describe_frame(&mut s);
    if more > 0 {
        let _ = write!(s, "; {more} more long frames since the last of these lines were not written");
    }
    s
}

/// The meter's state for the long-frame line.
pub(super) struct LongFrames {
    on: bool,
    /// Frames judged so far.
    presents: u64,
    /// A running mean of the frame, in milliseconds.
    usual: f64,
    /// The counters at the last present.
    last: Reading,
    /// Lines written since the last frame-rate line, and long frames not written since the last
    /// line that was.
    written: u32,
    more: u32,
}

impl LongFrames {
    /// On unless `VICTORY_LONG_FRAMES=0`.
    pub(super) fn new() -> Self {
        let on = crate::toggled!("VICTORY_LONG_FRAMES");
        Self { on, presents: 0, usual: 0.0, last: Reading::take(), written: 0, more: 0 }
    }

    /// A frame of `ms` was presented: its counters are read, and a line is written when it was
    /// long. On the thread that presents, after the frame's length is known and before the
    /// frame-rate line empties anything.
    pub(super) fn present(&mut self, ms: f64) {
        if !self.on || !ms.is_finite() {
            return;
        }
        let now = Reading::take();
        let frame = now.since(&self.last);
        self.last = now;
        // (the usual frame before this one is counted in it)
        let usual = self.usual;
        if !self.judge(ms) {
            return;
        }
        if let Some(more) = self.admit() {
            tracing::info!(target: "victory_gpu::long_frame", "{}", describe(self.presents, ms, usual, &frame, more));
        }
    }

    /// The frame-rate line has put the counters it prints back to 0 (those whose line ran): the
    /// counters are read again, so the next present counts from what they are now, and a new
    /// window of lines begins.
    pub(super) fn emptied(&mut self) {
        if self.on {
            self.last = Reading::take();
        }
        self.written = 0;
    }

    /// Whether a frame of `ms` is long, and takes it into the usual frame. The usual frame is a
    /// running mean with a weight of 1 in [`WEIGHT`], each sample clamped to twice the mean so
    /// that one frame of a second moves it by a sixteenth at most; a view that settles at a
    /// longer frame becomes the usual one in a few dozen presents.
    fn judge(&mut self, ms: f64) -> bool {
        self.presents += 1;
        if self.presents == 1 {
            self.usual = ms;
            return false;
        }
        let long = self.presents > WARM && ms > OVER_MS && ms > LONG_TIMES * self.usual;
        self.usual += (ms.min(2.0 * self.usual) - self.usual) / WEIGHT;
        long
    }

    /// Whether a line may be written for a long frame now: the long frames not written since the
    /// last one, when it may, else `None` and the frame is counted.
    fn admit(&mut self) -> Option<u32> {
        if self.written >= MOST_LINES {
            self.more += 1;
            return None;
        }
        self.written += 1;
        Some(std::mem::take(&mut self.more))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter() -> LongFrames {
        LongFrames { on: true, presents: 0, usual: 0.0, last: Reading::take(), written: 0, more: 0 }
    }

    #[test]
    fn a_counter_the_line_empties_counts_from_zero() {
        // lower than before: it was emptied in between
        assert_eq!(since_emptied(900, 120), 120);
        // not emptied: the difference
        assert_eq!(since_emptied(100, 700), 600);
    }

    #[test]
    fn a_counter_that_grows_is_a_difference_and_never_negative() {
        assert_eq!(since_growing(5, 9), 4);
        assert_eq!(since_growing(9, 5), 0);
    }

    #[test]
    fn readings_are_taken_apart_by_kind() {
        let mut before = Reading { emptied: [0; EMPTIED], growing: [0; GROWING] };
        let mut now = before;
        before.emptied[SPLIT_AT] = 900;
        now.emptied[SPLIT_AT] = 120;
        before.growing[DONE_AT] = 5;
        now.growing[DONE_AT] = 9;
        let d = now.since(&before);
        assert_eq!(d.emptied[SPLIT_AT], 120);
        assert_eq!(d.growing[DONE_AT], 4);
    }

    #[test]
    fn no_line_is_long_before_the_usual_frame_is_known() {
        let mut m = meter();
        for _ in 0..WARM {
            assert!(!m.judge(33.0));
        }
        // 49 ms is under the 50 ms line; 60 is over it and over 1.5 times 33
        assert!(!m.judge(49.0));
        let mut m = meter();
        for _ in 0..WARM {
            m.judge(33.0);
        }
        assert!(m.judge(60.0));
        // a young meter says nothing, whatever the frame
        let mut young = meter();
        assert!(!young.judge(33.0));
        assert!(!young.judge(500.0));
    }

    #[test]
    fn a_view_that_settles_long_stops_being_long() {
        let mut m = meter();
        for _ in 0..WARM {
            m.judge(33.0);
        }
        for _ in 0..400 {
            m.judge(55.0);
        }
        assert!((m.usual - 55.0).abs() < 0.5);
        assert!(!m.judge(60.0));
    }

    #[test]
    fn one_very_long_frame_moves_the_usual_by_the_clamp_at_most() {
        let mut m = meter();
        for _ in 0..WARM {
            m.judge(33.0);
        }
        let usual = m.usual;
        m.judge(3000.0);
        assert!(m.usual - usual <= usual / WEIGHT + 1e-9);
        assert!(m.usual > usual);
    }

    #[test]
    fn at_most_four_lines_between_frame_rate_lines_and_the_rest_counted() {
        let mut m = meter();
        let written = (0..6).filter(|_| m.admit().is_some()).count();
        assert_eq!(written, 4);
        m.emptied();
        assert_eq!(m.admit(), Some(2));
        assert_eq!(m.admit(), Some(0));
    }

    #[test]
    fn the_parts_printed_add_up_to_the_work_printed() {
        let mut d = Reading { emptied: [0; EMPTIED], growing: [0; GROWING] };
        for (i, (place, _)) in PARTS.iter().enumerate() {
            d.emptied[SPLIT_AT + place] = (i as u64 + 1) * 1_000_000;
        }
        // places of SPLIT that the frame-rate line does not count as work stay out
        d.emptied[SPLIT_AT + 6] = 9_000_000_000;
        let (parts, work) = work_parts(&d);
        assert_eq!(parts.iter().sum::<f64>(), work);
        assert_eq!(work, (1..=PARTS.len() as u64).sum::<u64>() as f64);
        let line = describe(100, 80.0, 30.0, &d, 2);
        assert!(line.contains(&format!("worked {work:.1} ms")));
        assert!(line.contains("2 more long frames"));
    }

    #[test]
    fn the_fence_callers_and_the_notices_are_said() {
        let mut d = Reading { emptied: [0; EMPTIED], growing: [0; GROWING] };
        d.emptied[SPLIT_AT + 2] = 4_000_000;
        // none: no clause for the callers
        assert!(!describe(1, 80.0, 30.0, &d, 0).contains("fence settles"));
        d.growing[FENCE_AT] = 3;
        d.growing[FENCE_AT + 1] = 1;
        d.growing[NOTICED_AT] = 7;
        d.growing[NOTICED_AT + 1] = 14_000_000;
        let line = describe(1, 80.0, 30.0, &d, 0);
        assert!(line.contains("of the fence settles 3 for a refused descriptor table and 1 before a bake"), "{line}");
        assert!(line.contains("its notices were 7 and took 14.0 ms of them"), "{line}");
        // the parts still add up to the work
        let (parts, work) = work_parts(&d);
        assert_eq!(parts.iter().sum::<f64>(), work);
        assert!(line.contains(&format!("worked {work:.1} ms")));
    }
}
