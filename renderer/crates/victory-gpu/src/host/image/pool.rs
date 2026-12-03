//! A pool of buffers (or anything else of a size) kept by size class, for the
//! stage and stream buffers the image makes every submission.
//!
//! Making a buffer in the card's memory is a driver call that can take
//! milliseconds (the first run measured 0.6 ms a buffer, made 13 times a
//! frame on the submitting thread); a buffer given back after the drawing
//! fence of the submission that used it is as good as new for the next one.
//! The pool does not know what it holds: the caller gives `make`, called with
//! the size class, and nothing is made or dropped under the pool's lock.
//!
//! A request is answered by its own class, else by a kept item of one of the
//! next classes up (a buffer a little larger is as good as one of the exact
//! size), else it is made. A full pool makes room for a class it does not
//! hold by putting out the largest item of another class, so what it keeps
//! follows what is asked for now and not what happened to come back first.
//!
//! Threads: `take` on the thread that needs the buffer (the stages on the
//! submitting thread, the uploads on the capture thread, the merge tables and
//! the streams on whichever thread records: the submitting thread, or the send
//! thread), `give` on the relay thread (when a submission has landed) and the
//! capture thread.

use std::sync::Mutex;

/// The smallest size class.
const SMALLEST: u64 = 64 << 10;

/// A request is answered by a kept item of at most this many times its class.
const UP_TO: u64 = 4;

struct Kept<T> {
    /// Size class and item, oldest first.
    items: Vec<(u64, T)>,
    /// Bytes of all the size classes in `items`.
    bytes: u64,
    /// Items `make` was called for since the last [`Pool::counts`].
    made: u64,
    /// Items given back and not kept, since the last [`Pool::counts`].
    dropped: u64,
    /// Kept items put out to make room for another class, since the last
    /// [`Pool::counts`].
    put_out: u64,
}

/// Items kept by size class, up to `most` bytes in all.
pub(super) struct Pool<T> {
    kept: Mutex<Kept<T>>,
    most: u64,
}

impl<T> Pool<T> {
    /// A pool that keeps at most `most` bytes.
    pub(super) const fn new(most: u64) -> Self {
        Pool {
            kept: Mutex::new(Kept {
                items: Vec::new(),
                bytes: 0,
                made: 0,
                dropped: 0,
                put_out: 0,
            }),
            most,
        }
    }

    /// The size class of a request: the next power of two, 64 KiB at least. A
    /// size with no power of two above it is its own class (nothing is made
    /// for it, `make` refuses).
    pub(super) fn bucket(size: u64) -> u64 {
        size.max(SMALLEST)
            .checked_next_power_of_two()
            .unwrap_or(u64::MAX)
    }

    /// An item of the class of `size`: the one given back last; else the
    /// smallest kept class above it, up to four times the class (given back
    /// last of that class); else what `make` makes (called with the class,
    /// not under the lock). Returns the item's own class with it, which is
    /// what `give` is to be called with.
    pub(super) fn take(&self, size: u64, make: impl FnOnce(u64) -> Option<T>) -> Option<(u64, T)> {
        let class = Self::bucket(size);
        {
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            let at = kept
                .items
                .iter()
                .rposition(|(held, _)| *held == class)
                .or_else(|| {
                    // Newest first, so that of two items of the smallest class
                    // above, the one given back last is the one taken.
                    let ceiling = class.saturating_mul(UP_TO);
                    kept.items
                        .iter()
                        .enumerate()
                        .rev()
                        .filter(|(_, (held, _))| *held > class && *held <= ceiling)
                        .min_by_key(|(_, (held, _))| *held)
                        .map(|(at, _)| at)
                });
            if let Some(at) = at {
                let (held, item) = kept.items.remove(at);
                kept.bytes = kept.bytes.saturating_sub(held);
                return Some((held, item));
            }
            kept.made += 1;
        }
        make(class).map(|item| (class, item))
    }

