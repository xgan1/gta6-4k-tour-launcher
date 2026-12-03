//! Frame pacing: the title sets a frame interval and waits for each frame
//! to begin. Ours is a clock started by the first interval set, ticking
//! once per interval; the token is the frame number. Each event kind
//! (origin, vblank, flip) happens once per tick, so two waits for the same
//! kind never end on the same tick: the title polls the origin
//! with "token on time-out" (starting its next frame at once) and is paced
//! by a blocking wait for the flip before each present.
//!
//! shortcut: event offsets are ignored (every event is at the tick); tie
//! the clock to presentation if a title paces by them.
//!
//! `VICTORY_FRAME_INTERVAL_MS=<ms>` ticks at that interval whatever the
//! title sets (16.667: 60 a second; 0: no wait at all, every wait ends at
//! once); unset, the title's interval as before. The loader gives the title
//! the matching frame rate too (`victory_loader::frame_rate`), as the title
//! would otherwise keep to its 30 with a limiter of its own.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::object::{HRESULT, S_FALSE, S_OK, This};

/// What a wait returns when its time is up first.
const TIMEOUT: HRESULT = S_FALSE;
/// The frame-origin event: the one that starts frames and makes tokens.
const ORIGIN: u32 = 0;
/// Make the frame's token even if the wait times out (the title starts the
/// frame early).
const TOKEN_ON_TIMEOUT: u32 = 2;
const SIXTIETH: Duration = Duration::from_micros(16_667);

static TITLE_RATE_PATCH_FAILED: AtomicBool = AtomicBool::new(false);

/// Leave the coupled millisecond override off when the loader could not
/// patch all of the title's rate and simulation settings.
pub fn decline_coupled_interval() {
    TITLE_RATE_PATCH_FAILED.store(true, Ordering::Relaxed);
}

/// `VICTORY_FRAME_INTERVAL_MS`: the interval asked for in place of the
/// title's (zero: no wait). Read once.
fn asked() -> Option<Duration> {
    if TITLE_RATE_PATCH_FAILED.load(Ordering::Relaxed) {
        return None;
    }
    static ASKED: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| {
        let spec = std::env::var("VICTORY_FRAME_INTERVAL_MS").ok()?;
        let ms = parse_ms(&spec);
        match ms {
            Some(d) => tracing::info!(interval = ?d, "frame interval of ours in place of the title's (VICTORY_FRAME_INTERVAL_MS)"),
            None => tracing::warn!(spec, "VICTORY_FRAME_INTERVAL_MS: expected milliseconds from 0 to 1000; the title's interval kept"),
        }
        ms
    })
}

/// `16.667` → 16,667 us; 0 → zero; negative, more than a second or not a
/// number → `None`.
fn parse_ms(spec: &str) -> Option<Duration> {
    let ms = spec.trim().parse::<f64>().ok().filter(|ms| ms.is_finite() && (0.0..=1000.0).contains(ms))?;
    Some(Duration::from_nanos((ms * 1e6).round() as u64))
}

struct Clock {
    start: Instant,
    interval: Duration,
    /// The tick number at `start` (ticks go on across interval changes).
    first: u64,
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);
static FRAME: AtomicU64 = AtomicU64::new(0);

fn clock() -> std::sync::MutexGuard<'static, Option<Clock>> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// `VICTORY_FRAME_INTERVAL_US=<n>`: frames begin every `n` microseconds
/// whatever interval the title sets (16667: 60 a second, 8333: 120, 1000:
/// as fast as frames are made). The title sets 33,333 us (30 a second)
/// against the 60 Hz mode it is offered; it times its own frames with the
/// performance counter, so a shorter interval is a higher frame rate, not a
/// faster game. Values outside 1,000..=1,000,000 are ignored.
fn interval_override() -> Option<Duration> {
    static OVERRIDE: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        let us = std::env::var("VICTORY_FRAME_INTERVAL_US").ok()?.trim().parse::<u64>().ok()?;
        let interval = (1_000..=1_000_000).contains(&us).then(|| Duration::from_micros(us));
        match interval {
            Some(interval) => tracing::info!(?interval, "VICTORY_FRAME_INTERVAL_US: frame interval overridden"),
            None => tracing::warn!(us, "VICTORY_FRAME_INTERVAL_US outside 1000..=1000000: ignored"),
        }
        interval
    })
}

/// Device method: a frame every `length` microseconds. The period is how
/// many intervals a frame may take to reach the display (pipeline depth),
/// not part of the rate.
pub(crate) extern "system" fn set_interval(
    _: This,
    _output: This,
    length: u32,
    period: u32,
    flags: u32,
) -> HRESULT {
    let asked_by_title = match length {
        0 => SIXTIETH,
        us => Duration::from_micros(u64::from(us)),
    };
    // VICTORY_FRAME_INTERVAL_MS first, then VICTORY_FRAME_INTERVAL_US.
    // The loader patches the title's own rate to the same interval, so its
    // limiter does not keep a 33.3 ms tick under a 1 ms clock.
    let interval = asked().or_else(interval_override).unwrap_or(asked_by_title);
    tracing::info!(?interval, title = ?asked_by_title, period, flags, "frame interval");
    // A new interval starts from now, after the last tick handed out.
    let first = LAST
        .iter()
        .map(|t| t.load(Ordering::Relaxed))
        .max()
        .unwrap_or(0);
    *clock() = Some(Clock {
        start: Instant::now(),
        interval,
        first,
    });
    S_OK
}

/// Device method: events are scheduled at every tick.
pub(crate) extern "system" fn schedule(
    _: This,
    _kind: u32,
    _offset: u32,
    _list: *const u8,
    _flags: u32,
) -> HRESULT {
    S_OK
}

/// Frames begun so far (frame waits that ended).
pub(crate) fn current() -> u64 {
    FRAME.load(Ordering::Relaxed)
}

/// For tests of what is done once a frame.
#[cfg(test)]
pub(crate) fn test_advance() {
    FRAME.fetch_add(1, Ordering::Relaxed);
}

/// Per event kind (origin, vblank, flip and later kinds): the last tick a
/// wait for it ended on.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn last(kind: u32) -> &'static AtomicU64 {
    &LAST[(kind as usize).min(LAST.len() - 1)]
}

/// The next tick after now and after the last one a wait for `kind` ended
/// on (an event happens once per tick: a wait woken a little early must not
/// let the next one end on the same tick), and how long until it.
fn next_tick(kind: u32) -> (u64, Duration) {
    let mut clock = clock();
    let c = clock.get_or_insert_with(|| Clock {
        start: Instant::now(),
        interval: asked().or_else(interval_override).unwrap_or(SIXTIETH),
        first: 0,
    });
    if c.interval.is_zero() {
        // No wait: every wait ends at once, on a tick of its own.
        let tick = last(kind).load(Ordering::Relaxed) + 1;
        return (tick, Duration::ZERO);
    }
    let elapsed = c.start.elapsed().as_nanos();
    let interval = c.interval.as_nanos().max(1);
    let tick =
        (c.first + (elapsed / interval + 1) as u64).max(last(kind).load(Ordering::Relaxed) + 1);
    let at = u128::from(tick - c.first) * interval;
    (
        tick,
        Duration::from_nanos(at.saturating_sub(elapsed) as u64),
    )
}

