//! What bounds the title's frame: the title's threads, split by what they do (`VICTORY_FRAME_BOUND=1`; off unless asked for: by its own count it costs 3 to 6 ms a frame).
//!
//! Two autopilot runs at one spot (image recording off and on) moved the submitting thread's work by 6 ms a frame and
//! the frame not at all, with no thread of ours and not the card filling it. The Reflex sleep on the title's presenting
//! thread was 70 to 82 % of that thread's frame, so the question is what the rest of the thread's frame is: the title's
//! own code, our calls on its thread, or waits, and whether the title waits for the frame before it.
//!
//! This is a measurement and changes nothing the title or the card sees. Where it runs:
//! - Marks are taken on the thread they describe and added to that thread's own slot ([`SLOTS`]) with relaxed adds no
//!   other thread writes. A thread gets a slot at its first mark, so a title thread is any thread that reaches a mark
//!   (they sit on entries the title calls: its methods, its imports, its faults). Our own threads call the host's
//!   D3D12 and never reach them. The line ([`line`]) empties the slots once a second.
//! - A call of ours is timed from its entry to its exit, with the waits marked inside it taken off ([`Timed`],
//!   [`Waiting`]); only the outermost call on a thread is timed. The calls that come tens of thousands to a frame
//!   (list calls, descriptor writes) are timed one in [`PERIOD`] by a thread-local countdown, and counted all.
//! - The clock is the time stamp counter when the processor says it is invariant, else the system clock; its ratio to
//!   microseconds is measured against the system clock over the first second and kept.
//! - The thread's own running time is read from the system once a second for the presenting and the busiest recording
//!   thread (`QueryThreadCycleTime`), and what is neither running nor in a counted wait is what is left of the wall
//!   time.
//! - The title's own kernel waits are wrapped at import ([`import`], bound where `victory_hle` resolves the title's
//!   imports) and classified by what they wait on.
//!
//! Not measured here: the share of the title's own code spent spinning at its memory waits (it needs sampling of the
//! thread's instruction pointer), and blocked time at the title's own locks, which is in the last part of the line.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

/// Whether the meter is on.
#[inline]
pub(crate) fn on() -> bool {
    // Read once, here: the switch of the whole meter (measurement only; off, every mark is this load and a
    // branch). Asked for, not on by default: the first runs with it put its own cost at 3.5 to 5.7 ms a
    // frame, and the frame grew by about 1.6 ms against the build before it.
    // (The unit tests drive the marks themselves, so under test it is on, as it was while on by default.)
    cfg!(test) || crate::asked_for!("VICTORY_FRAME_BOUND")
}

/// What a call of ours on a title thread is.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Call {
    /// A call written into a list's stream (timed one in [`PERIOD`]).
    List,
    /// A submission, a signal, a wait on a queue, a page mapping.
    Submit,
    /// The title's present.
    Present,
    /// A descriptor write or copy (timed one in [`PERIOD`]).
    Desc,
    /// A fence call: an event asked for, a signal.
    Fence,
    /// The frame clock's wait.
    Clock,
    /// Memory, heaps, resources and pipelines made.
    Made,
    /// A guarded view faulted on a title thread.
    Fault,
}
const CALLS: usize = 8;

/// What a title thread waits for.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Wait {
    /// Reflex's sleep.
    Reflex,
    /// The frame clock's sleep.
    ClockSleep,
    /// Our line: the present waits for the one before it to be sent.
    LinePresent,
    /// Our line: room for a submission.
    LineRoom,
    /// Our line: a drain.
    LineDrain,
    /// A fence, blocking in our call.
    FenceBlock,
    /// A fence, by an event it was asked to set.
    FenceEvent,
    /// A fence, by its address in memory.
    FenceAddress,
    /// A value in memory, any other address.
    Value,
    /// An event or any other object.
    Object,
    /// The title's sleep.
    Sleep,
    /// The title's condition variables.
    Cond,
    /// A lock of ours, contended.
    Lock,
    /// Memory made resident or mapped for the title (`MakeResident`).
    NewMemory,
}
const WAITS: usize = 14;

/// A thread's own counts. Only its owner adds to them; the line takes them with `swap(0)`.
#[repr(align(64))]
struct Slot {
    /// The thread that owns it (0: free).
    owner: AtomicU32,
    presents: AtomicU64,
    /// Polls of a fence's value (`GetCompletedValue`): counted, not timed.
    polls: AtomicU64,
    /// Ticks spent in calls of ours, their own time, each timed call counted for the calls it stands for (a sampled
    /// call's ticks times [`PERIOD`], an exact one's as they are), so a kind of both is already scaled.
    calls: [AtomicU64; CALLS],
    /// Calls made, and calls timed: the count of a sampled kind is `events`, the meter's own cost is taken from both.
    events: [AtomicU64; CALLS],
    samples: [AtomicU64; CALLS],
    /// Ticks and counts of waits.
    waits: [AtomicU64; WAITS],
    wait_n: [AtomicU64; WAITS],
}

impl Slot {
    const fn new() -> Slot {
        Slot {
            owner: AtomicU32::new(0),
            presents: AtomicU64::new(0),
            polls: AtomicU64::new(0),
            calls: [const { AtomicU64::new(0) }; CALLS],
            events: [const { AtomicU64::new(0) }; CALLS],
            samples: [const { AtomicU64::new(0) }; CALLS],
            waits: [const { AtomicU64::new(0) }; WAITS],
            wait_n: [const { AtomicU64::new(0) }; WAITS],
        }
    }
}

/// The last slot is shared by every thread past the 63rd.
const LAST: usize = 63;
static SLOTS: [Slot; LAST + 1] = [const { Slot::new() }; LAST + 1];
const NONE: u8 = u8::MAX;

/// One call in this many of the kinds that come in tens of thousands is timed. The line doubles it while the meter's
/// own cost is over [`COST_MOST_MS`].
static PERIOD: AtomicU32 = AtomicU32::new(64);
/// What the meter may cost a frame, in milliseconds.
const COST_MOST_MS: f64 = 0.1;
const PERIOD_MOST: u32 = 1024;

thread_local! {
    /// This thread's slot; [`NONE`] before its first mark.
    static SLOT: Cell<u8> = const { Cell::new(NONE) };
    /// A call of ours is being timed on this thread.
    static OPEN: Cell<bool> = const { Cell::new(false) };
    /// Ticks waited inside the call being timed.
    static WAITED: Cell<u64> = const { Cell::new(0) };
    /// A wait is being timed on this thread (waits inside it are part of it).
    static IN_WAIT: Cell<bool> = const { Cell::new(false) };
    /// Calls to go before the next timed one: list calls, descriptor writes.
    static COUNTDOWN: [Cell<u32>; 2] = const { [Cell::new(0), Cell::new(0)] };
    /// The first submission's tick of the present this thread is showing ([`present_begins`]).
    static SHOWING: Cell<u64> = const { Cell::new(0) };
}