    /// Gives an item back. An item over half of `most` is never kept (one
    /// buffer must not be the pool). Otherwise, while keeping it would take
    /// the pool past `most`, the largest kept item of another class is put
    /// out; with none of another class left the newcomer is dropped. What is
    /// put out or dropped is let go after the lock.
    pub(super) fn give(&self, size: u64, item: T) {
        let class = Self::bucket(size);
        let mut out: Vec<T> = Vec::new();
        let dropped = {
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if class > self.most / 2 {
                kept.dropped += 1;
                Some(item)
            } else {
                while kept.bytes.saturating_add(class) > self.most {
                    let Some(at) = kept
                        .items
                        .iter()
                        .enumerate()
                        .filter(|(_, (held, _))| *held != class)
                        .max_by_key(|(_, (held, _))| *held)
                        .map(|(at, _)| at)
                    else {
                        break;
                    };
                    let (held, old) = kept.items.remove(at);
                    kept.bytes = kept.bytes.saturating_sub(held);
                    kept.put_out += 1;
                    out.push(old);
                }
                if kept.bytes.saturating_add(class) > self.most {
                    kept.dropped += 1;
                    Some(item)
                } else {
                    kept.bytes += class;
                    kept.items.push((class, item));
                    None
                }
            }
        };
        drop(dropped);
        drop(out);
    }