/// Device method: blocks until the next tick (or the time-out); an origin
/// wait then hands out the new frame's token. Other events keep the token
/// the title passes. Ticks are absolute (start plus whole intervals), so
/// lateness never accumulates.
pub(crate) extern "system" fn wait(
    _: This,
    kind: u32,
    timeout_ms: u32,
    _list: *const u8,
    flags: u32,
    token: *mut u64,
) -> HRESULT {
    // The meter's split of the title's thread: the call is timed with its sleeps (and Reflex's, in `frame_begins`) taken off.
    #[cfg(windows)]
    let _fb = crate::frame_bound::call(crate::frame_bound::Call::Clock);
    let origin = kind == ORIGIN;
    // The pace that follows the frames ([`follow`]): an interval it decided on goes into the
    // clock here, before the tick is looked up.
    let paced = !origin && follow::on();
    if paced {
        follow::apply();
    }
    let (mut tick, mut wait) = next_tick(kind);
    let limit = Duration::from_millis(u64::from(timeout_ms));
    // A blocking wait for an event that has happened since the last wait
    // for it ended (a frame took longer than a tick) ends at once, on the
    // tick that passed: sleeping on to the next one cost 17 ms of every
    // 730 ms frame (run 58: "2.0 frame waits sleeping 16.8 ms"). Polls (a
    // time-out shorter than a tick) answer as before.
    // `VICTORY_LATE_WAITS=1` sleeps to the next tick, as before.
    static SLEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*SLEEP.get_or_init(|| std::env::var_os("VICTORY_LATE_WAITS").is_some_and(|v| v == "1"))
        && limit >= wait
        && tick > last(kind).load(Ordering::Relaxed) + 1
    {
        tick -= 1;
        wait = Duration::ZERO;
    }
    let _called = crate::timeline::span("the title's frame wait");
    #[cfg(windows)]
    let sleeping = crate::frame_bound::wait(crate::frame_bound::Wait::ClockSleep);
    let hr = if wait > limit {
        std::thread::sleep(limit);
        TIMEOUT
    } else {
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        last(kind).fetch_max(tick, Ordering::Relaxed);
        if paced {
            follow::released();
        }
        S_OK
    };
    #[cfg(windows)]
    drop(sleeping);
    #[cfg(all(windows, feature = "diagnostics"))]
    {
        use crate::copystat::{C, add};
        add(C::PaceWaits, 1);
        add(C::PaceUs, wait.min(limit).as_micros() as u64);
    }
    pace::waited(kind, timeout_ms, flags, hr, wait.min(limit));
    // A frame begun on a time-out takes no tick: its flip still does.
    if origin && (hr == S_OK || flags & TOKEN_ON_TIMEOUT != 0) {
        // Tokens count frames (consecutive), not ticks.
        let frame = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        // `VICTORY_REFLEX`: the frame's Reflex index is settled here
        // (nothing without the switch). This wait is the title's own start
        // of a frame, once per frame (only a wait that makes a token gets
        // here, not a poll that timed out without one, nor a wait for the
        // vertical blank or the flip), and the token it makes is the
        // frame's name: the title hands it back with the frame's
        // submissions and its present.
        //
        // The Reflex sleep is usually not here. The runs with it here
        // showed the title reading its pad after this frame's first
        // submission, nearly every frame in the world: what the frame
        // submits right after this wait is a simulation made before it,
        // the reading is a later frame's input, and the sleep here held
        // back a finished frame instead of delaying that input. So the sleep
        // and the simulation's start are made at the reading that opens a
        // simulation (`streamline::input_sampling`), and this frame takes
        // that simulation. Only for a frame with no simulation to take,
        // while the title reads input on few of its frames or none (loads,
        // cutscenes, menus that read now and then), is the sleep still
        // made here, after our own clock's wait (above), on the title's
        // thread with no lock of ours held.
        #[cfg(windows)]
        crate::streamline::frame_begins(frame);
        pace::begun();
        if !token.is_null() {
            // SAFETY: checked non-null; the title passes its token.
            unsafe { token.write(frame) };
        }
    }
    #[cfg(feature = "diagnostics")]
    tracing::debug!(
        kind,
        timeout_ms,
        flags,
        hr,
        tick,
        wait_us = wait.as_micros() as u64,
        frame = current(),
        "frame wait"
    );
    hr
}