/// This thread's slot, claimed at its first call.
fn slot() -> &'static Slot {
    let at = SLOT.get();
    if at != NONE {
        return &SLOTS[usize::from(at)];
    }
    let id = crate::host::thread_id();
    let mut chosen = LAST;
    for (i, s) in SLOTS[..LAST].iter().enumerate() {
        match s.owner.compare_exchange(0, id, Relaxed, Relaxed) {
            Ok(_) => {
                chosen = i;
                break;
            }
            Err(owner) if owner == id => {
                chosen = i;
                break;
            }
            Err(_) => {}
        }
    }
    SLOT.set(chosen as u8);
    &SLOTS[chosen]
}

/// The clock: the time stamp counter when it is invariant, else nanoseconds of the system clock.
struct Clock {
    tsc: bool,
    epoch: Instant,
    /// The counter at `epoch` (0 when `tsc` is off).
    epoch_ticks: u64,
}

fn clock() -> &'static Clock {
    static CLOCK: std::sync::OnceLock<Clock> = std::sync::OnceLock::new();
    CLOCK.get_or_init(|| {
        let tsc = invariant_tsc();
        Clock { tsc, epoch: Instant::now(), epoch_ticks: if tsc { read_tsc() } else { 0 } }
    })
}

/// CPUID 0x80000007 EDX bit 8.
#[cfg(target_arch = "x86_64")]
fn invariant_tsc() -> bool {
    // (CPUID exists on every x86-64 processor.)
    let most = std::arch::x86_64::__cpuid(0x8000_0000).eax;
    most >= 0x8000_0007 && std::arch::x86_64::__cpuid(0x8000_0007).edx & (1 << 8) != 0
}
#[cfg(not(target_arch = "x86_64"))]
fn invariant_tsc() -> bool {
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn read_tsc() -> u64 {
    // SAFETY: RDTSC exists on every x86-64 processor.
    unsafe { std::arch::x86_64::_rdtsc() }
}
#[cfg(not(target_arch = "x86_64"))]
fn read_tsc() -> u64 {
    0
}

/// Now, in ticks; never 0 (0 marks "not timing" in the guards).
#[inline]
fn now() -> u64 {
    let c = clock();
    if c.tsc { read_tsc().max(1) } else { c.epoch.elapsed().as_nanos() as u64 + 1 }
}

/// A call of ours being timed; its drop adds the call's own time. Empty (start 0) when the meter is off, a call is
/// already being timed on this thread, or the countdown skipped it.
pub(crate) struct Timed {
    start: u64,
    kind: u8,
    /// The calls this one stands for (1, or [`PERIOD`] for a sampled kind). 0: a mark nobody has claimed yet
    /// ([`on_title_thread`]), which adds nothing when it drops.
    stands_for: u32,
}

impl Timed {
    const NONE: Timed = Timed { start: 0, kind: 0, stands_for: 0 };

    /// Claims a mark taken by [`on_title_thread`]: it is counted when it drops.
    pub(crate) fn own(&mut self) {
        if self.start != 0 {
            self.stands_for = 1;
        }
    }
}

/// The part of `total` ticks that is not what was `waited` inside it.
fn exclusive(total: u64, waited: u64) -> u64 {
    total.saturating_sub(waited)
}

fn begin(kind: Call, stands_for: u32) -> Timed {
    if OPEN.get() {
        return Timed::NONE;
    }
    OPEN.set(true);
    WAITED.set(0);
    Timed { start: now(), kind: kind as u8, stands_for }
}

impl Drop for Timed {
    fn drop(&mut self) {
        if self.start == 0 {
            return;
        }
        if self.stands_for == 0 {
            // A handler's mark that found the exception was not its own: nothing is added.
            OPEN.set(false);
            return;
        }
        let own = exclusive(now().saturating_sub(self.start), WAITED.get());
        OPEN.set(false);
        let (s, k) = (slot(), usize::from(self.kind));
        s.calls[k].fetch_add(own.saturating_mul(u64::from(self.stands_for)), Relaxed);
        s.events[k].fetch_add(u64::from(self.stands_for), Relaxed);
        s.samples[k].fetch_add(1, Relaxed);
    }
}

/// A call of ours of `kind`, timed whole, to the end of the guard's scope.
#[inline]
pub(crate) fn call(kind: Call) -> Timed {
    if !on() {
        return Timed::NONE;
    }
    begin(kind, 1)
}

/// A call of `kind` of those that come in tens of thousands a frame: counted, and timed one in [`PERIOD`].
#[inline]
pub(crate) fn sampled(kind: Call) -> Timed {
    if !on() {
        return Timed::NONE;
    }
    COUNTDOWN.with(|counts| {
        let count = &counts[usize::from(matches!(kind, Call::Desc))];
        let left = count.get();
        if left > 1 {
            count.set(left - 1);
            return Timed::NONE;
        }
        let period = PERIOD.load(Relaxed);
        count.set(period);
        begin(kind, period)
    })
}

/// The title's present begins on this thread: counted, and timed as a call.
pub(crate) fn present() -> Timed {
    if !on() {
        return Timed::NONE;
    }
    slot().presents.fetch_add(1, Relaxed);
    begin(Call::Present, 1)
}

/// A fence's value was polled by the title (counted only).
pub(crate) fn polled() {
    if on() {
        slot().polls.fetch_add(1, Relaxed);
    }
}

/// A wait of a title thread; its drop adds the wait's time and takes it off the call it is inside.
pub(crate) struct Waiting {
    start: u64,
    kind: u8,
}

impl Waiting {
    const NONE: Waiting = Waiting { start: 0, kind: 0 };
}

/// A wait of `kind`, to the end of the guard's scope. A wait inside a wait is part of the outer one.
#[inline]
pub(crate) fn wait(kind: Wait) -> Waiting {
    if !on() || IN_WAIT.get() {
        return Waiting::NONE;
    }
    IN_WAIT.set(true);
    Waiting { start: now(), kind: kind as u8 }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if self.start == 0 {
            return;
        }
        let took = now().saturating_sub(self.start);
        IN_WAIT.set(false);
        let (s, k) = (slot(), usize::from(self.kind));
        s.waits[k].fetch_add(took, Relaxed);
        s.wait_n[k].fetch_add(1, Relaxed);
        if OPEN.get() {
            WAITED.set(WAITED.get() + took);
        }
    }
}

