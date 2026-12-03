//! The gate: the order of captures of title memory and landings of shader
//! writes into it.
//!
//! One mutex holds `issued`, the number of the last capture enqueued, the
//! landings' counters, and `landed`, the items (streams) of landings begun and
//! not yet applied to the twins, in landing order. No thread holds the mutex
//! over a store into title memory or over a wait: it is held for a few loads
//! and stores and one channel push.
//!
//! - A capture is enqueued under the lock ([`Gate::issue`]): it takes
//!   everything on `landed` and numbers itself. If a landing is open
//!   (`in_landing`) the job also carries that landing's number, and the capture
//!   thread calls [`Gate::wait_landing`] with it before it reads a byte.
//! - A landing ([`Gate::landing`]) opens under the lock: it counts itself,
//!   notes `issued` and pushes its items on `landed`. It then waits, with the
//!   lock let go, for the copy fence to reach the noted number, writes title
//!   memory, and closes under the lock (`landed_through`, notify).
//!
//! Why the order holds. A capture issued before a landing opened has a number
//! at most the noted one, and the landing writes only after the copy fence
//! reached it: that capture read title memory before the writes, and did not
//! take the landing's items (they were pushed after its issue). A capture
//! issued after the landing opened takes the items (or finds them taken by an
//! earlier such capture, whose prelude is ahead of its own), and its job waits
//! for the landing to close before it reads: jobs run in order on one thread,
//! so every later capture reads after the writes too. So every item a capture
//! took was written before that capture read title memory, and any other
//! after. There is no cycle: the relay waits only for captures issued before
//! its landing opened, which wait only for landings that closed (one relay,
//! one landing at a time).
//!
//! - [`Gate::take_landed`] gives nothing while a landing is open: its items
//!   are on the list but not written yet, and wait for the next capture or
//!   submission.
//! - [`Gate::wait_issued`] is for the submitting thread before it writes title
//!   memory itself: the capture still on the copy queue must be done reading.
//!
//! Threads: `issue`, `take_landed` and `wait_issued` run on the submitting
//! thread, `landing` on the relay thread, `wait_landing` on the capture thread.
//!
//! No bytes of the title are here: the gate holds numbers and handles.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

/// What the gate asks of the copy queue: how far it has got, and a way to
/// wait until it has got to a number.
pub(in crate::host) trait Clock {
    /// The last capture number the copy queue has finished.
    fn reached(&self) -> u64;
    /// Returns when `reached() >= value`.
    fn wait(&self, value: u64);
}

struct State<T> {
    /// The number of the last capture enqueued.
    issued: u64,
    /// Landings begun.
    landings: u64,
    /// Landings ended: the number of the last landing whose writes are done.
    landed_through: u64,
    /// Whether a landing is begun and not ended (`landings > landed_through`).
    in_landing: bool,
    /// Items of landings begun and not yet taken by a capture, in landing
    /// order.
    landed: Vec<T>,
}

/// See the module doc.
pub(in crate::host) struct Gate<T> {
    state: Mutex<State<T>>,
    /// Notified when a landing ends ([`Gate::wait_landing`]).
    ended: Condvar,
    /// Mirrors "`landed` is not empty", so [`Gate::take_landed`] is one load
    /// when there is nothing. Written only under the lock.
    any: AtomicBool,
}