/// A frame rate that follows what the scene holds (`VICTORY_PACE=1`, `play --smooth`; off
/// unless set).
///
/// The clock ticks at the interval asked for, 60 a second in an uncapped run. Frames that take
/// longer than a tick go on the moment they are ready, so a scene that makes 31 a second is
/// shown as it comes: one frame to the next differed by 5.7 to 7.2 ms on average in the
/// prologue's cell on an RTX 3090 Ti, with frames over 50 ms behind every swing of the camera.
/// At a fixed 28 a second (`--fps 28`) the same walk differed by 3.0 ms and had half the frames
/// over 50 ms: most frames were ready before their tick and waited for it. But 28 is that
/// room's number: at the cell's window the scene holds 33, in the first house 26.
///
/// So a whole rate is held and stepped by how the frames keep it. A frame is late when it
/// took 6 % longer than the interval held. Every sixty frames:
///
/// - at the clock's own rate, six in ten late: the highest whole rate that leaves a tenth of
///   room over what they took (their median);
/// - holding a rate, six in ten late: two rates down, or to what they took if that is lower;
///   three in ten late: one rate down;
/// - fewer than one in twelve late, twice in a row: one rate up; then two, then four at a time
///   while the frames go on keeping them (a scene's load leaves the rate far under what the
///   scene then holds: one rate at a time took three minutes from 18 to 31). A rate that was
///   late at once is not tried again for half a minute, twice as long each time it fails (four
///   minutes at most), and the steps are single again.
///
/// The title is told each rate, as `--fps` tells it: it keeps its frame time in its own data
/// (found by the loader, title build 1.0.2.1 only) and its limiter then paces the frames where
/// they begin, which is what makes lateness say something: with the clock alone held to
/// 35.7 ms and the title left at 60 the walk differed by 4.4 ms, with the title told too by
/// 3.7 (a diagnostics build).
///
/// Three earlier forms did not hold. One changed the interval every twelve frames by how many
/// frames were late and how long the others had waited, the title left at 60: it swung between
/// 16.7 and 37 ms (frames reach the wait in pairs then, and a full pipeline hides what it could
/// do). One measured the scene for sixteen frames at the clock's own interval twice a minute:
/// the title is slow to speed up again, each measurement found little more than the rate held
/// before it, and the cell that holds 31 a second ran at 19 to 26. One made the rate of the
/// time the layer's side works on a frame: held, that work is a fifth less than the frame
/// needs (another limit, the title's own threads, is as near), so it asked for 34 to 37 a
/// second, was late, fell back, and changed rate 67 times in four minutes (28.8 a second,
/// 4.9 ms from one frame to the next, as many frames over 50 ms as uncapped).
///
/// It never goes over the rate asked for (`--fps`, or the 60 of an uncapped run), so a cap
/// still holds and a light scene runs at the clock's own rate. A change moves the clock's ticks
/// to begin at the last frame's, so no frame waits longer for it. Frames of a quarter second
/// and more (a loading screen, a pause) are not counted.
///
/// (From VIctory-Neo dff99e9, item 20 of its docs/neo-changes.md; the text above is its own.)
/// Why it is in the low-frame build, and what differs here:
///
/// - The driving it is for. A player's session on an RTX 5090 at native 4K (2 December, this
///   build with its headroom): ninety seconds on the road at 18.7 frames a second, the card
///   61 % busy, and presents 17, 86, 22, 101, 21, 87, 23, 86, 20, 119, 20 and 106 ms apart;
///   77 frames over 100 ms, 68 of them neither the census nor the sweep. A long frame carries
///   two frames' work (its lists translated for 439 ms where 202 is usual, the submitting
///   thread at it for 76 ms where 46 is) and the short one next to none: Neo's item 18, at
///   half the rate. The title is told 1,000 a second by the launcher's no-cap default and
///   cannot hold it.
/// - The clock's own rate is that 1,000 where Neo's is 60, so the first rate is always found
///   from frames that are all late, and a light scene is not held under any rate it keeps.
/// - What the frames took is [`typical`], the median of each two frames' mean, where Neo
///   takes the median: frames in pairs have none worth the name.
/// - [`run`]: twelve frames in a row all light (a loading screen's few draws) or all heavy
///   for the rate held change it at once. The steps wait sixty frames, which is four seconds
///   of pairs at 17 a second when a street fills, and they go up one, two and four rates at a
///   time, which holds a loading screen at the street's rate for minutes.
///
/// `VICTORY_PACE=pairs` holds a rate only where the host's presents come in pairs, and lets
/// it go where the card is the limit. The same player, the night of 2 to 3 December, one
/// session for each setting:
///
/// - On the beach the card is the limit (34 to 37 ms of it in a frame of 37, nine tenths
///   busy and more). Without the pace that was 26.2 to 27.4 frames a second, 2 to 6 in a
///   hundred neighbours a pair and 7 to 14 ms from one frame to the next. With
///   `VICTORY_PACE=1`, 20.6 to 24.3 a second, and the rate went 23, 24, 26, 25, 20, 21, 23,
///   27, 26, 25, 23, 22 in a minute, up to 68 of 109 frames late: a rate has to leave the
///   card room, and what the card has left over moves. The player called it the stutter come
///   back. Frames that wait for the card are not in pairs, so nothing is held there.
/// - On the road, without the pace: 18.3 to 20.6 a second, 26 to 57 in a hundred neighbours
///   a pair, 27 to 50 ms from one frame to the next, the card 61 to 68 in a hundred busy.
///   With it, 15 to 17.5 a second and 3 to 12 ms in the ten-second stretches where the rate
///   fitted, which was half of them.
///
/// The pairs are made on our side. Where the title waits for its flip a road's frames are
/// even (none of sixty neighbours a pair at any decision of a night drive, 3 December),
/// while the host's presents of the same frames were pairs for 37 to 61 in a hundred: the
/// line that prepares the submissions is nearly as busy as the title is fast, and what has
/// waited in it goes out back to back. A rate held gives the line room: 24 a second kept
/// with none of 113 frames late where 23 a second came in pairs.
///
/// So a decision at the clock's own rate looks at the host's last sixty presents
/// ([`presented`]): under [`HOLD_UNDER`] a second by [`typical`] and [`PAIRED`] of their
/// neighbours a pair, two decisions in a row, and a rate is held as a first rate is found.
/// Twelve heavy frames do not hold one (every frame is heavy for a clock of a millisecond).
/// A rate held is let go:
///
/// - when the card is the limit: [`LET_GO_BUSY`] of its time busy by the last frame-rate
///   line ([`card_busy`]), two decisions in a row. Held, the beach had the card 74 to 79 in
///   a hundred busy and the road 59. If pairs are back within half a minute it was no
///   limit, and the card is not asked again for a minute, then twice as long each time
///   (eight minutes at most);
/// - by a step up from [`HOLD_UNDER`], where the steps up end: a scene that keeps 30 evenly
///   is a light one, and 30 is the rate the title is made for.
///
/// A first form let a rate go at 24 a second. A night drive's first street keeps 24 held
/// and makes 23 in pairs let go, so it was held and let go every half minute.
///
/// Two more things from that road, for both settings:
///
/// - Into the traffic the rate went 21, 19, 18, 16, 15 in twenty seconds, some 45 in a
///   hundred late each time: three in ten late is one rate down, and only six in ten went to
///   what the frames took. Late frames that are behind the rate as well (their mean, less
///   the slowest tenth, over the interval by a thirtieth) now go to that mean with a
///   fiftieth of room: 21 held and 57 ms made is 17, and 17 held and 63 made is 15.
/// - A step up that failed cost its sixty frames, four seconds of pairs at 16 a second (16 to
///   18 with 10 of 77 late, then 38 of 72). Half of the first [`TRIAL`] frames late takes
///   the step back at once, and the rate waits as one that was late at a decision does.
mod follow {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// Frames between decisions.
    const EVERY: usize = 60;
    /// The lowest rate it goes to, frames a second.
    const SLOWEST: u32 = 10;
    /// Decisions in a row with hardly a late frame before a higher rate is tried, and the
    /// most rates gone up at once.
    const CALM: u32 = 2;
    const STRIDE: u32 = 4;
    /// Frames in a row, all light or all heavy for the rate held, that change it at once.
    const RUN: usize = 12;
    /// Draws under which a frame is light: a loading screen's or a menu's. Those record 1 to
    /// 50 draws a frame and the world 2,600 to 9,000 and more (the player's session of
    /// 2 December, every frame-rate line of it).
    const LIGHT_DRAWS: u32 = 200;
    /// `VICTORY_PACE=pairs`: the rate under which presents in pairs are held and at which a
    /// hold's steps up end, the share of neighbouring presents that are a pair from which they
    /// are held, and the decisions in a row that have to find them so (or the card busy).
    const HOLD_UNDER: u32 = 30;
    const PAIRED: f64 = 0.15;
    const TWICE: u32 = 2;
    /// The share of its time the card is busy from which it is the limit of a rate held.
    const LET_GO_BUSY: f32 = 0.72;
    /// Seconds within which pairs after the card let a rate go say that it was no limit, and
    /// the first and the longest time the card is not asked again.
    const SOON: u64 = 30;
    const BAR: (u64, u64) = (60, 480);
    /// Frames after a step up of which half late take the step back.
    const TRIAL: usize = 16;

    /// Where the title keeps its frame time in microseconds (0: not known).
    static TITLE_FRAME_US: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn title_at(address: usize) {
        TITLE_FRAME_US.store(address, Ordering::Relaxed);
    }

    /// The frame time the title makes of the rate of an interval of `ms`, microseconds: a
    /// single-precision division, truncated, and 1,000 for a thousand a second and more (its
    /// "no limit", what it holds when the launcher asks for no cap).
    pub(super) fn title_us(ms: f64) -> u32 {
        let rate = (1000.0 / ms).round();
        if rate >= 1000.0 {
            return 1000;
        }
        (1_000_000.0_f32 / rate.max(1.0) as f32) as u32
    }

    /// Tells the title the rate of an interval of `ms`.
    fn tell_title(ms: f64) {
        let at = TITLE_FRAME_US.load(Ordering::Relaxed);
        if at != 0 && ms > 0.0 {
            // SAFETY: the loader found the title's frame time there (its build was checked by
            // the code that reads it); a word of title data, read by the title once a frame.
            unsafe { (at as *mut u32).write_volatile(title_us(ms)) };
        }
    }