/// `m` locked; a lock that has to be waited for is a wait of [`Wait::Lock`].
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    use std::sync::TryLockError;
    match m.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let _waiting = wait(Wait::Lock);
            m.lock().unwrap_or_else(|e| e.into_inner())
        }
    }
}

/// A call of `kind` on a thread the meter has already seen make a mark (a title thread); nothing on any other. For the
/// handlers that every exception of every thread reaches: the mark is counted only once the handler has found the
/// exception is its own and calls [`Timed::own`].
pub(crate) fn on_title_thread(kind: Call) -> Timed {
    if !on() || SLOT.get() == NONE {
        return Timed::NONE;
    }
    begin(kind, 0)
}

/// A wait for memory made resident or mapped, on a title thread only (see [`on_title_thread`]).
pub(crate) fn new_memory() -> Waiting {
    if SLOT.get() == NONE { Waiting::NONE } else { wait(Wait::NewMemory) }
}

// ---- The frame's path through our threads -------------------------------------------------------------------------

/// The tick of the first submission on the direct queue since the last present (0: none yet).
static FIRST: AtomicU64 = AtomicU64::new(0);
/// Sums of the path's two marks in ticks, and how many frames each was taken for.
static PATH: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The title submitted to the direct queue (`queue::execute_tagged`): the frame's first one sets the tick.
pub(crate) fn first_submission() {
    if on() {
        let _ = FIRST.compare_exchange(0, now(), Relaxed, Relaxed);
    }
}

/// The title's present takes the tick of its frame's first submission, to carry it with the present (0: none).
pub(crate) fn take_first() -> u64 {
    if on() { FIRST.swap(0, Relaxed) } else { 0 }
}

/// Our thread begins to show a present whose frame's first submission was at `first`.
pub(crate) fn present_begins(first: u64) {
    if first == 0 {
        return;
    }
    PATH[0].fetch_add(now().saturating_sub(first), Relaxed);
    PATH[1].fetch_add(1, Relaxed);
    SHOWING.set(first);
}

/// The send thread is idle before the host's present: the path's second mark, for the present this thread is showing.
pub(crate) fn send_idle() {
    let first = SHOWING.replace(0);
    if first != 0 {
        PATH[2].fetch_add(now().saturating_sub(first), Relaxed);
        PATH[3].fetch_add(1, Relaxed);
    }
}

// ---- Fences the title waits for by an event -----------------------------------------------------------------------

/// A table of handles, open addressing: the events `SetEventOnCompletion` was given, until they are set. A handle that
/// is taken out leaves [`GONE`], which a probe goes past and an insert may reuse.
struct Handles([AtomicUsize; 256]);

/// What a taken-out handle leaves (never a handle value).
const GONE: usize = usize::MAX;

impl Handles {
    const fn new() -> Handles {
        Handles([const { AtomicUsize::new(0) }; 256])
    }

    fn start(handle: usize) -> usize {
        ((handle >> 2).wrapping_mul(0x9E37_79B1) >> 4) & 255
    }

    /// Adds `handle`; false when a full table drops it (its waits then count as objects).
    fn insert(&self, handle: usize) -> bool {
        if handle == 0 || handle == GONE {
            return true;
        }
        // A lost race for a place goes round again (the table is a measurement, not a lock).
        for _ in 0..4 {
            let mut at = Self::start(handle);
            let mut free = None;
            for _ in 0..256 {
                let have = self.0[at].load(Relaxed);
                if have == handle {
                    return true;
                }
                if have == 0 {
                    free.get_or_insert((at, 0));
                    break;
                }
                if have == GONE {
                    free.get_or_insert((at, GONE));
                }
                at = (at + 1) & 255;
            }
            let Some((place, was)) = free else {
                return false;
            };
            if self.0[place].compare_exchange(was, handle, Relaxed, Relaxed).is_ok() {
                return true;
            }
        }
        false
    }

    /// Takes `handle` out (the event was set).
    fn remove(&self, handle: usize) {
        if handle == 0 || handle == GONE {
            return;
        }
        let mut at = Self::start(handle);
        for _ in 0..256 {
            let have = self.0[at].load(Relaxed);
            if have == handle {
                let _ = self.0[at].compare_exchange(handle, GONE, Relaxed, Relaxed);
                return;
            }
            if have == 0 {
                return;
            }
            at = (at + 1) & 255;
        }
    }

    fn contains(&self, handle: usize) -> bool {
        if handle == 0 || handle == GONE {
            return false;
        }
        let mut at = Self::start(handle);
        for _ in 0..256 {
            let have = self.0[at].load(Relaxed);
            if have == handle {
                return true;
            }
            if have == 0 {
                return false;
            }
            at = (at + 1) & 255;
        }
        false
    }
}

static EVENTS: Handles = Handles::new();

/// Events dropped for a full table since the start (printed in the path line).
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// `SetEventOnCompletion` was given `event` to set: the title's waits on it are waits for a fence.
pub(crate) fn event_given(event: usize) {
    if on() && !EVENTS.insert(event) {
        DROPPED.fetch_add(1, Relaxed);
    }
}

/// `event` was set by a fence: the title may close it and the system give its value to another object, so it is taken
/// out. A wait begun after the set returns at once, so classing it as an object costs nothing.
pub(crate) fn event_set(event: usize) {
    if on() {
        EVENTS.remove(event);
    }
}

// ---- The title's kernel waits -------------------------------------------------------------------------------------

/// The real functions behind [`import`]'s wrappers, by [`WRAPPED`] index.
static REAL: [AtomicUsize; 9] = [const { AtomicUsize::new(0) }; 9];

/// The imports wrapped, in [`REAL`]'s order.
const WRAPPED: [&str; 9] = [
    "WaitForSingleObject",
    "WaitForSingleObjectEx",
    "WaitForMultipleObjects",
    "WaitForMultipleObjectsEx",
    "Sleep",
    "SleepEx",
    "WaitOnAddress",
    "SleepConditionVariableSRW",
    "SleepConditionVariableCS",
];