impl<T> Gate<T> {
    pub(in crate::host) const fn new() -> Self {
        Gate {
            state: Mutex::new(State {
                issued: 0,
                landings: 0,
                landed_through: 0,
                in_landing: false,
                landed: Vec::new(),
            }),
            ended: Condvar::new(),
            any: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        // A panic of another thread while it held the lock leaves numbers and a
        // list, both whole: go on with them.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Enqueues a capture. Under the lock: takes `landed`, numbers the capture
    /// (`issued + 1`) and calls `enqueue` with the number and the number of the
    /// open landing (0 when none is open), so no landing can open between the
    /// number being given and the job being on its way. When the second number
    /// is not 0 the job must make the capture thread call
    /// [`Gate::wait_landing`] with it before it reads title memory.
    ///
    /// `enqueue` must do no more than hand the job to a channel. It returns
    /// whether the job is on its way (the capture thread is there and took
    /// it). On `false` nothing will ever move the clock to the number, so it is
    /// given back in the same hold of the lock (no landing can have seen it)
    /// and the items go back on `landed`: `None` is returned and the gate is as
    /// it was. Otherwise the number and the items taken. Submitting thread.
    pub(in crate::host) fn issue(
        &self,
        enqueue: impl FnOnce(u64, u64) -> bool,
    ) -> Option<(u64, Vec<T>)> {
        let mut state = self.lock();
        let taken = std::mem::take(&mut state.landed);
        let number = state.issued + 1;
        let after = if state.in_landing { state.landings } else { 0 };
        // A panic of `enqueue` unwinds before `issued` is raised, so a number
        // that never reached the queue is never left behind either.
        if !enqueue(number, after) {
            state.landed = taken;
            self.any.store(!state.landed.is_empty(), Ordering::Release);
            return None;
        }
        state.issued = number;
        self.any.store(false, Ordering::Release);
        Some((number, taken))
    }

    /// Takes `landed` alone, for a submission with nothing to capture. No lock
    /// is taken when nothing is there; nothing is given while a landing is
    /// open (its items are not written yet). Submitting thread.
    pub(in crate::host) fn take_landed(&self) -> Vec<T> {
        if !self.any.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut state = self.lock();
        if state.in_landing {
            return Vec::new();
        }
        self.any.store(false, Ordering::Release);
        std::mem::take(&mut state.landed)
    }

    /// Writes into title memory (`write`) while no capture is in flight, and
    /// puts `items` on `landed` when it begins. Relay thread.
    ///
    /// Under the lock: opens the landing, notes `issued` and pushes the items.
    /// With the lock let go: waits for the clock to reach the noted number,
    /// then calls `write`. Under the lock again: closes the landing and wakes
    /// [`Gate::wait_landing`]. Captures issued after the landing opened do not
    /// stand in its way; their jobs stand behind it.
    pub(in crate::host) fn landing<R>(
        &self,
        clock: &dyn Clock,
        items: Vec<T>,
        write: impl FnOnce() -> R,
    ) -> R {
        let noted = {
            let mut state = self.lock();
            state.landings += 1;
            state.in_landing = true;
            if !items.is_empty() {
                state.landed.extend(items);
                self.any.store(true, Ordering::Release);
            }
            state.issued
        };
        if clock.reached() < noted {
            clock.wait(noted);
        }
        // A panic of `write` must not leave the landing open: the capture
        // thread would wait for it for ever.
        let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(write));
        {
            let mut state = self.lock();
            state.in_landing = false;
            state.landed_through = state.landings;
        }
        self.ended.notify_all();
        match written {
            Ok(written) => written,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Returns when the landings begun up to number `after` have ended: the
    /// capture thread calls it before it reads title memory for a capture
    /// issued during a landing. Capture thread.
    pub(in crate::host) fn wait_landing(&self, after: u64) {
        let mut state = self.lock();
        while state.landed_through < after {
            state = self.ended.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Returns when the last capture issued so far has been read by the copy
    /// queue: before the submitting thread writes title memory itself (a copy
    /// done on the CPU), so the capture on the queue cannot read what it wrote.
    /// Submitting thread.
    pub(in crate::host) fn wait_issued(&self, clock: &dyn Clock) {
        let issued = self.lock().issued;
        if clock.reached() < issued {
            clock.wait(issued);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Condvar};
    use std::time::Duration;

    /// A copy queue made of a number and a condition variable.
    struct TestClock {
        done: Mutex<u64>,
        moved: Condvar,
    }

    impl TestClock {
        fn new() -> Self {
            TestClock {
                done: Mutex::new(0),
                moved: Condvar::new(),
            }
        }
        fn advance_to(&self, value: u64) {
            let mut done = self.done.lock().unwrap();
            *done = (*done).max(value);
            self.moved.notify_all();
        }
    }

    impl Clock for TestClock {
        fn reached(&self) -> u64 {
            *self.done.lock().unwrap()
        }
        fn wait(&self, value: u64) {
            let mut done = self.done.lock().unwrap();
            while *done < value {
                done = self.moved.wait(done).unwrap();
            }
        }
    }

    /// A landing never writes while a capture reads, and a capture never reads
    /// while a landing writes: a capture thread honouring `wait_landing`
    /// finishes each capture some time after it was enqueued, a landing thread
    /// writes in between. The writer finds every capture numbered at most the
    /// last one enqueued before its landing began finished (the clock at that
    /// number) and none reading; each capture finds no landing writing when it
    /// reads.
    #[test]
    fn a_landing_never_writes_while_a_capture_is_in_flight() {
        const ROUNDS: u64 = 1_000;
        let gate = Arc::new(Gate::<u32>::new());
        let clock = Arc::new(TestClock::new());
        // The number of the last capture enqueued, set by `enqueue` under the
        // gate's lock; the lander reads it just before its landing, so it is
        // never above the number the landing notes.
        let mirror = Arc::new(AtomicU64::new(0));
        // True while the capture thread reads, and while the lander writes.
        let reading = Arc::new(AtomicBool::new(false));
        let writing = Arc::new(AtomicBool::new(false));
        let (jobs, work) = channel::<(u64, u64)>();

        let capture_thread = {
            let (gate, clock, reading, writing) = (
                gate.clone(),
                clock.clone(),
                reading.clone(),
                writing.clone(),
            );
            std::thread::spawn(move || {
                for (number, after) in work {
                    if after != 0 {
                        gate.wait_landing(after);
                    }
                    reading.store(true, Ordering::SeqCst);
                    assert!(
                        !writing.load(Ordering::SeqCst),
                        "capture {number} reads with a landing writing"
                    );
                    std::thread::yield_now();
                    assert!(
                        !writing.load(Ordering::SeqCst),
                        "capture {number} read with a landing writing"
                    );
                    reading.store(false, Ordering::SeqCst);
                    clock.advance_to(number);
                }
            })
        };
        let landing_thread = {
            let (gate, clock, mirror) = (gate.clone(), clock.clone(), mirror.clone());
            let (reading, writing) = (reading.clone(), writing.clone());
            std::thread::spawn(move || {
                for i in 0..ROUNDS {
                    let before = mirror.load(Ordering::Acquire);
                    let checked = gate.landing(&*clock, vec![i as u32], || {
                        assert!(
                            clock.reached() >= before,
                            "written with a capture in flight"
                        );
                        writing.store(true, Ordering::SeqCst);
                        assert!(
                            !reading.load(Ordering::SeqCst),
                            "written while a capture reads"
                        );
                        std::thread::yield_now();
                        writing.store(false, Ordering::SeqCst);
                        true
                    });
                    assert!(checked);
                }
            })
        };
        let mut taken_all = Vec::new();
        for _ in 0..ROUNDS {
            let (_, taken) = gate
                .issue(|number, after| {
                    mirror.store(number, Ordering::Release);
                    jobs.send((number, after)).is_ok()
                })
                .expect("the capture thread is there");
            taken_all.extend(taken);
            std::thread::yield_now();
        }
        drop(jobs);
        capture_thread.join().unwrap();
        landing_thread.join().unwrap();
        // Whatever the captures did not take is still there, in order, and
        // nothing was lost or doubled.
        taken_all.extend(gate.take_landed());
        let expected: Vec<u32> = (0..ROUNDS as u32).collect();
        assert_eq!(taken_all, expected);
    }

    /// What was taken is gone afterwards, and comes in landing order.
    #[test]
    fn a_taken_list_is_empty_afterwards_and_in_landing_order() {
        let gate = Gate::<u32>::new();
        let clock = TestClock::new();
        assert!(gate.take_landed().is_empty());
        gate.landing(&clock, vec![1, 2], || ());
        gate.landing(&clock, vec![3], || ());
        gate.landing(&clock, Vec::new(), || ());
        assert_eq!(gate.take_landed(), vec![1, 2, 3]);
        assert!(gate.take_landed().is_empty());
        gate.landing(&clock, vec![4], || ());
        let (number, taken) = gate.issue(|_, _| true).unwrap();
        assert_eq!((number, taken), (1, vec![4]));
        let (number, taken) = gate.issue(|_, _| true).unwrap();
        assert_eq!((number, taken), (2, Vec::new()));
        assert!(gate.take_landed().is_empty());
    }

    /// A capture that did not reach the queue leaves no number and no lost
    /// items: the next capture takes the number and what was landed.
    #[test]
    fn a_capture_that_did_not_leave_gives_back_its_number_and_items() {
        let gate = Gate::<u32>::new();
        let clock = TestClock::new();
        gate.landing(&clock, vec![1, 2], || ());
        assert!(gate.issue(|number, _| number == 0).is_none());
        // Nothing waits for number 1, and the landing still works.
        gate.wait_issued(&clock);
        gate.landing(&clock, vec![3], || ());
        let (number, taken) = gate.issue(|_, _| true).unwrap();
        assert_eq!((number, taken), (1, vec![1, 2, 3]));
    }

    /// `wait_issued` returns only when the clock has reached the number read.
    #[test]
    fn wait_issued_returns_only_when_the_clock_reached_the_value_read() {
        let gate = Arc::new(Gate::<u32>::new());
        let clock = Arc::new(TestClock::new());
        // Nothing issued: no wait.
        gate.wait_issued(&*clock);
        gate.issue(|_, _| true).unwrap();
        gate.issue(|_, _| true).unwrap();
        let returned = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (gate, clock, returned) = (gate.clone(), clock.clone(), returned.clone());
            std::thread::spawn(move || {
                gate.wait_issued(&*clock);
                returned.store(true, Ordering::Release);
            })
        };
        clock.advance_to(1);
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !returned.load(Ordering::Acquire),
            "returned with the clock at 1 of 2"
        );
        clock.advance_to(2);
        waiter.join().unwrap();
        assert!(returned.load(Ordering::Acquire));
    }

    /// A landing whose `write` stands until the test lets it go: the thread
    /// that runs it, the message that says the write has begun, and the sender
    /// that lets it end.
    fn landing_standing(
        gate: &Arc<Gate<u32>>,
        clock: &Arc<TestClock>,
        items: Vec<u32>,
    ) -> (std::thread::JoinHandle<()>, Receiver<()>, Sender<()>) {
        let (inside_tx, inside_rx) = channel::<()>();
        let (go_tx, go_rx) = channel::<()>();
        let lander = {
            let (gate, clock) = (gate.clone(), clock.clone());
            std::thread::spawn(move || {
                gate.landing(&*clock, items, || {
                    inside_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                });
            })
        };
        (lander, inside_rx, go_tx)
    }

    /// `issue` returns while a landing's `write` stands, and with the number
    /// of that landing.
    #[test]
    fn issue_returns_while_a_landings_write_stands() {
        let gate = Arc::new(Gate::<u32>::new());
        let clock = Arc::new(TestClock::new());
        let (lander, inside, go) = landing_standing(&gate, &clock, Vec::new());
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        // The issue runs on a thread of its own so a lock held over the write
        // fails the test instead of hanging it.
        let (issued_tx, issued_rx) = channel();
        let issuer = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                let mut seen = 0;
                let got = gate.issue(|_, after| {
                    seen = after;
                    true
                });
                issued_tx.send((got, seen)).unwrap();
            })
        };
        let (got, after) = issued_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("issue waited for the landing's write");
        assert_eq!(got.map(|(number, _)| number), Some(1));
        assert_eq!(after, 1);
        go.send(()).unwrap();
        lander.join().unwrap();
        issuer.join().unwrap();
        // The landing ended: the next capture carries no landing.
        let mut after = 7;
        gate.issue(|_, a| {
            after = a;
            true
        })
        .unwrap();
        assert_eq!(after, 0);
    }

    /// `take_landed` gives nothing during a landing, and the landing's items
    /// after it.
    #[test]
    fn take_landed_gives_nothing_during_a_landing_and_the_items_after_it() {
        let gate = Arc::new(Gate::<u32>::new());
        let clock = Arc::new(TestClock::new());
        let (lander, inside, go) = landing_standing(&gate, &clock, vec![7, 8]);
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(gate.take_landed().is_empty());
        assert!(gate.take_landed().is_empty());
        go.send(()).unwrap();
        lander.join().unwrap();
        assert_eq!(gate.take_landed(), vec![7, 8]);
        assert!(gate.take_landed().is_empty());
    }

    /// A capture issued during a landing gets that landing's items and its
    /// number; one issued after it ended gets 0 and nothing. `wait_landing`
    /// returns only when the landing has ended.
    #[test]
    fn a_capture_issued_during_a_landing_gets_its_items_and_its_number() {
        let gate = Arc::new(Gate::<u32>::new());
        let clock = Arc::new(TestClock::new());
        // Before any landing: 0.
        let mut after = 7;
        gate.issue(|_, a| {
            after = a;
            true
        })
        .unwrap();
        assert_eq!(after, 0);
        // The clock reaches that capture, so the landing is free to write.
        clock.advance_to(1);

        let (lander, inside, go) = landing_standing(&gate, &clock, vec![5]);
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut after = 0;
        let (number, taken) = gate
            .issue(|_, a| {
                after = a;
                true
            })
            .unwrap();
        assert_eq!((number, taken, after), (2, vec![5], 1));

        // The capture thread's wait stands until the landing ends.
        let returned = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (gate, returned) = (gate.clone(), returned.clone());
            std::thread::spawn(move || {
                gate.wait_landing(1);
                returned.store(true, Ordering::Release);
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !returned.load(Ordering::Acquire),
            "wait_landing returned with the landing open"
        );
        go.send(()).unwrap();
        lander.join().unwrap();
        waiter.join().unwrap();
        assert!(returned.load(Ordering::Acquire));

        // After the landing ended: 0, and the items are gone.
        let mut after = 7;
        let (number, taken) = gate
            .issue(|_, a| {
                after = a;
                true
            })
            .unwrap();
        assert_eq!((number, taken, after), (3, Vec::new(), 0));
        // A wait for a landing that already ended returns at once.
        gate.wait_landing(1);
    }
}