    /// What the switch asks for: nothing, a rate held wherever frames are late for the
    /// clock's own, or one held only where they come slowly and in pairs.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum Asked {
        Off,
        Always,
        Pairs,
    }

    pub(super) fn asked_of(value: Option<&str>) -> Asked {
        match value.map(str::trim) {
            None | Some("" | "0") => Asked::Off,
            Some("pairs") => Asked::Pairs,
            Some(_) => Asked::Always,
        }
    }

    fn asked() -> Asked {
        static ASKED: std::sync::OnceLock<Asked> = std::sync::OnceLock::new();
        *ASKED.get_or_init(|| asked_of(std::env::var("VICTORY_PACE").ok().as_deref()))
    }

    struct Follow {
        /// The clock's own interval (what was asked for, or the title's), ms; ours now; and one
        /// decided on that is not in the clock yet.
        floor: f64,
        now: f64,
        next: Option<f64>,
        /// When the last wait ended.
        released: Option<Instant>,
        /// The frames since the last decision: ms from one wait's end to the next.
        took: [f32; EVERY],
        seen: usize,
        /// The last frames, newest at `recent_at - 1`: what each took, ms, and the draws
        /// recorded in it; how many in a row were light, and heavy; and the draws recorded
        /// since the start when the last wait ended.
        recent: [(f32, u32); RUN],
        recent_at: usize,
        light: usize,
        heavy: usize,
        drawn: u64,
        /// Decisions in a row with hardly a late frame; the rates the next step up takes; the
        /// decisions since the rate last went up (`u32::MAX`: it did not); and the rate not to
        /// try before a time, with the wait that put it there in seconds.
        calm: u32,
        stride: u32,
        since_rise: u32,
        avoid: Option<(u32, Instant, u64)>,
        /// The rate a step up left, until [`TRIAL`] frames have kept the new one.
        before_rise: Option<u32>,
        /// `VICTORY_PACE=pairs`: decisions in a row that found slow frames in pairs at the
        /// clock's own rate.
        found: u32,
        /// For the line every five seconds: frames, of them late; and the rates stepped down
        /// and up since the start.
        since: Option<Instant>,
        frames: u32,
        late: u32,
        downs: u32,
        ups: u32,
        /// Of those, the changes made at once by a run of frames.
        at_once: u32,
        /// The share of the last decision's neighbouring frames that were a pair; and the
        /// rates held from the clock's own and let go to it since the start.
        pairs: f32,
        holds: u32,
        let_gos: u32,
        /// The same share of the host's last sixty presents, and what those took, ms.
        pairs_shown: f32,
        usual_shown: f32,
        /// `VICTORY_PACE=pairs`, the card as the limit of a rate held: decisions in a row that
        /// found it busy; when it last let a rate go; until when it is not asked, and the
        /// seconds that took; and the rates it let go since the start.
        card: u32,
        card_let_go: Option<Instant>,
        card_bar: Option<Instant>,
        card_wait: u64,
        let_gos_card: u32,
        /// `VICTORY_PACE=pairs`: the rate found when the one held now was first held, and the
        /// rates let go for having sunk a fifth under theirs.
        first: u32,
        let_gos_fell: u32,
    }

    static FOLLOW: Mutex<Follow> = Mutex::new(Follow {
        floor: 0.0,
        now: 0.0,
        next: None,
        released: None,
        took: [0.0; EVERY],
        seen: 0,
        recent: [(0.0, 0); RUN],
        recent_at: 0,
        light: 0,
        heavy: 0,
        drawn: 0,
        calm: 0,
        stride: 1,
        since_rise: u32::MAX,
        avoid: None,
        before_rise: None,
        found: 0,
        since: None,
        frames: 0,
        late: 0,
        downs: 0,
        ups: 0,
        at_once: 0,
        pairs: 0.0,
        holds: 0,
        let_gos: 0,
        pairs_shown: 0.0,
        usual_shown: 0.0,
        card: 0,
        card_let_go: None,
        card_bar: None,
        card_wait: 0,
        let_gos_card: 0,
        first: 0,
        let_gos_fell: 0,
    });

    fn lock() -> std::sync::MutexGuard<'static, Follow> {
        FOLLOW.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The times between the host's last presents, ms (the next one goes to `at`), and how
    /// many there have been.
    struct Shown {
        apart: [f32; EVERY],
        at: usize,
        seen: u64,
    }

    static SHOWN: Mutex<Shown> = Mutex::new(Shown { apart: [0.0; EVERY], at: 0, seen: 0 });

    /// The host presented a frame, `ms` after the one before it (the thread that submits).
    pub(super) fn shown(ms: f32) {
        if !on() {
            return;
        }
        let mut s = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        let at = s.at % EVERY;
        s.apart[at] = ms;
        s.at = at + 1;
        s.seen += 1;
    }

    /// The times between the host's last sixty presents, oldest first, once there are sixty.
    fn shown_last() -> Option<[f32; EVERY]> {
        let s = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        (s.seen >= EVERY as u64).then(|| std::array::from_fn(|i| s.apart[(s.at + i) % EVERY]))
    }

    pub(super) fn on() -> bool {
        asked() != Asked::Off
    }

    /// Whether a frame that took `took` ms was late for an interval of `interval`.
    fn is_late(took: f64, interval: f64) -> bool {
        took > interval * 1.06
    }

    /// What frames took, ms: the median of each two frames' mean. Frames that come in pairs, one
    /// short and one long, have a median that is one of the two by a frame's chance (20 or 90 ms
    /// of 20, 90, 20, 90: 50 or 11 a second), and their mean follows one long stall; the pairs'
    /// means are 55 each, and one stall is one pair of thirty.
    pub(super) fn typical(took: &[f32]) -> f64 {
        let mut pairs: Vec<f32> = took.chunks_exact(2).map(|p| (p[0] + p[1]) / 2.0).collect();
        if pairs.is_empty() {
            return took.first().map_or(0.0, |t| f64::from(*t));
        }
        pairs.sort_by(f32::total_cmp);
        f64::from(pairs[pairs.len() / 2])
    }

    /// The share of neighbouring frames that are a pair: one took under 0.6 of what frames
    /// take (`usual`, ms) and the other over 1.4 of it. All of 20, 90, 20, 90; none of frames
    /// that wait for the card, which differ by a quarter.
    pub(super) fn paired(took: &[f32], usual: f64) -> f64 {
        if took.len() < 2 {
            return 0.0;
        }
        let (short, long) = (usual * 0.6, usual * 1.4);
        let pairs = took
            .windows(2)
            .filter(|w| {
                let (a, b) = (f64::from(w[0]), f64::from(w[1]));
                (a < short && b > long) || (b < short && a > long)
            })
            .count();
        pairs as f64 / (took.len() - 1) as f64
    }

    /// What frames took on average, ms, the slowest tenth of them left out: what a rate held
    /// made, whatever a stall or two took.
    pub(super) fn mean_of_most(took: &[f32]) -> f64 {
        let mut sorted = took.to_vec();
        sorted.sort_by(f32::total_cmp);
        sorted.truncate((took.len() - took.len() / 10).max(1).min(took.len()));
        if sorted.is_empty() {
            return 0.0;
        }
        sorted.iter().map(|t| f64::from(*t)).sum::<f64>() / sorted.len() as f64
    }

    /// `VICTORY_PACE=pairs`: whether frames at the clock's own rate are ones to hold a rate
    /// for. `usual`: what they take, ms; `paired`: [`paired`] of them.
    pub(super) fn asks_for_hold(usual: f64, paired: f64) -> bool {
        usual * f64::from(HOLD_UNDER) > 1000.0 && paired >= PAIRED
    }

    /// `VICTORY_PACE=pairs`: what a decision on a rate held comes to (`next`: [`decide`]'s).
    /// A step up stops at [`HOLD_UNDER`], and one from there is the clock's own rate.
    pub(super) fn let_go(held: u32, next: Option<u32>) -> Option<u32> {
        match next {
            Some(n) if n > held && held >= HOLD_UNDER => None,
            Some(n) if n > held => Some(n.min(HOLD_UNDER)),
            other => other,
        }
    }

    /// The share of its time the card was busy, by the host's last frame-rate line (bits of an
    /// `f32`; nothing yet: 0).
    static CARD_BUSY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    pub(super) fn busy(share: f32) {
        CARD_BUSY.store(share.to_bits(), Ordering::Relaxed);
    }

    /// `VICTORY_PACE=pairs`: the time the card is not asked after it let a rate go and pairs
    /// were back (`before`: the time before, seconds, 0 for none).
    pub(super) fn bar(before: u64) -> u64 {
        (before * 2).clamp(BAR.0, BAR.1)
    }

    /// `VICTORY_PACE=pairs`: whether `next` has sunk a fifth under `first`, the rate found when
    /// this one was first held. A burst of a second or two took a night drive's rate from 15
    /// to 10 in three decisions (frames behind their rate go to what they made), and it was
    /// forty seconds at 10 to 13 on a street that makes 17 before the steps up were back: each
    /// frame there over 90 ms, 43 to 48 of them over 100 in ten seconds.
    pub(super) fn fell(first: u32, next: u32) -> bool {
        next * 5 < first * 4
    }

    /// The rate a run of [`RUN`] frames makes at once, if it makes one (`Some(None)`: the clock's
    /// own). `held` and `own` as [`decide`]'s, `interval` the one held, ms; `recent`: what each
    /// frame took and the draws recorded in it.
    ///
    /// - All of them light ([`LIGHT_DRAWS`]): the clock's own rate, as without the pace. A
    ///   loading screen or a menu, which the steps up would reach in minutes; and loading
    ///   goes by frames (from the start to the world, 48 s uncapped three times over and 61 s
    ///   at 15 a second).
    /// - None of them light and all over twice the interval: the rate they took, with the room
    ///   of a first rate. A street that fills, or the world behind a loading screen, is not
    ///   shown in pairs for sixty frames first.
    ///
    /// What a frame worked says nothing here: the thread that presents only waits (51.5 of its
    /// 56 ms for an event of the title's own, `VICTORY_FRAME_BOUND`), so a frame held at a rate
    /// it keeps sleeps in the wait as long as a loading screen's does. A first form took frames
    /// that slept three quarters of their time for light and left the rate 78 times in two
    /// minutes of driving.
    pub(super) fn run(held: Option<u32>, own: u32, interval: f64, recent: &[(f32, u32)]) -> Option<Option<u32>> {
        let of = |ms: f64| (1000.0 / ms.max(0.001)).floor().clamp(f64::from(SLOWEST), f64::from(own)) as u32;
        if recent.iter().all(|r| r.1 < LIGHT_DRAWS) {
            return held.is_some().then_some(None);
        }
        if recent.iter().all(|r| r.1 >= LIGHT_DRAWS && f64::from(r.0) > interval * 2.0) {
            let took: Vec<f32> = recent.iter().map(|r| r.0).collect();
            let rate = of(typical(&took) * 1.10);
            return (rate < held.unwrap_or(own)).then(|| (rate < own).then_some(rate));
        }
        None
    }

    /// The rate after a decision (`None`: the clock's own, `own` a second). `held`: the rate
    /// held; `late`: the share of the last frames late for it; `median`: what they took, ms
    /// ([`typical`]); `mean`: [`mean_of_most`] of them; `rise`: the rates to go up by now
    /// (0: none).
    pub(super) fn decide(held: Option<u32>, own: u32, late: f64, median: f64, mean: f64, rise: u32) -> Option<u32> {
        let of = |ms: f64| (1000.0 / ms.max(0.001)).floor().clamp(f64::from(SLOWEST), f64::from(own)) as u32;
        let rate = match held {
            None if late >= 0.6 => of(median * 1.10),
            None => own,
            Some(r) if late >= 0.6 => r.saturating_sub(2).min(of(median * 1.05)).max(SLOWEST),
            // Late for the ticks and behind the rate too (a late frame that the next one makes
            // up for leaves the mean at the interval): to what they made.
            Some(r) if late >= 0.3 && mean * f64::from(r) > 1030.0 => {
                r.saturating_sub(1).min(of(mean * 1.02)).max(SLOWEST)
            }
            Some(r) if late >= 0.3 => r.saturating_sub(1).max(SLOWEST),
            Some(r) => r + rise,
        };
        (rate < own).then_some(rate)
    }

    /// Puts an interval decided on into the clock, its ticks beginning at the last frame's, and
    /// tells the title; and takes the clock's interval as the floor when another set it (the
    /// start, the title).
    pub(super) fn apply() {
        let mut f = lock();
        let mut clock = super::clock();
        let Some(c) = clock.as_mut() else { return };
        if c.interval.is_zero() {
            return;
        }
        let theirs = c.interval.as_secs_f64() * 1e3;
        if f.next.is_none() && (theirs - f.now).abs() > 0.0005 {
            f.floor = theirs;
            if f.released.is_none() || f.now < theirs {
                f.now = theirs;
            } else {
                f.next = Some(f.now);
            }
        }
        if let (Some(next), Some(released)) = (f.next.take(), f.released) {
            if (next - theirs).abs() > 0.0005 {
                let first = super::LAST.iter().map(|t| t.load(Ordering::Relaxed)).max().unwrap_or(0);
                *c = super::Clock { start: released, interval: Duration::from_secs_f64(next / 1e3), first };
            }
            f.now = next;
            tell_title(next);
        }
    }

    /// A blocking wait before a present ended.
    pub(super) fn released() {
        let asked = asked();
        if asked == Asked::Off {
            return;
        }
        let at = Instant::now();
        let mut f = lock();
        let drawn = crate::list::draws_ever();
        let draws = drawn.saturating_sub(std::mem::replace(&mut f.drawn, drawn)).min(u64::from(u32::MAX)) as u32;
        let Some(last) = f.released.replace(at) else {
            f.since = Some(at);
            return;
        };
        let took = (at - last).as_secs_f64() * 1e3;
        if took >= 250.0 || f.now == 0.0 {
            (f.light, f.heavy) = (0, 0);
            return;
        }
        let own = (1000.0 / f.floor).round() as u32;
        let held = ((f.now - f.floor).abs() > 0.0005).then(|| (1000.0 / f.now).round() as u32);
        let light = draws < LIGHT_DRAWS;
        if light && held.is_none() {
            // A loading screen at the clock's own rate: nothing to hold, and its frames say
            // nothing of the scene that follows.
            (f.seen, f.heavy, f.found) = (0, 0, 0);
            return;
        }
        let i = f.seen;
        f.took[i] = took as f32;
        f.seen += 1;
        f.frames += 1;
        f.late += u32::from(is_late(took, f.now));
        let slot = f.recent_at % RUN;
        f.recent[slot] = (took as f32, draws);
        f.recent_at = slot + 1;
        f.light = if light { f.light + 1 } else { 0 };
        f.heavy = if !light && took > f.now * 2.0 { f.heavy + 1 } else { 0 };
        let mut decided = None;
        // (`pairs`: at the clock's own rate only a decision holds one. Every frame is heavy
        // for a millisecond.)
        let heavy = f.heavy >= RUN && (held.is_some() || asked == Asked::Always);
        if f.next.is_none() && (f.light >= RUN || heavy) {
            decided = run(held, own, f.now, &f.recent).filter(|next| *next != held);
            (f.light, f.heavy) = (0, 0);
            if decided.is_some() {
                f.at_once += 1;
                f.seen = 0;
            }
        }
        // A step up that half of its first frames are late for is taken back.
        if decided.is_none()
            && f.next.is_none()
            && f.seen == TRIAL
            && let Some(before) = f.before_rise.take()
            && held.is_some_and(|r| r > before)
        {
            let late = f.took[..TRIAL].iter().filter(|t| is_late(f64::from(**t), f.now)).count();
            if late * 2 >= TRIAL {
                decided = Some(Some(before));
                f.seen = 0;
            }
        }
        if decided.is_none() && f.seen == EVERY {
            f.seen = 0;
            let late = f.took.iter().filter(|t| is_late(f64::from(**t), f.now)).count() as f64 / EVERY as f64;
            let usual = typical(&f.took);
            let mean = mean_of_most(&f.took);
            f.pairs = paired(&f.took, usual) as f32;
            // What the player sees is the host's presents, a frame or two behind these.
            let (usual_shown, pairs_shown) = shown_last().map_or((usual, f64::from(f.pairs)), |apart| {
                let took = typical(&apart);
                (took, paired(&apart, took))
            });
            (f.usual_shown, f.pairs_shown) = (usual_shown as f32, pairs_shown as f32);
            f.calm = if late < 1.0 / 12.0 { f.calm + 1 } else { 0 };
            f.since_rise = f.since_rise.saturating_add(1);
            if f.avoid.is_some_and(|(_, until, _)| at >= until) {
                // (Its wait stays, to be doubled if the rate fails again within as long.)
                f.avoid = f.avoid.filter(|(_, until, wait)| at < *until + Duration::from_secs(*wait));
            }
            // A step up stops under a rate that waits to be tried again.
            let rise = match (held, f.avoid) {
                (Some(r), _) if f.calm < CALM || r >= own => 0,
                (Some(r), Some((rate, until, _))) if at < until && rate > r => f.stride.min(rate - r - 1),
                (Some(_), _) => f.stride,
                (None, _) => 0,
            };
            let next = match (asked, held) {
                (Asked::Pairs, None) => {
                    f.found = if asks_for_hold(usual_shown, pairs_shown) { f.found + 1 } else { 0 };
                    // (As a first rate is found: all of them late for the clock's own.)
                    (f.found >= TWICE).then(|| decide(None, own, 1.0, usual_shown, mean, 0)).flatten()
                }
                (Asked::Pairs, Some(r)) => {
                    let busy = f32::from_bits(CARD_BUSY.load(Ordering::Relaxed));
                    let asked_now = f.card_bar.is_none_or(|until| at >= until);
                    f.card = if asked_now && busy >= LET_GO_BUSY { f.card + 1 } else { 0 };
                    if f.card >= TWICE {
                        f.card_let_go = Some(at);
                        f.let_gos_card += 1;
                        None
                    } else {
                        // A rate that has sunk a fifth under the one found is not that scene's
                        // any more: the next one is found anew from frames at the clock's own.
                        let_go(r, decide(held, own, late, usual, mean, rise)).filter(|n| {
                            let sunk = fell(f.first, *n);
                            f.let_gos_fell += u32::from(sunk);
                            !sunk
                        })
                    }
                }
                _ => decide(held, own, late, usual, mean, rise),
            };
            if next != held {
                decided = Some(next);
            } else if held.is_some() || asked == Asked::Always {
                // (The title may have made its frame time anew from its settings.)
                tell_title(f.now);
            }
        }
        if let Some(next) = decided {
            let went_up = match (held, next) {
                (Some(a), Some(b)) => b > a,
                (Some(_), None) => true,
                _ => false,
            };
            (f.found, f.card) = (0, 0);
            f.before_rise = None;
            match (held, next) {
                (None, Some(rate)) => {
                    f.holds += 1;
                    f.first = rate;
                    // Pairs again soon after the card let a rate go: it was no limit.
                    match f.card_let_go.take() {
                        Some(t) if at - t < Duration::from_secs(SOON) => {
                            f.card_wait = bar(f.card_wait);
                            f.card_bar = Some(at + Duration::from_secs(f.card_wait));
                        }
                        Some(_) => f.card_wait = 0,
                        None => {}
                    }
                }
                (Some(_), None) => f.let_gos += 1,
                _ => {}
            }
            if went_up {
                f.ups += 1;
                f.since_rise = 0;
                f.stride = (f.stride * 2).min(STRIDE);
                if next.is_some() {
                    f.before_rise = held;
                }
            } else {
                f.stride = 1;
                f.downs += 1;
                // Late at once after a step up: that rate waits before it is tried again.
                if f.since_rise <= 2
                    && let Some(failed) = held
                {
                    let wait = match f.avoid {
                        Some((rate, _, wait)) if rate == failed => (wait * 2).min(240),
                        _ => 30,
                    };
                    f.avoid = Some((failed, at + Duration::from_secs(wait), wait));
                }
                f.since_rise = u32::MAX;
            }
            f.calm = 0;
            f.next = Some(next.map_or(f.floor, |r| (1000.0 / f64::from(r)).max(f.floor)));
        }
        if f.since.is_some_and(|s| at - s >= Duration::from_secs(5)) {
            tracing::info!(
                target: "victory_gpu::pace",
                "the pace follows the frames (VICTORY_PACE=0: off): {:.0} frames a second held now ({:.1} ms; the clock's own {:.1}); \
                 of {} frames {} were late for it; {} steps down and {} up since the start, {} of them at once; \
                 {:.0} in a hundred neighbours of the last sixty a pair where the title waits and {:.0} where the host presents \
                 ({:.1} ms a frame there){}; held {} times from the clock's own rate and let go {}, \
                 {} of them for the card ({:.0} in a hundred of its time busy now) and {} for a rate sunk a fifth; \
                 the title's last twelve, ms and draws: {:?}",
                1000.0 / f.next.unwrap_or(f.now).max(0.001),
                f.next.unwrap_or(f.now),
                f.floor,
                f.frames,
                f.late,
                f.downs,
                f.ups,
                f.at_once,
                f.pairs * 100.0,
                f.pairs_shown * 100.0,
                f.usual_shown,
                if asked == Asked::Pairs { " (VICTORY_PACE=pairs: a rate is held only for slow frames in pairs)" } else { "" },
                f.holds,
                f.let_gos,
                f.let_gos_card,
                f32::from_bits(CARD_BUSY.load(Ordering::Relaxed)) * 100.0,
                f.let_gos_fell,
                (0..RUN).map(|i| f.recent[(f.recent_at + i) % RUN]).map(|(ms, draws)| (ms.round() as u32, draws)).collect::<Vec<_>>()
            );
            (f.since, f.frames, f.late) = (Some(at), 0, 0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{Asked, asked_of, asks_for_hold, bar, decide, fell, let_go, mean_of_most, paired, run, title_us, typical};

        #[test]
        fn the_switch_asks_for_a_rate_always_or_for_pairs_only() {
            assert_eq!(asked_of(None), Asked::Off);
            assert_eq!(asked_of(Some("")), Asked::Off);
            assert_eq!(asked_of(Some(" 0 ")), Asked::Off);
            assert_eq!(asked_of(Some("1")), Asked::Always);
            assert_eq!(asked_of(Some("pairs")), Asked::Pairs);
        }

        #[test]
        fn the_title_is_told_its_own_frame_time_for_no_limit() {
            // The clock's own millisecond is the title's "no limit", as the launcher's no cap
            // leaves it; a rate held is the title's own division.
            assert_eq!(title_us(1.0), 1000);
            assert_eq!(title_us(0.5), 1000);
            assert_eq!(title_us(62.5), 62_500);
            assert_eq!(title_us(1000.0 / 17.0), 58_823);
        }

        #[test]
        fn slow_frames_in_pairs_ask_for_a_rate_and_the_card_s_frames_do_not() {
            // The road: one short and one long. Every neighbour is a pair; 55 ms is 18 a second.
            let road: Vec<f32> = (0..60).map(|i| if i % 2 == 0 { 20.0 } else { 90.0 }).collect();
            assert_eq!(paired(&road, typical(&road)), 1.0);
            assert!(asks_for_hold(typical(&road), paired(&road, typical(&road))));
            // The beach: frames that wait for the card differ by a quarter and are no pairs,
            // however slow a scene makes them.
            let beach: Vec<f32> = (0..60).map(|i| if i % 2 == 0 { 33.0 } else { 41.0 }).collect();
            assert_eq!(paired(&beach, typical(&beach)), 0.0);
            assert!(!asks_for_hold(typical(&beach), 0.0));
            let heavy: Vec<f32> = (0..60).map(|i| if i % 2 == 0 { 55.0 } else { 68.0 }).collect();
            assert!(!asks_for_hold(typical(&heavy), paired(&heavy, typical(&heavy))));
            // Pairs at 25 a second are held too; over 30 they are left as they are, and so is
            // one pair in ten frames.
            let street: Vec<f32> = (0..60).map(|i| if i % 2 == 0 { 16.0 } else { 64.0 }).collect();
            assert_eq!(typical(&street), 40.0);
            assert!(asks_for_hold(typical(&street), paired(&street, typical(&street))));
            let quick: Vec<f32> = (0..60).map(|i| if i % 2 == 0 { 10.0 } else { 40.0 }).collect();
            assert_eq!(typical(&quick), 25.0);
            assert_eq!(paired(&quick, typical(&quick)), 1.0);
            assert!(!asks_for_hold(typical(&quick), paired(&quick, typical(&quick))));
            let mut seldom = vec![52.0_f32; 60];
            for i in [5, 25, 45] {
                (seldom[i], seldom[i + 1]) = (20.0, 90.0);
            }
            assert!(paired(&seldom, typical(&seldom)) < 0.15);
            assert!(!asks_for_hold(typical(&seldom), paired(&seldom, typical(&seldom))));
            assert_eq!(paired(&[40.0], 40.0), 0.0);
        }

        #[test]
        fn a_rate_held_for_pairs_is_let_go_by_a_step_up_from_thirty() {
            // Steps up stop at 30; one from there is the clock's own rate. Steps down and a rate
            // that stays are the decision's.
            assert_eq!(let_go(17, Some(19)), Some(19));
            assert_eq!(let_go(24, Some(28)), Some(28));
            assert_eq!(let_go(27, Some(31)), Some(30));
            assert_eq!(let_go(30, Some(31)), None);
            assert_eq!(let_go(30, Some(34)), None);
            assert_eq!(let_go(30, Some(30)), Some(30));
            assert_eq!(let_go(30, Some(28)), Some(28));
            assert_eq!(let_go(16, Some(15)), Some(15));
            assert_eq!(let_go(16, None), None);
        }

        #[test]
        fn the_card_is_asked_again_later_each_time_it_was_no_limit() {
            assert_eq!(bar(0), 60);
            assert_eq!(bar(60), 120);
            assert_eq!(bar(120), 240);
            assert_eq!(bar(240), 480);
            assert_eq!(bar(480), 480);
        }

        #[test]
        fn a_rate_sunk_a_fifth_under_the_one_found_is_let_go() {
            // Found at 17: 14 is held (four fifths are 13.6), 13 is not.
            assert!(!fell(17, 16));
            assert!(!fell(17, 14));
            assert!(fell(17, 13));
            assert!(fell(15, 11));
            assert!(!fell(15, 12));
            // A rate that went up from the one found does not count from the higher one.
            assert!(!fell(17, 24));
        }

        #[test]
        fn a_mean_leaves_out_the_slowest_tenth() {
            let mut took = vec![50.0_f32; 60];
            for t in &mut took[..6] {
                *t = 300.0;
            }
            assert_eq!(mean_of_most(&took), 50.0);
            took[6] = 110.0;
            assert!((mean_of_most(&took) - (53.0 * 50.0 + 110.0) / 54.0).abs() < 1e-6);
            assert_eq!(mean_of_most(&[40.0]), 40.0);
            assert_eq!(mean_of_most(&[]), 0.0);
        }

        #[test]
        fn frames_in_pairs_are_taken_by_their_means() {
            // One short and one long, thirty times over: 55 ms a frame, not 20 or 90.
            let pairs: Vec<f32> = (0..60).map(|i| if i % 2 == 0 { 20.0 } else { 90.0 }).collect();
            assert_eq!(typical(&pairs), 55.0);
            // Even frames are their median, and one stall of a second moves nothing.
            let mut even = vec![36.0_f32; 60];
            assert_eq!(typical(&even), 36.0);
            even[17] = 1000.0;
            assert_eq!(typical(&even), 36.0);
            assert_eq!(typical(&[41.0]), 41.0);
        }

        #[test]
        fn a_run_of_heavy_or_light_frames_changes_the_rate_at_once() {
            // The world comes in behind a loading screen at the clock's own millisecond: twelve
            // frames in pairs of 20 and 90 ms. 55 ms and a tenth of room: 16.
            let pairs: Vec<(f32, u32)> =
                (0..12).map(|i| if i % 2 == 0 { (20.0, 900) } else { (90.0, 9000) }).collect();
            assert_eq!(run(None, 1000, 1.0, &pairs), Some(Some(16)));
            // A street fills while 30 is held: each frame over twice its 33.3 ms.
            let street = [(70.0_f32, 8000_u32); 12];
            assert_eq!(run(Some(30), 1000, 33.3, &street), Some(Some(12)));
            // Frames that take what the rate held gives them change nothing, nor do eleven heavy
            // ones with one that kept it, nor frames that are late by less than twice.
            let kept = [(58.8_f32, 7400_u32); 12];
            assert_eq!(run(Some(17), 1000, 58.8, &kept), None);
            let mut eleven = [(130.0_f32, 7400_u32); 12];
            eleven[4] = (58.8, 7400);
            assert_eq!(run(Some(17), 1000, 58.8, &eleven), None);
            assert_eq!(run(Some(17), 1000, 58.8, &[(90.0, 7400); 12]), None);
            // A loading screen while 17 is held: the clock's own rate. At the clock's own
            // already, there is nothing to change.
            let loading = [(58.8_f32, 8_u32); 12];
            assert_eq!(run(Some(17), 1000, 58.8, &loading), Some(None));
            assert_eq!(run(None, 1000, 1.0, &[(2.5, 8); 12]), None);
            // One frame of the world among them and it is no loading screen; a frame with few
            // draws is not heavy however long it took.
            let mut arriving = loading;
            arriving[11] = (58.8, 5440);
            assert_eq!(run(Some(17), 1000, 58.8, &arriving), None);
            let mut slow_menu = [(130.0_f32, 7400_u32); 12];
            slow_menu[0] = (130.0, 40);
            assert_eq!(run(Some(17), 1000, 58.8, &slow_menu), None);
        }

        #[test]
        fn a_rate_is_found_and_stepped_by_how_many_frames_are_late_for_it() {
            // An uncapped clock and frames of 32.3 ms, all late for 60 a second: 28, a tenth of
            // room over them. Frames that keep the clock's rate keep it.
            assert_eq!(decide(None, 60, 1.0, 32.3, 32.3, 0), Some(28));
            assert_eq!(decide(None, 60, 0.1, 16.7, 16.7, 0), None);
            assert_eq!(decide(None, 60, 0.5, 20.0, 20.0, 0), None);
            // Holding 28: three in ten late, one down; six in ten, two down, or to what they
            // took.
            assert_eq!(decide(Some(28), 60, 0.3, 36.0, 36.0, 0), Some(27));
            assert_eq!(decide(Some(28), 60, 0.7, 37.0, 37.0, 0), Some(25));
            assert_eq!(decide(Some(28), 60, 0.9, 50.0, 50.0, 0), Some(19));
            // Hardly any late: it stays until a higher rate may be tried, then goes up by as
            // many rates as it may.
            assert_eq!(decide(Some(28), 60, 0.02, 35.7, 35.7, 0), Some(28));
            assert_eq!(decide(Some(28), 60, 0.02, 35.7, 35.7, 1), Some(29));
            assert_eq!(decide(Some(18), 60, 0.0, 55.6, 55.6, 4), Some(22));
            // Late frames are not a reason to rise, whatever is allowed.
            assert_eq!(decide(Some(28), 60, 0.4, 35.7, 35.7, 4), Some(27));
            // Up to the clock's own rate and not past it; a cap of 30 is not undercut.
            assert_eq!(decide(Some(59), 60, 0.0, 16.9, 16.9, 1), None);
            assert_eq!(decide(Some(57), 60, 0.0, 17.5, 17.5, 4), None);
            assert_eq!(decide(Some(29), 30, 0.0, 34.5, 34.5, 1), None);
            assert_eq!(decide(None, 30, 1.0, 36.0, 36.0, 0), Some(25));
            // Never under ten a second.
            assert_eq!(decide(Some(11), 60, 1.0, 400.0, 400.0, 0), Some(10));
            assert_eq!(decide(None, 60, 1.0, 400.0, 400.0, 0), Some(10));
        }

        #[test]
        fn late_frames_behind_their_rate_go_to_what_they_made() {
            // Into the traffic with 21 held: 45 in a hundred late and 57 ms a frame made where
            // the rate gives 47.6. To 57 ms with a fiftieth of room, not to 20; and from there
            // to 15 if 63 ms are made.
            assert_eq!(decide(Some(21), 1000, 0.45, 50.0, 57.0, 0), Some(17));
            assert_eq!(decide(Some(17), 1000, 0.45, 60.0, 63.0, 0), Some(15));
            // Late frames the next ones made up for leave the mean at the interval: one down.
            assert_eq!(decide(Some(21), 1000, 0.45, 50.0, 47.6, 0), Some(20));
            assert_eq!(decide(Some(21), 1000, 0.45, 50.0, 48.9, 0), Some(20));
            // Never over a single step down's rate, nor under ten a second.
            assert_eq!(decide(Some(16), 1000, 0.35, 62.5, 64.5, 0), Some(15));
            assert_eq!(decide(Some(11), 1000, 0.35, 95.0, 400.0, 0), Some(10));
            // Few late: the mean says nothing.
            assert_eq!(decide(Some(21), 1000, 0.1, 47.6, 57.0, 0), Some(21));
        }
    }
}

/// The host presented a frame, `ms` after the one before: what the pace that follows the frames
/// ([`follow`]) looks at for frames in pairs (`VICTORY_PACE=pairs`).
pub(crate) fn presented(ms: f32) {
    follow::shown(ms);
}

/// The share of its time the card had something of ours queued, by the host's frame-rate line
/// (once a second): where it is the limit, a rate held for pairs is let go.
pub(crate) fn card_busy(share: f32) {
    follow::busy(share);
}

/// Where the title keeps its frame time (microseconds), for the pace that follows the frames
/// ([`follow`]) to tell it the rate held. The loader gives it for a title build whose reads of
/// the frame rate it found.
pub fn title_frame_time_at(address: usize) {
    follow::title_at(address);
}

/// How even the frames are (`VICTORY_TIMER_LOG=1`): the times between frame
/// beginnings, logged every 5 s by bands, with the pairs of a short frame
/// next to a long one (a 16/33 alternation shows as many of them), and
/// the frame waits by kind, time-out and how they ended.
mod pace {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Upper edges of the bands, in milliseconds (the last band is open).
    const BANDS: [f64; 6] = [12.0, 20.0, 28.0, 38.0, 55.0, 70.0];

    struct Stats {
        since: Instant,
        last: Option<Instant>,
        last_ms: f64,
        bands: [u32; 7],
        sum_ms: f64,
        max_ms: f64,
        n: u32,
        alternations: u32,
    }

    static STATS: Mutex<Option<Stats>> = Mutex::new(None);

    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_TIMER_LOG").is_ok_and(|v| v.trim() == "1"))
    }

    /// Waits of the last 5 s by kind, time-out, flags and how they ended:
    /// (kind, timeout_ms, flags, ended) with their count and sleep.
    struct Waits {
        since: Instant,
        by: Vec<((u32, u32, u32, &'static str), u32, Duration)>,
    }

    static WAITS: Mutex<Option<Waits>> = Mutex::new(None);

    /// A frame wait ended (`slept`: how long it slept).
    pub(super) fn waited(kind: u32, timeout_ms: u32, flags: u32, hr: super::HRESULT, slept: Duration) {
        if !on() {
            return;
        }
        let ended = match (hr == super::TIMEOUT, slept.is_zero()) {
            (true, _) => "timed out",
            (false, true) => "at once",
            (false, false) => "slept to the tick",
        };
        let key = (kind, timeout_ms, flags, ended);
        let now = Instant::now();
        let mut waits = WAITS.lock().unwrap_or_else(|e| e.into_inner());
        let w = waits.get_or_insert_with(|| Waits { since: now, by: Vec::new() });
        match w.by.iter_mut().find(|(k, ..)| *k == key) {
            Some((_, n, sum)) => {
                *n += 1;
                *sum += slept;
            }
            None => w.by.push((key, 1, slept)),
        }
        if now - w.since >= Duration::from_secs(5) {
            let list = w
                .by
                .iter()
                .map(|((kind, timeout_ms, flags, ended), n, sum)| {
                    format!("kind {kind} time-out {timeout_ms} ms flags {flags:#x} {ended}: {n}, {:.1} ms slept", sum.as_secs_f64() * 1e3)
                })
                .collect::<Vec<_>>()
                .join("; ");
            tracing::info!("frame waits in the last 5 s: {list}");
            w.since = now;
            w.by.clear();
        }
    }

    pub(super) fn begun() {
        if !on() {
            return;
        }
        let now = Instant::now();
        let mut stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
        let s = stats.get_or_insert_with(|| Stats {
            since: now,
            last: None,
            last_ms: 0.0,
            bands: [0; 7],
            sum_ms: 0.0,
            max_ms: 0.0,
            n: 0,
            alternations: 0,
        });
        if let Some(last) = s.last.replace(now) {
            let ms = (now - last).as_secs_f64() * 1e3;
            let band = BANDS.iter().position(|&edge| ms < edge).unwrap_or(BANDS.len());
            s.bands[band] += 1;
            s.sum_ms += ms;
            s.max_ms = s.max_ms.max(ms);
            if s.n > 0 && (ms < 20.0 && s.last_ms > 28.0 || ms > 28.0 && s.last_ms < 20.0) {
                s.alternations += 1;
            }
            s.last_ms = ms;
            s.n += 1;
        }
        if now - s.since >= Duration::from_secs(5) && s.n > 0 {
            tracing::info!(
                frames = s.n,
                mean_ms = format_args!("{:.2}", s.sum_ms / f64::from(s.n)),
                max_ms = format_args!("{:.1}", s.max_ms),
                bands = ?s.bands,
                alternations = s.alternations,
                "frame pacing: times between frame beginnings (bands <12, <20, <28, <38, <55, <70, more ms)"
            );
            s.since = now;
            s.bands = [0; 7];
            s.sum_ms = 0.0;
            s.max_ms = 0.0;
            s.n = 0;
            s.alternations = 0;
        }
    }
}

/// Device method: no statistics are kept, so none are returned.
pub(crate) extern "system" fn statistics(
    _: This,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut u8,
) -> HRESULT {
    if !count.is_null() {
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_milliseconds() {
        assert_eq!(parse_ms("16.667"), Some(Duration::from_micros(16_667)));
        assert_eq!(parse_ms(" 8.333 "), Some(Duration::from_micros(8_333)));
        assert_eq!(parse_ms("0"), Some(Duration::ZERO));
        assert_eq!(parse_ms("-1"), None);
        assert_eq!(parse_ms("1001"), None);
        assert_eq!(parse_ms("NaN"), None);
        assert_eq!(parse_ms("fast"), None);
    }

    #[test]
    fn waits_end_on_ticks_and_count_frames() {
        let null = std::ptr::null();
        assert_eq!(set_interval(null, null, 2_000, 1, 0), S_OK);
        let mut first = 0;
        assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut first), S_OK);
        let before = Instant::now();
        let mut second = 0;
        assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut second), S_OK);
        assert!(second > first);
        // At the tick, not at the time-out (a busy PC may wake it late).
        assert!(before.elapsed() <= Duration::from_millis(500));
        assert_eq!(wait(null, 0, 0, std::ptr::null(), 0, &mut second), TIMEOUT);
        // Tokens count frames, a frame started early on a time-out too.
        let mut early = 0;
        let flags = TOKEN_ON_TIMEOUT;
        assert_eq!(
            wait(null, 0, 0, std::ptr::null(), flags, &mut early),
            TIMEOUT
        );
        let mut next = 0;
        assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut next), S_OK);
        assert!(early == second + 1 && next == early + 1);
        assert!(LAST[0].load(Ordering::Relaxed) >= 2);

        // The title's loop (the clock is global, so in the same test): an
        // origin poll that times out (and starts the frame), then a
        // blocking flip wait. Each flip takes its own tick.
        const FLIP: u32 = 2;
        // (The ticks are far apart, and it may take a few tries: a busy PC
        // wakes a wait tens of milliseconds late at times.)
        assert_eq!(set_interval(null, null, 60_000, 3, 0), S_OK);
        let mut token = 0;
        let mut four = || -> Vec<u64> {
            (0..4)
                .map(|_| {
                    let _ = wait(null, 0, 0, std::ptr::null(), TOKEN_ON_TIMEOUT, &mut token);
                    assert_eq!(
                        wait(null, FLIP, u32::MAX, std::ptr::null(), 0, &mut token),
                        S_OK
                    );
                    LAST[2].load(Ordering::Relaxed)
                })
                .collect()
        };
        let mut flips = four();
        for _ in 0..10 {
            if flips.windows(2).all(|w| w[1] == w[0] + 1) {
                break;
            }
            flips = four();
        }
        assert!(flips.windows(2).all(|w| w[1] == w[0] + 1), "{flips:?}");
        // Even when a flip wait begins on the tick another just ended on.
        let (tick, _) = next_tick(FLIP);
        assert!(tick > flips[3]);
    }
}