/// What the title's import of `name`, which the host has at `address`, is bound to: a wrapper that times the wait when
/// the meter is on and `name` is one of [`WRAPPED`]; `address` otherwise.
///
/// `EnterCriticalSection` and the slim locks are not wrapped (too many calls for the budget): time blocked there is
/// in the line's last part.
pub fn import(name: &str, address: usize) -> usize {
    if address == 0 || !on() {
        return address;
    }
    let Some(which) = WRAPPED.iter().position(|&n| n == name) else {
        return address;
    };
    REAL[which].store(address, Relaxed);
    match which {
        0 => wait_one as *const () as usize,
        1 => wait_one_ex as *const () as usize,
        2 => wait_many as *const () as usize,
        3 => wait_many_ex as *const () as usize,
        4 => sleep as *const () as usize,
        5 => sleep_ex as *const () as usize,
        6 => wait_address as *const () as usize,
        7 => cond_srw as *const () as usize,
        _ => cond_cs as *const () as usize,
    }
}

/// What a wait on one handle is.
fn kind_of_handle(handle: usize) -> Wait {
    if EVENTS.contains(handle) { Wait::FenceEvent } else { Wait::Object }
}

/// What a wait on `count` handles at `handles` is: a fence's if any of them is an event given to one.
///
/// # Safety
/// `handles` is null or holds `count` handles (the title's own call, which the system would read the same way).
unsafe fn kind_of_handles(count: u32, handles: *const usize) -> Wait {
    if handles.is_null() || count > 64 {
        return Wait::Object;
    }
    for i in 0..count as usize {
        // SAFETY: as the caller says.
        if EVENTS.contains(unsafe { handles.add(i).read_unaligned() }) {
            return Wait::FenceEvent;
        }
    }
    Wait::Object
}

fn real(which: usize) -> usize {
    REAL[which].load(Relaxed)
}

unsafe extern "system" fn wait_one(handle: usize, ms: u32) -> u32 {
    let _waiting = wait(kind_of_handle(handle));
    // SAFETY: the function the title's import was bound to, called as the title called it.
    unsafe { std::mem::transmute::<usize, unsafe extern "system" fn(usize, u32) -> u32>(real(0))(handle, ms) }
}

unsafe extern "system" fn wait_one_ex(handle: usize, ms: u32, alertable: i32) -> u32 {
    let _waiting = wait(kind_of_handle(handle));
    // SAFETY: as above.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, u32, i32) -> u32>(real(1))(handle, ms, alertable)
    }
}

unsafe extern "system" fn wait_many(count: u32, handles: *const usize, all: i32, ms: u32) -> u32 {
    // SAFETY: the title's own arguments.
    let _waiting = wait(unsafe { kind_of_handles(count, handles) });
    // SAFETY: as above.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(u32, *const usize, i32, u32) -> u32>(real(2))(
            count, handles, all, ms,
        )
    }
}

unsafe extern "system" fn wait_many_ex(count: u32, handles: *const usize, all: i32, ms: u32, alertable: i32) -> u32 {
    // SAFETY: the title's own arguments.
    let _waiting = wait(unsafe { kind_of_handles(count, handles) });
    // SAFETY: as above.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(u32, *const usize, i32, u32, i32) -> u32>(real(3))(
            count, handles, all, ms, alertable,
        )
    }
}

unsafe extern "system" fn sleep(ms: u32) {
    let _waiting = wait(Wait::Sleep);
    // SAFETY: as above.
    unsafe { std::mem::transmute::<usize, unsafe extern "system" fn(u32)>(real(4))(ms) }
}

unsafe extern "system" fn sleep_ex(ms: u32, alertable: i32) -> u32 {
    let _waiting = wait(Wait::Sleep);
    // SAFETY: as above.
    unsafe { std::mem::transmute::<usize, unsafe extern "system" fn(u32, i32) -> u32>(real(5))(ms, alertable) }
}

unsafe extern "system" fn wait_address(address: *const u8, compare: *const u8, size: usize, ms: u32) -> i32 {
    let kind = if crate::fence::is_value_address(address as usize) { Wait::FenceAddress } else { Wait::Value };
    let _waiting = wait(kind);
    // SAFETY: as above.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(*const u8, *const u8, usize, u32) -> i32>(real(6))(
            address, compare, size, ms,
        )
    }
}

unsafe extern "system" fn cond_srw(cond: usize, lock: usize, ms: u32, flags: u32) -> i32 {
    let _waiting = wait(Wait::Cond);
    // SAFETY: as above.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize, u32, u32) -> i32>(real(7))(
            cond, lock, ms, flags,
        )
    }
}

unsafe extern "system" fn cond_cs(cond: usize, lock: usize, ms: u32) -> i32 {
    let _waiting = wait(Wait::Cond);
    // SAFETY: as above.
    unsafe { std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize, u32) -> i32>(real(8))(cond, lock, ms) }
}

// ---- The line -----------------------------------------------------------------------------------------------------

/// A slot's counts of one second, in ticks and counts.
#[derive(Default, Clone)]
struct Raw {
    id: u32,
    presents: u64,
    polls: u64,
    calls: [u64; CALLS],
    events: [u64; CALLS],
    samples: [u64; CALLS],
    waits: [u64; WAITS],
    wait_n: [u64; WAITS],
}

/// A slot's second in microseconds and counts; the ticks of a sampled kind were scaled to all its calls when taken.
#[derive(Default, Clone, Debug, PartialEq)]
struct Snap {
    id: u32,
    presents: u64,
    polls: u64,
    calls_us: [f64; CALLS],
    events: [f64; CALLS],
    waits_us: [f64; WAITS],
}

impl Snap {
    /// `raw` at `ticks_per_us`.
    fn of(raw: &Raw, ticks_per_us: f64) -> Snap {
        let per = ticks_per_us.max(1e-9);
        let mut s = Snap { id: raw.id, presents: raw.presents, polls: raw.polls, ..Snap::default() };
        for k in 0..CALLS {
            s.calls_us[k] = raw.calls[k] as f64 / per;
            s.events[k] = raw.events[k] as f64;
        }
        for k in 0..WAITS {
            s.waits_us[k] = raw.waits[k] as f64 / per;
        }
        s
    }

    fn calls_total(&self) -> f64 {
        self.calls_us.iter().sum()
    }

    fn waits_total(&self) -> f64 {
        self.waits_us.iter().sum()
    }
}

/// The thread of `snaps` that presented most (the title's frame thread), if any presented.
fn presenting(snaps: &[Snap]) -> Option<usize> {
    snaps.iter().enumerate().filter(|(_, s)| s.presents > 0).max_by_key(|(_, s)| s.presents).map(|(i, _)| i)
}

/// The thread of `snaps` with the most time in list calls, if any made list calls.
fn recording(snaps: &[Snap]) -> Option<usize> {
    snaps
        .iter()
        .enumerate()
        .filter(|(_, s)| s.events[Call::List as usize] > 0.0)
        .max_by(|(_, a), (_, b)| a.calls_us[Call::List as usize].total_cmp(&b.calls_us[Call::List as usize]))
        .map(|(i, _)| i)
}