    /// `[made, dropped, put out]` since the last call, and cleared.
    pub(super) fn counts(&self) -> [u64; 3] {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        [
            std::mem::take(&mut kept.made),
            std::mem::take(&mut kept.dropped),
            std::mem::take(&mut kept.put_out),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_is_the_next_power_of_two_from_64_kib() {
        assert_eq!(Pool::<u32>::bucket(0), 64 << 10);
        assert_eq!(Pool::<u32>::bucket(1), 64 << 10);
        assert_eq!(Pool::<u32>::bucket(64 << 10), 64 << 10);
        assert_eq!(Pool::<u32>::bucket((64 << 10) + 1), 128 << 10);
        assert_eq!(Pool::<u32>::bucket(5 << 20), 8 << 20);
        assert_eq!(Pool::<u32>::bucket((1 << 62) + 1), 1 << 63);
        assert_eq!(Pool::<u32>::bucket(u64::MAX), u64::MAX);
    }

    #[test]
    fn a_given_item_comes_back_for_its_bucket_and_no_other() {
        let pool = Pool::<u32>::new(1 << 30);
        pool.give(100_000, 7);
        // Another class: made, not the kept one.
        let (class, item) = pool
            .take(1 << 20, |class| {
                assert_eq!(class, 1 << 20);
                Some(1)
            })
            .unwrap();
        assert_eq!((class, item), (1 << 20, 1));
        // The same class: the kept one, `make` is not called.
        let (class, item) = pool.take(70_000, |_| panic!("made with one kept")).unwrap();
        assert_eq!((class, item), (128 << 10, 7));
        // Taken once: gone.
        assert_eq!(pool.take(70_000, |_| Some(9)).unwrap().1, 9);
    }

    #[test]
    fn the_last_given_comes_back_first_and_a_failed_make_gives_none() {
        let pool = Pool::<u32>::new(1 << 30);
        pool.give(1, 1);
        pool.give(1, 2);
        assert_eq!(pool.take(1, |_| None).unwrap().1, 2);
        assert_eq!(pool.take(1, |_| None).unwrap().1, 1);
        assert!(pool.take(1, |_| None).is_none());
    }

    #[test]
    fn most_is_kept() {
        // Room for two 64 KiB items.
        let pool = Pool::<u32>::new(128 << 10);
        pool.give(1, 1);
        pool.give(1, 2);
        pool.give(1, 3);
        assert_eq!(pool.kept.lock().unwrap().bytes, 128 << 10);
        assert_eq!(pool.take(1, |_| None).unwrap().1, 2);
        assert_eq!(pool.take(1, |_| None).unwrap().1, 1);
        assert!(pool.take(1, |_| None).is_none());
        assert_eq!(pool.kept.lock().unwrap().bytes, 0);
        // A class that does not fit at all is never kept.
        pool.give(1 << 20, 4);
        assert!(pool.take(1 << 20, |_| None).is_none());
    }

    #[test]
    fn a_full_pool_keeps_a_new_class_and_puts_out_the_largest_other() {
        let pool = Pool::<u32>::new(512 << 10);
        pool.give(1, 1); // 64 KiB
        pool.give(200_000, 2); // 256 KiB
        pool.give(1, 3); // 64 KiB
        pool.give(100_000, 4); // 128 KiB: 512 KiB kept
        assert_eq!(pool.counts(), [0, 0, 0]);
        // Another 128 KiB does not fit: the 256 KiB item goes, not the newcomer.
        pool.give(100_000, 5);
        assert_eq!(pool.counts(), [0, 0, 1]);
        assert_eq!(pool.kept.lock().unwrap().bytes, 384 << 10);
        assert_eq!(pool.take(100_000, |_| None).unwrap().1, 5);
        assert_eq!(pool.take(100_000, |_| None).unwrap().1, 4);
        // The 256 KiB class has nothing kept and nothing above it.
        assert!(pool.take(200_000, |_| None).is_none());
    }

    #[test]
    fn a_pool_full_of_one_class_drops_the_newcomer_of_that_class() {
        let pool = Pool::<u32>::new(128 << 10);
        pool.give(1, 1);
        pool.give(1, 2);
        pool.give(1, 3);
        assert_eq!(pool.counts(), [0, 1, 0]);
    }

    #[test]
    fn nothing_over_half_of_most_is_kept() {
        let pool = Pool::<u32>::new(1 << 20);
        pool.give(600_000, 1); // 1 MiB class
        assert_eq!(pool.counts(), [0, 1, 0]);
        pool.give(500_000, 2); // 512 KiB class: exactly half
        assert_eq!(pool.counts(), [0, 0, 0]);
        assert_eq!(pool.take(500_000, |_| None).unwrap().1, 2);
    }

    #[test]
    fn a_class_two_up_is_taken_and_filed_back_under_its_own_class() {
        let pool = Pool::<u32>::new(1 << 30);
        pool.give(1 << 20, 7);
        // 256 KiB asked, 1 MiB kept: two classes up, taken.
        let (class, item) = pool.take(200_000, |_| panic!("made with one kept")).unwrap();
        assert_eq!((class, item), (1 << 20, 7));
        assert_eq!(pool.counts(), [0, 0, 0]);
        pool.give(class, item);
        // It is a 1 MiB item again, not a 256 KiB one.
        assert_eq!(pool.take(1 << 20, |_| None).unwrap(), (1 << 20, 7));
        // Of two classes above the request the smaller is taken.
        pool.give(1 << 20, 1);
        pool.give(512 << 10, 2);
        assert_eq!(pool.take(200_000, |_| None).unwrap(), (512 << 10, 2));
    }

    #[test]
    fn a_class_eight_up_is_made_and_four_up_is_taken() {
        let pool = Pool::<u32>::new(1 << 30);
        pool.give(8 << 20, 7);
        assert_eq!(pool.take(1 << 20, |_| Some(9)).unwrap(), (1 << 20, 9));
        assert_eq!(pool.counts(), [1, 0, 0]);
        pool.give(4 << 20, 5);
        assert_eq!(pool.take(1 << 20, |_| panic!("made")).unwrap(), (4 << 20, 5));
    }

    #[test]
    fn counts_are_read_and_cleared() {
        let pool = Pool::<u32>::new(128 << 10);
        assert!(pool.take(1, |_| Some(1)).is_some());
        pool.give(1 << 20, 2);
        assert_eq!(pool.counts(), [1, 1, 0]);
        assert_eq!(pool.counts(), [0, 0, 0]);
    }

    /// The first run's shape: one big item kept, then one small size asked
    /// for again and again. Made once, never again.
    #[test]
    fn a_big_item_does_not_make_a_small_size_be_made_every_time() {
        let pool = Pool::<u32>::new(512 << 20);
        pool.give(256 << 20, 1);
        for _ in 0..1000 {
            let (class, item) = pool.take(4 << 20, |_| Some(2)).unwrap();
            pool.give(class, item);
        }
        assert_eq!(pool.counts()[0], 1);
    }
}