/// A thread's second split: the title's own code (running time less our calls) and what is neither running nor in a
/// counted wait (wall time less running time less the waits), both None without the running time, and cut at 0.
fn split(wall_us: f64, cpu_us: Option<f64>, calls_us: f64, waits_us: f64) -> (Option<f64>, Option<f64>) {
    (cpu_us.map(|c| (c - calls_us).max(0.0)), cpu_us.map(|c| (wall_us - c - waits_us).max(0.0)))
}

/// Ticks of the clock per microsecond from `ticks` counted over `us`; None while too little time has passed.
fn ticks_per_us(ticks: u64, us: f64) -> Option<f64> {
    (us >= 200_000.0 && ticks > 0).then(|| ticks as f64 / us)
}

/// The sampling period for the next second: doubled while the meter costs more than [`COST_MOST_MS`] a frame.
fn next_period(period: u32, cost_ms: f64) -> u32 {
    if cost_ms > COST_MOST_MS { period.saturating_mul(2).min(PERIOD_MOST) } else { period }
}

/// What the line says of one thread. `per` is the frames the second's figures are divided by, `wall_us` the second's
/// length; `running_us` the thread's own running time of the second.
fn thread_text(role: &str, s: &Snap, per: f64, wall_us: f64, running_us: Option<f64>, seen: usize) -> String {
    let per = per.max(1.0);
    let ms = |us: f64| us / 1e3 / per;
    let calls = s.calls_total();
    let waits = s.waits_total();
    let (own, idle) = split(wall_us, running_us, calls, waits);
    let part = |v: Option<f64>| v.map_or("not measured".to_string(), |v| format!("{:.1} ms", ms(v)));
    let c = |k: Call| ms(s.calls_us[k as usize]);
    let n = |k: Call| s.events[k as usize] / per;
    let w = |k: Wait| ms(s.waits_us[k as usize]);
    let head = if s.presents > 0 {
        format!("{:.1} ms present to present = ", wall_us / 1e3 / s.presents as f64)
    } else {
        format!("of {seen} title threads seen, ")
    };
    format!(
        "the title's frame by its threads, per frame (VICTORY_FRAME_BOUND=1): {role} (thread {}, {} presents): \
         {head}its own code {} + our calls {:.1} ms (list calls {:.1} ms in {:.0}, sampled; submissions {:.2} ms in {:.1}; the \
         present {:.2} ms; descriptor writes {:.1} ms in {:.0}, sampled; fences {:.2} ms, {:.1} polls; the frame clock {:.2} ms; \
         objects and memory made {:.2} ms in {:.2}; guard faults {:.2} ms in {:.2}) + waits {:.1} ms (Reflex's sleep {:.1}, the \
         frame clock {:.1}, our line: the present {:.1} room {:.1} drains {:.1}; a fence: blocking {:.1} by its event {:.1} by \
         its address {:.1}; a value in memory {:.1}; an event or object {:.1}; a sleep {:.1}; the title's condition \
         variables {:.1}; our locks {:.1}; new memory {:.1}) + not running and in no counted wait {}",
        s.id,
        s.presents,
        part(own),
        ms(calls),
        c(Call::List),
        n(Call::List),
        c(Call::Submit),
        n(Call::Submit),
        c(Call::Present),
        c(Call::Desc),
        n(Call::Desc),
        c(Call::Fence),
        s.polls as f64 / per,
        c(Call::Clock),
        c(Call::Made),
        n(Call::Made),
        c(Call::Fault),
        n(Call::Fault),
        ms(waits),
        w(Wait::Reflex),
        w(Wait::ClockSleep),
        w(Wait::LinePresent),
        w(Wait::LineRoom),
        w(Wait::LineDrain),
        w(Wait::FenceBlock),
        w(Wait::FenceEvent),
        w(Wait::FenceAddress),
        w(Wait::Value),
        w(Wait::Object),
        w(Wait::Sleep),
        w(Wait::Cond),
        w(Wait::Lock),
        w(Wait::NewMemory),
        part(idle),
    )
}

/// The path line: the title's first submission of a frame to our present of it beginning (`g_us`, over `g_n` frames),
/// and to the send thread idle in it (`h_us`, over `h_n`); `dropped` is the fence events the handle table had no room for.
fn path_text(g_us: f64, g_n: u64, h_us: f64, h_n: u64, cost_ms: f64, tsc: bool, dropped: u64) -> String {
    let mean = |us: f64, n: u64| if n == 0 { "not seen".to_string() } else { format!("{:.1} ms", us / 1e3 / n as f64) };
    format!(
        "the frame through our threads (VICTORY_FRAME_BOUND=1): the title's first submission -> our present of it \
         began {} ({g_n} presents), -> the send thread idle {} ({h_n} presents); the meter's own cost about {cost_ms:.3} ms a \
         frame (clock: {}); fence events dropped for a full table {dropped}",
        mean(g_us, g_n),
        mean(h_us, h_n),
        if tsc { "the processor's counter" } else { "the system clock" }
    )
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryThreadCycleTime(thread: *mut std::ffi::c_void, cycles: *mut u64) -> i32;
}

/// The processor cycles `QueryThreadCycleTime` counts a microsecond, measured once on a thread of its own that spins
/// for 4 ms five times and keeps the largest ratio (a preempted spin only lowers it); None until the first is done.
fn cycles_per_us() -> Option<f64> {
    /// An f64's bits; 0 until measured.
    static BITS: AtomicU64 = AtomicU64::new(0);
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-frame-bound".into()).spawn(|| {
            use windows_sys::Win32::System::Threading::GetCurrentThread;
            let mut best = 0.0f64;
            for _ in 0..5 {
                let mut before = 0u64;
                let mut after = 0u64;
                let began = Instant::now();
                // SAFETY: the calling thread's pseudo handle and a local to write.
                unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut before) };
                while began.elapsed().as_micros() < 4000 {
                    std::hint::spin_loop();
                }
                let us = began.elapsed().as_secs_f64() * 1e6;
                // SAFETY: as above.
                unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut after) };
                if after > before && us > 0.0 {
                    best = best.max((after - before) as f64 / us);
                    BITS.store(best.to_bits(), Relaxed);
                }
            }
        });
    });
    let v = f64::from_bits(BITS.load(Relaxed));
    (v > 0.0).then_some(v)
}

/// The line's own memory between seconds.
struct State {
    last: Instant,
    per_us: f64,
    tick_ns: f64,
    /// The calls of [`line`] so far, printed or not: a reading is only a second's if the one before it was the line before.
    seq: u64,
    /// By thread: its id, its handle for the running time, the cycles at its last reading and the line of that reading.
    threads: Vec<(u32, usize, u64, u64)>,
    /// Whether the clock ratios were printed.
    told: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The cycles a thread ran since its last reading, which is `seen` (cycles, line): only when that reading was made at
/// the line before `seq` (it then covers the second the line is for), and the counter moved on.
fn cycles_since(seen: Option<(u64, u64)>, seq: u64, cycles: u64) -> Option<u64> {
    let (before, at) = seen?;
    (before > 0 && at.checked_add(1) == Some(seq) && cycles > before).then(|| cycles - before)
}

/// A thread's running time of this line in microseconds, read once a line for each thread, through a handle kept
/// for it. None the first time, after a line it was not read at, or without the cycle ratio.
fn running_of(state: &mut State, id: u32, cycles_us: Option<f64>) -> Option<f64> {
    use windows_sys::Win32::System::Threading::{OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    let at = match state.threads.iter().position(|t| t.0 == id) {
        Some(at) => at,
        None => {
            // SAFETY: a handle to a thread of ours by id; kept for the run.
            let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id) };
            if handle.is_null() {
                return None;
            }
            state.threads.push((id, handle as usize, 0, 0));
            state.threads.len() - 1
        }
    };
    let mut cycles = 0u64;
    // SAFETY: a thread handle of ours and a local to write.
    let ok = unsafe { QueryThreadCycleTime(state.threads[at].1 as *mut std::ffi::c_void, &mut cycles) };
    if ok == 0 {
        return None;
    }
    let entry = &mut state.threads[at];
    let ran = cycles_since(Some((entry.2, entry.3)), state.seq, cycles);
    entry.2 = cycles;
    entry.3 = state.seq;
    ran.zip(cycles_us).map(|(ran, r)| ran as f64 / r)
}

/// The frame-rate line's part of the meter, once a second (`crate::host::Meter::frame`): the title's frame by its
/// threads, and the frame's path through ours. `frames` is the frames since the last line.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let c = clock();
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let now_instant = Instant::now();
    let created = guard.is_none();
    let state = guard.get_or_insert_with(|| {
        // The cost of one clock read, measured here once.
        let before = Instant::now();
        let mut sink = 0u64;
        for _ in 0..1000 {
            sink = sink.wrapping_add(now());
        }
        std::hint::black_box(sink);
        State {
            last: now_instant,
            per_us: if c.tsc { 0.0 } else { 1000.0 },
            tick_ns: before.elapsed().as_nanos() as f64 / 1000.0,
            seq: 0,
            threads: Vec::new(),
            told: false,
        }
    });
    state.seq += 1;
    // The ratio of ticks to microseconds, from the first second, then kept.
    if c.tsc && state.per_us == 0.0 {
        let us = c.epoch.elapsed().as_secs_f64() * 1e6;
        if let Some(r) = ticks_per_us(now().saturating_sub(c.epoch_ticks), us) {
            state.per_us = r;
        }
    }
    let wall_us = now_instant.duration_since(state.last).as_secs_f64() * 1e6;
    state.last = now_instant;
    // The slots of the second, emptied whether or not a line is printed from them, so that a line never divides
    // more than its own second's counts by its own second's length (the first line would hold everything since the
    // meter started, which can be minutes of loading).
    let raws: Vec<Raw> = SLOTS
        .iter()
        .filter(|s| s.owner.load(Relaxed) != 0)
        .map(|s| Raw {
            id: s.owner.load(Relaxed),
            presents: s.presents.swap(0, Relaxed),
            polls: s.polls.swap(0, Relaxed),
            calls: std::array::from_fn(|k| s.calls[k].swap(0, Relaxed)),
            events: std::array::from_fn(|k| s.events[k].swap(0, Relaxed)),
            samples: std::array::from_fn(|k| s.samples[k].swap(0, Relaxed)),
            waits: std::array::from_fn(|k| s.waits[k].swap(0, Relaxed)),
            wait_n: std::array::from_fn(|k| s.wait_n[k].swap(0, Relaxed)),
        })
        .collect();
    let [g, gn, h, hn] = [0, 1, 2, 3].map(|i| PATH[i].swap(0, Relaxed));
    if created || state.per_us <= 0.0 || frames <= 0.0 {
        return;
    }
    let snaps: Vec<Snap> = raws.iter().map(|r| Snap::of(r, state.per_us)).collect();
    // What the meter cost: timed calls and waits at two clock reads and the adds, counted ones (calls not timed, and
    // polls) at a countdown step or a flag load and an add.
    let timed: u64 = raws.iter().map(|r| r.samples.iter().sum::<u64>() + r.wait_n.iter().sum::<u64>()).sum();
    let untimed: u64 = raws.iter().map(|r| r.events.iter().sum::<u64>().saturating_sub(r.samples.iter().sum())).sum();
    let polled: u64 = raws.iter().map(|r| r.polls).sum();
    let cost_ms = (timed as f64 * (2.0 * state.tick_ns + 15.0) + (untimed + polled) as f64) / 1e6 / frames;
    PERIOD.store(next_period(PERIOD.load(Relaxed), cost_ms), Relaxed);
    let seen = raws.len();
    let cycles_us = cycles_per_us();
    if c.tsc && !state.told && let Some(r) = cycles_us {
        state.told = true;
        tracing::info!(
            "the frame bound meter's clocks: {:.1} ticks of the processor's counter a microsecond, {r:.1} cycles of a \
             thread's running time a microsecond",
            state.per_us
        );
    }
    // Each thread's running time, read once for this line (a second reading in the same line would cover a few
    // microseconds, one after a line it was not read at would cover two seconds).
    let running: Vec<Option<f64>> = snaps.iter().map(|s| running_of(state, s.id, cycles_us)).collect();
    let (presenting, recording) = (presenting(&snaps), recording(&snaps));
    let say = |role: &str, at: usize, per: f64| {
        tracing::info!("{}", thread_text(role, &snaps[at], per, wall_us, running[at], seen));
    };
    if let Some(at) = presenting {
        say("the presenting thread", at, snaps[at].presents as f64);
    }
    if let Some(at) = recording {
        say("the busiest recording thread", at, frames);
    }
    tracing::info!(
        "{}",
        path_text(g as f64 / state.per_us, gn, h as f64 / state.per_us, hn, cost_ms, c.tsc, DROPPED.load(Relaxed))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_inside_a_call_is_taken_off_it() {
        assert_eq!(exclusive(1000, 400), 600);
        // A wait longer than the call (clock steps) leaves nothing, not a wrapped number.
        assert_eq!(exclusive(100, 400), 0);
    }

    #[test]
    fn a_sampled_kind_is_scaled_to_all_its_calls() {
        let mut raw = Raw { id: 7, ..Raw::default() };
        // 4 timed calls of 2,000 ticks each, each standing for 64 calls (the ticks are taken already scaled), at
        // 1,000 ticks a microsecond.
        raw.calls[Call::List as usize] = 8000 * 64;
        raw.samples[Call::List as usize] = 4;
        raw.events[Call::List as usize] = 256;
        raw.waits[Wait::Reflex as usize] = 5_000_000;
        let s = Snap::of(&raw, 1000.0);
        assert!((s.calls_us[Call::List as usize] - 512.0).abs() < 1e-9);
        assert_eq!(s.events[Call::List as usize], 256.0);
        assert!((s.waits_us[Wait::Reflex as usize] - 5000.0).abs() < 1e-9);
    }

    #[test]
    fn exact_and_sampled_calls_of_one_kind_are_each_scaled_by_their_own() {
        let mut raw = Raw { id: 7, ..Raw::default() };
        // One exact call of 5,000 ticks and 4 sampled ones of 2,000 ticks standing for 64 each, as the guards add them.
        raw.calls[Call::List as usize] = 5_000 + 4 * 2_000 * 64;
        raw.samples[Call::List as usize] = 5;
        raw.events[Call::List as usize] = 1 + 4 * 64;
        let s = Snap::of(&raw, 1000.0);
        // Not (5,000 + 8,000) * 257 / 5 ticks: the exact call counts once.
        assert!((s.calls_us[Call::List as usize] - 517.0).abs() < 1e-9, "{}", s.calls_us[Call::List as usize]);
        assert_eq!(s.events[Call::List as usize], 257.0);
    }

    /// Runs `f` on a thread of its own, whose thread-locals start clean, and gives back that thread's slot counts.
    fn on_a_thread(f: impl FnOnce() + Send + 'static) -> Raw {
        std::thread::spawn(move || {
            f();
            let s = slot();
            Raw {
                id: s.owner.load(Relaxed),
                presents: s.presents.load(Relaxed),
                polls: s.polls.load(Relaxed),
                calls: std::array::from_fn(|k| s.calls[k].load(Relaxed)),
                events: std::array::from_fn(|k| s.events[k].load(Relaxed)),
                samples: std::array::from_fn(|k| s.samples[k].load(Relaxed)),
                waits: std::array::from_fn(|k| s.waits[k].load(Relaxed)),
                wait_n: std::array::from_fn(|k| s.wait_n[k].load(Relaxed)),
            }
        })
        .join()
        .expect("the thread ran")
    }

    /// Spins until `ticks` have passed.
    fn spin(ticks: u64) {
        let began = now();
        while now() - began < ticks {
            std::hint::spin_loop();
        }
    }

    #[test]
    fn a_wait_inside_a_call_inside_a_wait_is_counted_once_and_taken_off_the_call() {
        let slice = 2_000_000;
        let total = std::sync::Arc::new(AtomicU64::new(0));
        let seen = total.clone();
        let raw = on_a_thread(move || {
            let began = now();
            {
                let _call = call(Call::Submit);
                spin(slice);
                {
                    let _outer = wait(Wait::Lock);
                    spin(slice);
                    {
                        // A wait inside a wait is part of the outer one; a call inside a call adds nothing.
                        let _inner = wait(Wait::Object);
                        let _nested = call(Call::Made);
                        spin(slice);
                    }
                    spin(slice);
                }
                spin(slice);
            }
            seen.store(now() - began, Relaxed);
            // The guards left nothing open: a call after them is timed again.
            assert!(!OPEN.get() && !IN_WAIT.get());
            drop(call(Call::Fence));
        });
        let total = total.load(Relaxed);
        let (lock, object) = (Wait::Lock as usize, Wait::Object as usize);
        assert_eq!(raw.wait_n[lock], 1);
        assert_eq!(raw.wait_n[object], 0);
        assert_eq!(raw.waits[object], 0);
        // The outer wait held three slices.
        assert!(raw.waits[lock] >= 3 * slice, "{}", raw.waits[lock]);
        assert_eq!(raw.samples[Call::Submit as usize], 1);
        assert_eq!(raw.samples[Call::Made as usize], 0);
        assert_eq!(raw.calls[Call::Made as usize], 0);
        // The call's own time is the whole less the wait, so the two make the call's length, which is within the total.
        let own = raw.calls[Call::Submit as usize];
        assert!(own >= 2 * slice, "{own}");
        assert!(own + raw.waits[lock] <= total, "{own} + {} > {total}", raw.waits[lock]);
        assert_eq!(raw.samples[Call::Fence as usize], 1);
    }

    #[test]
    fn a_sampled_call_adds_its_ticks_as_many_times_as_it_stands_for() {
        let slice = 2_000_000;
        let raw = on_a_thread(move || {
            drop({
                let exact = begin(Call::Desc, 1);
                spin(slice);
                exact
            });
            drop({
                let sampled = begin(Call::Desc, 64);
                spin(slice);
                sampled
            });
        });
        let desc = Call::Desc as usize;
        assert_eq!((raw.events[desc], raw.samples[desc]), (65, 2));
        assert!(raw.calls[desc] >= slice + 64 * slice, "{}", raw.calls[desc]);
    }

    #[test]
    fn a_mark_nobody_claimed_adds_nothing_and_leaves_nothing_open() {
        let raw = on_a_thread(|| {
            // A thread with no slot yet is not a title thread.
            assert!(on_title_thread(Call::Fault).start == 0);
            drop(call(Call::Fence));
            let mut unclaimed = on_title_thread(Call::Fault);
            assert!(unclaimed.start != 0);
            spin(1_000);
            drop(unclaimed);
            assert!(!OPEN.get());
            unclaimed = on_title_thread(Call::Fault);
            unclaimed.own();
            drop(unclaimed);
        });
        assert_eq!(raw.events[Call::Fault as usize], 1);
        assert_eq!(raw.samples[Call::Fault as usize], 1);
    }

    #[test]
    fn a_running_time_covers_only_the_line_before() {
        // First reading, or one that was never taken: nothing.
        assert_eq!(cycles_since(None, 5, 900), None);
        assert_eq!(cycles_since(Some((0, 0)), 1, 900), None);
        // Read at the line before: the difference.
        assert_eq!(cycles_since(Some((100, 4)), 5, 300), Some(200));
        // Read at this line already (the same thread twice in one line): nothing, not a few microseconds.
        assert_eq!(cycles_since(Some((100, 5)), 5, 300), None);
        // Read two lines ago (it skipped one): nothing, not two seconds against one second of wall time.
        assert_eq!(cycles_since(Some((100, 3)), 5, 300), None);
        // A counter that did not move.
        assert_eq!(cycles_since(Some((300, 4)), 5, 300), None);
    }

    #[test]
    fn the_busiest_threads_are_chosen() {
        let mut a = Snap { id: 1, presents: 30, ..Snap::default() };
        let mut b = Snap { id: 2, presents: 3, ..Snap::default() };
        let mut c = Snap { id: 3, ..Snap::default() };
        a.events[Call::List as usize] = 10.0;
        a.calls_us[Call::List as usize] = 100.0;
        b.events[Call::List as usize] = 10.0;
        b.calls_us[Call::List as usize] = 300.0;
        c.events[Call::List as usize] = 10.0;
        c.calls_us[Call::List as usize] = 200.0;
        let all = [a, b, c];
        assert_eq!(presenting(&all), Some(0));
        assert_eq!(recording(&all), Some(1));
        assert_eq!(presenting(&[Snap::default()]), None);
        assert_eq!(recording(&[Snap::default()]), None);
    }

    #[test]
    fn the_residual_is_cut_at_zero() {
        // 1 s wall, 400 ms running, 100 ms of it in our calls, 500 ms in counted waits.
        let (own, idle) = split(1e6, Some(4e5), 1e5, 5e5);
        assert_eq!(own, Some(3e5));
        assert_eq!(idle, Some(1e5));
        // Waits that overlap the wall time more than it has leave 0, and calls above the running time leave 0.
        let (own, idle) = split(1e6, Some(4e5), 5e5, 9e5);
        assert_eq!(own, Some(0.0));
        assert_eq!(idle, Some(0.0));
        assert_eq!(split(1e6, None, 1e5, 1e5), (None, None));
    }

    #[test]
    fn the_handle_table_finds_what_was_put_in_it() {
        let t = Handles::new();
        assert!(!t.contains(0x1f4));
        t.insert(0x1f4);
        t.insert(0x1f4);
        // A second handle that lands on the same place goes to the next one.
        let clash = (1..0x10000usize).map(|i| 0x200 + i * 4).find(|&h| Handles::start(h) == Handles::start(0x1f4));
        let clash = clash.expect("some handle lands on the same place");
        t.insert(clash);
        assert!(t.contains(0x1f4));
        assert!(t.contains(clash));
        assert!(!t.contains(0x1f8));
        t.insert(0);
        assert!(!t.contains(0));
        // A full table says no to a handle it dropped, and does not hang.
        for i in 1..=300usize {
            t.insert(i * 8);
        }
        assert!(!t.contains(0xFFFF_0000));
        assert!(!t.insert(0xFFFF_0000));
    }

    #[test]
    fn a_handle_taken_out_is_forgotten_and_its_place_reused() {
        let t = Handles::new();
        let first = 0x1f4usize;
        let clash = (1..0x10000usize).map(|i| 0x200 + i * 4).find(|&h| Handles::start(h) == Handles::start(first));
        let clash = clash.expect("some handle lands on the same place");
        assert!(t.insert(first) && t.insert(clash));
        t.remove(first);
        // The one behind it is still found, past the place left.
        assert!(!t.contains(first));
        assert!(t.contains(clash));
        // Taking out what is not there changes nothing.
        t.remove(0x9990);
        assert!(t.contains(clash));
        // A full table takes a new handle in the place of one taken out.
        let full = Handles::new();
        for i in 1..=256usize {
            assert!(full.insert(i * 8));
        }
        assert!(!full.insert(0x7770_0000));
        full.remove(8 * 40);
        assert!(full.insert(0x7770_0000));
        assert!(full.contains(0x7770_0000));
        assert!(!full.contains(8 * 40));
    }

    #[test]
    fn the_clock_ratio_waits_for_enough_time() {
        assert_eq!(ticks_per_us(3_000_000, 1000.0), None);
        assert_eq!(ticks_per_us(3_000_000_000, 1_000_000.0), Some(3000.0));
        assert_eq!(ticks_per_us(0, 1_000_000.0), None);
    }

    #[test]
    fn sampling_thins_out_only_while_the_meter_is_dear() {
        assert_eq!(next_period(64, 0.05), 64);
        assert_eq!(next_period(64, 0.2), 128);
        assert_eq!(next_period(PERIOD_MOST, 5.0), PERIOD_MOST);
    }

    #[test]
    fn the_line_says_what_it_was_given() {
        let mut s = Snap { id: 42, presents: 30, ..Snap::default() };
        s.calls_us[Call::Submit as usize] = 30_000.0;
        s.events[Call::Submit as usize] = 60.0;
        s.waits_us[Wait::Reflex as usize] = 700_000.0;
        // 1 s wall over 30 presents: 33.3 ms a frame; 120 ms of running in all.
        let text = thread_text("the presenting thread", &s, 30.0, 1e6, Some(1.2e5), 9);
        assert!(text.contains("the presenting thread (thread 42, 30 presents): 33.3 ms present to present"), "{text}");
        assert!(text.contains("its own code 3.0 ms"), "{text}");
        assert!(text.contains("submissions 1.00 ms in 2.0"), "{text}");
        assert!(text.contains("waits 23.3 ms (Reflex's sleep 23.3"), "{text}");
        assert!(text.contains("not running and in no counted wait 6.") || text.contains("not running and in no counted wait 7."), "{text}");
        let none = thread_text("the busiest recording thread", &Snap::default(), 30.0, 1e6, None, 9);
        assert!(none.contains("its own code not measured"), "{none}");
        assert!(none.ends_with("not running and in no counted wait not measured"), "{none}");
        let path = path_text(25_000.0 * 30.0, 30, 31_000.0 * 30.0, 30, 0.0421, true, 0);
        assert!(path.contains("began 25.0 ms (30 presents), -> the send thread idle 31.0 ms (30 presents)"), "{path}");
        assert!(path.contains("0.042 ms a frame"), "{path}");
        assert!(path.ends_with("fence events dropped for a full table 0"), "{path}");
        assert!(path_text(0.0, 0, 0.0, 0, 0.0, false, 3).contains("not seen"));
    }
}
