//! The ring of capture slots: the stage buffers, the capture thread, the copy
//! list and the copy fence behind `capture` and `give_back` (frame-build P6).
//!
//! Where the bytes are, and the hops this file makes (AGENTS.md, "Know your
//! copies"):
//!
//! 1. Title memory (PC). The title's CPU writes it.
//! 2. A run that lies in a part of our view that is open (`source::of`) is
//!    copied by the copy queue straight out of that buffer into the stage:
//!    one bus crossing, no CPU copy.
//! 3. A run with no opened part (private memory, a part not open yet, a run
//!    outside what was opened) is read into upload memory by one
//!    `copy_mapped` on the capture thread, then copied from there into the
//!    stage by the same list: one CPU copy, off the submitting thread, and
//!    one bus crossing.
//! 4. The stage (card memory) is read by the merge, card to card, in a list of
//!    the drawing queue that waits for `captured` to reach the capture's
//!    number (`submit.rs`, frame-build P8).
//!
//! Threads. [`capture`] runs on the submitting thread, under the submission
//! lock, and does only what must be ordered with the submission: it checks the
//! runs, lays them out in the stage, takes the stage from its pool and hands
//! the job (the runs as title addresses) to the capture thread under the gate
//! (`GATE.issue`). The first run measured the rest of it, done there, at 9 to
//! 18 ms a frame (a buffer made 13 times a frame, 859 runs resolved): none
//! of it is the submitting thread's. The capture thread
//! (`victory-image-capture`) resolves where each run is read from (while it
//! holds `crate::watch::title_memory_reading()`), takes its upload slot and
//! copy list from what it has kept, does the memcpys, records and executes
//! the copy list and signals the fence, one job at a time in the order sent:
//! a capture's number is the order of its read of title memory against every
//! landing (`gate.rs`). [`give_back`] runs on the thread that learns the
//! merging submission has landed.

use std::collections::VecDeque;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::pool::Pool;
use super::queue::CopyQueue;
use super::{GATE, STATS, Stream, source, stat};
use crate::host::{Host, Prelude, fail, name};
use crate::shadow::{ImageRun, Shadow};

/// The stage buffers kept for reuse: card memory, 512 MiB at most (256 MiB in
/// the first run).
static STAGES: Pool<ID3D12Resource> = Pool::new(512 << 20);
/// The upload slots kept for reuse (a mapped buffer and its address): 256 MiB
/// at most (64 MiB in the first run).
static UPLOADS: Pool<(ID3D12Resource, usize)> = Pool::new(256 << 20);

/// Copy lists made by the capture thread, for the tests: a capture whose
/// predecessors have finished makes none.
#[cfg(test)]
static LISTS_MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the capture thread takes: the stage and where its runs are, so it
/// touches no state of the submitting thread.
struct Job {
    number: u64,
    /// The landing that was open when the capture was issued (0 when none): the
    /// capture thread waits for it to end before it reads title memory
    /// (`Gate::wait_landing`).
    after_landing: u64,
    stage: ID3D12Resource,
    /// Title address, offset in the stage, bytes: one per run, in plan order.
    runs: Vec<(usize, u64, u64)>,
}

/// One capture, as the submission holds it until its merge has landed.
pub(in crate::host) struct Capture {
    /// The number the copy fence reaches when the stage is complete.
    pub number: u64,
    /// Card memory the runs were copied into, in plan order.
    pub stage: ID3D12Resource,
    /// Per copy of the plan, per run: bytes into the stage.
    pub offsets: Vec<Vec<u64>>,
    /// The stage's size (a pool bucket).
    stage_bytes: u64,
}

/// One piece of a run, where its bytes come from.
enum Piece {
    /// Out of a buffer of ours placed over an opened part of our view.
    Card {
        source: ID3D12Resource,
        at: u64,
        stage: u64,
        len: u64,
    },
    /// By memcpy from title memory, then out of the upload slot.
    Memory { title: usize, stage: u64, len: u64 },
}

/// Adds a piece to `pieces`, joined to the last one when the two are one
/// stretch of the same source and of the stage (the cut at every 64 KiB line
/// of title memory would otherwise be one copy command each).
fn push(pieces: &mut Vec<Piece>, piece: Piece) {
    match (pieces.last_mut(), &piece) {
        (
            Some(Piece::Card {
                source: s0,
                at: a0,
                stage: g0,
                len: l0,
            }),
            Piece::Card {
                source: s1,
                at: a1,
                stage: g1,
                len: l1,
            },
        ) if s0.as_raw() == s1.as_raw() && *a0 + *l0 == *a1 && *g0 + *l0 == *g1 => {
            *l0 += *l1;
        }
        (
            Some(Piece::Memory {
                title: t0,
                stage: g0,
                len: l0,
            }),
            Piece::Memory {
                title: t1,
                stage: g1,
                len: l1,
            },
        ) if *t0 + *l0 as usize == *t1 && *g0 + *l0 == *g1 => {
            *l0 += *l1;
        }
        _ => pieces.push(piece),
    }
}

/// Lays runs out one after the other in the stage, in order: the offset of
/// each, per copy and per run, and the total. Every length must be a multiple
/// of 4 and not 0 (the merge reads dwords); `None` otherwise or on overflow.
fn layout(lens: &[Vec<usize>]) -> Option<(Vec<Vec<u64>>, u64)> {
    let mut total: u64 = 0;
    let mut offsets = Vec::with_capacity(lens.len());
    for runs in lens {
        let mut of_copy = Vec::with_capacity(runs.len());
        for &len in runs {
            if len == 0 || !len.is_multiple_of(4) {
                return None;
            }
            of_copy.push(total);
            total = total.checked_add(len as u64)?;
        }
        offsets.push(of_copy);
    }
    Some((offsets, total))
}

/// The capture thread's way in; set once by [`start`].
static SENDER: OnceLock<Sender<Job>> = OnceLock::new();

/// Starts the capture thread. Called by the start thread once the copy queue
/// is made (`image::start`); `false` if the thread could not be made, and the
/// image stays off.
pub(super) fn start(queue: &'static CopyQueue) -> bool {
    if SENDER.get().is_some() {
        return true;
    }
    let (sender, receiver) = std::sync::mpsc::channel::<Job>();
    let spawned = std::thread::Builder::new()
        .name("victory-image-capture".into())
        .spawn(move || capture_thread(queue, receiver));
    match spawned {
        Ok(_) => SENDER.set(sender).is_ok() || SENDER.get().is_some(),
        Err(e) => {
            tracing::warn!(error = %e, "no capture thread for the image: it stays off");
            false
        }
    }
}

/// Checks the runs of `plan`, lays them out in the stage and enqueues the
/// capture under the gate. Submitting thread, under the submission lock. Where
/// each run is read from is resolved later, by the capture thread.
///
/// `plan`: per copy, the runs of it that are stale (`Shadow::image_stale`).
/// Returns the capture and the streams that were on the gate's list when its
/// number was given (landings written before this capture reads title memory:
/// the prelude applies them). `None`: nothing to capture, a run that does not
/// lie in its copy, or the capture thread is not there; the gate is as it was
/// and the caller calls `Shadow::image_untaken` with the runs it gave.
///
/// A stage that cannot be made ends the run ([`fail`]): an imaged copy has no
/// other way up. (A list or an upload slot that cannot be made ends it too, on
/// the capture thread.)
pub(in crate::host) fn capture(
    host: &Host,
    plan: &[(Arc<Shadow>, Vec<ImageRun>)],
) -> Option<(Capture, Vec<Arc<Stream>>)> {
    // Each run as a stretch of title memory: its address and length.
    let mut spans: Vec<Vec<(usize, usize)>> = Vec::with_capacity(plan.len());
    for (shadow, runs) in plan {
        let (start, bytes) = shadow.span();
        let mut of_copy = Vec::with_capacity(runs.len());
        for run in runs {
            // The runs came from the copy's own walk; one that does not lie
            // in the copy is a bug upstream, and nothing is read from it.
            let inside = run
                .at
                .checked_add(run.len)
                .is_some_and(|end| end as u64 <= bytes);
            // The merge pairs stage dwords with the copy's dwords at `at`.
            if !inside || !run.at.is_multiple_of(4) {
                tracing::warn!(
                    at = run.at,
                    len = run.len,
                    bytes,
                    "a run of an imaged copy lies outside it: the capture is not made"
                );
                return None;
            }
            of_copy.push((start as usize + run.at, run.len));
        }
        spans.push(of_copy);
    }
    enqueue(host, &spans)
}

/// [`capture`] over title addresses. Kept apart so the tests can capture from
/// memory of their own.
///
/// What this thread does, and nothing else: the layout, the stage from its
/// pool (a buffer is made here only when the pool holds nothing near the
/// size), and the gate. No list, no upload slot, no lookup of where a run is
/// read from: those are the capture thread's.
fn enqueue(host: &Host, spans: &[Vec<(usize, usize)>]) -> Option<(Capture, Vec<Arc<Stream>>)> {
    // 1. The layout: one run after the other, in plan order.
    let lens: Vec<Vec<usize>> = spans
        .iter()
        .map(|runs| runs.iter().map(|r| r.1).collect())
        .collect();
    let (offsets, total) = layout(&lens).or_else(|| {
        tracing::warn!(
            "a run of an imaged copy is empty or not on 4 bytes: the capture is not made"
        );
        None
    })?;
    if total == 0 {
        return None;
    }
    // The stage, in the card's memory, a bucket of the pool. A stage is named
    // when it is made, not each time it is taken.
    let Some((stage_bytes, stage)) = STAGES.take(total, |class| {
        let buffer = host.uav_buffer(class)?;
        name(&buffer, || "victory: the image's stage".into());
        Some(buffer)
    }) else {
        fail(format_args!(
            "no stage buffer of {total} bytes for the image's capture"
        ));
    };
    // The runs for the capture thread: title address, offset in the stage,
    // bytes.
    let mut runs: Vec<(usize, u64, u64)> =
        Vec::with_capacity(spans.iter().map(|of_copy| of_copy.len()).sum());
    for (copy, of_copy) in spans.iter().enumerate() {
        for (run, &(title, len)) in of_copy.iter().enumerate() {
            runs.push((title, offsets[copy][run], len as u64));
        }
    }
    let count = runs.len() as u64;

    // 2. Under the gate: the number is given and the job is on its way
    // before any landing can be written.
    let mut capture = Capture {
        number: 0,
        stage: stage.clone(),
        offsets,
        stage_bytes,
    };
    let job = Job {
        number: 0,
        after_landing: 0,
        stage,
        runs,
    };
    let gating = Instant::now();
    let issued = GATE.issue(move |number, after_landing| {
        let job = Job {
            number,
            after_landing,
            ..job
        };
        SENDER.get().is_some_and(|sender| sender.send(job).is_ok())
    });
    STATS[stat::US_ISSUE].fetch_add(gating.elapsed().as_micros() as u64, Relaxed);
    let Some((number, landed)) = issued else {
        // The gate is as it was; what was taken goes back.
        give_back(capture);
        return None;
    };
    capture.number = number;
    STATS[stat::CAPTURES].fetch_add(1, Relaxed);
    STATS[stat::RUNS].fetch_add(count, Relaxed);
    Some((capture, landed))
}

/// Puts a capture's stage back in its pool. The caller calls it only when the
/// submission that merged from the capture has landed (its drawing fence
/// passed), so no shader reads the stage. The copy list and the upload slot
/// are the capture thread's: it reuses them once the copy fence has passed
/// the capture.
pub(in crate::host) fn give_back(capture: Capture) {
    let Capture {
        stage, stage_bytes, ..
    } = capture;
    STAGES.give(stage_bytes, stage);
}

/// What the stage and upload pools made, dropped and put out since the last
/// call, cleared: `[stages, upload slots]`, each `[made, dropped, put out]`.
pub(super) fn pool_counts() -> [[u64; 3]; 2] {
    [STAGES.counts(), UPLOADS.counts()]
}

/// What the capture thread keeps between jobs. Jobs run in number order on
/// that thread, so each queue below is in number order too and only its front
/// is ever ready.
#[derive(Default)]
struct Lane {
    /// Copy lists, each with the number of the job that last used it: free to
    /// be reset once the copy fence has passed that number.
    lists: VecDeque<(u64, Prelude)>,
    /// Upload slots in use: the number of the job, the buffer, its mapping and
    /// its pool class. Given back to `UPLOADS` once the copy fence has passed
    /// the number (the copy out of the slot is done).
    slots: VecDeque<(u64, ID3D12Resource, usize, u64)>,
    /// Scratch of a job, cleared at its start: where each run comes from.
    pieces: Vec<Piece>,
    /// Source, offset in it, offset in the stage, bytes.
    copies: Vec<(ID3D12Resource, u64, u64, u64)>,
    /// Title address, offset in the upload slot, bytes.
    memcpys: Vec<(usize, u64, u64)>,
}

/// The capture thread, `victory-image-capture`: one job at a time, in the
/// order sent. A job that cannot be done ends the run: its number would
/// never be signalled and the merge waits for it.
fn capture_thread(queue: &'static CopyQueue, jobs: Receiver<Job>) {
    let mut lane = Lane::default();
    for job in jobs {
        let number = job.number;
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(queue, &mut lane, job)
        }));
        match done {
            Ok(Ok(())) => {}
            Ok(Err(e)) => fail(format_args!("the image's capture {number} failed ({e})")),
            Err(_) => fail(format_args!(
                "the image's capture thread panicked in capture {number}"
            )),
        }
    }
}

/// One job, on the capture thread: where each run is read from, the upload
/// slot, the memcpys, then the copy list, then the fence. Hops: title memory
/// -> upload slot (CPU, only the runs with no opened part), then upload slot
/// or opened part -> stage (the bus).
fn run(queue: &CopyQueue, lane: &mut Lane, job: Job) -> windows::core::Result<()> {
    let Job {
        number,
        after_landing,
        stage,
        runs,
    } = job;
    // A capture issued while a landing was open reads after that landing's
    // writes (`gate.rs`). Nothing of the job is touched before it.
    if after_landing != 0 {
        let waiting = Instant::now();
        GATE.wait_landing(after_landing);
        STATS[stat::US_AFTER_LANDING].fetch_add(waiting.elapsed().as_micros() as u64, Relaxed);
    }
    let Some(host) = crate::host::host_made() else {
        fail(format_args!(
            "the image's capture {number} has no host to take its copy list and upload slot from"
        ));
    };
    // What the copy queue has finished: the slots and the list of those
    // captures are free.
    // SAFETY: a plain query of a live fence.
    let finished = unsafe { queue.captured.GetCompletedValue() };
    while lane.slots.front().is_some_and(|slot| slot.0 <= finished) {
        if let Some((_, buffer, at, class)) = lane.slots.pop_front() {
            UPLOADS.give(class, (buffer, at));
        }
    }
    let reused = if lane.lists.front().is_some_and(|list| list.0 <= finished) {
        lane.lists.pop_front().map(|(_, list)| list)
    } else {
        None
    };
    let Some(list) = reused.or_else(|| {
        #[cfg(test)]
        LISTS_MADE.fetch_add(1, Relaxed);
        super::queue::copy_list(&host.device)
    }) else {
        fail(format_args!("no copy list for the image's capture {number}"));
    };

    // 1. Where each run is read from. While `_reading` is held the title
    // changes no mapping, so the address `beside` gives is of the same pages
    // the title's address is.
    let resolving = Instant::now();
    lane.pieces.clear();
    let part = source::part_bytes();
    {
        let _reading = crate::watch::title_memory_reading();
        for &(title, stage_at, len) in &runs {
            let len = len as usize;
            // Our own address of the same pages, if the title's memory there
            // is one run of a section; private memory has none and is never
            // opened (its pages cannot be protected while a heap stands on
            // them, and the write watch protects them).
            let Some(ours) = crate::inplace::beside(title, len) else {
                push(
                    &mut lane.pieces,
                    Piece::Memory {
                        title,
                        stage: stage_at,
                        len: len as u64,
                    },
                );
                continue;
            };
            for (at, n) in source::cut(title, ours, len, part) {
                let piece = match source::of(ours + at, n) {
                    Some((source, offset)) => Piece::Card {
                        source,
                        at: offset,
                        stage: stage_at + at as u64,
                        len: n as u64,
                    },
                    None => Piece::Memory {
                        title: title + at,
                        stage: stage_at + at as u64,
                        len: n as u64,
                    },
                };
                push(&mut lane.pieces, piece);
            }
        }
    }
    STATS[stat::US_RESOLVE].fetch_add(resolving.elapsed().as_micros() as u64, Relaxed);

    // 2. The upload slot for what goes by memcpy, laid out in the same order.
    let memory_bytes: u64 = lane
        .pieces
        .iter()
        .map(|p| match p {
            Piece::Memory { len, .. } => *len,
            Piece::Card { .. } => 0,
        })
        .sum();
    let slot = if memory_bytes > 0 {
        let taken = UPLOADS.take(memory_bytes, |class| {
            host.upload_buffer(class)
                .map(|(buffer, at)| (buffer, at as usize))
        });
        let Some((class, (buffer, at))) = taken else {
            fail(format_args!(
                "no upload memory of {memory_bytes} bytes for the image's capture {number}"
            ));
        };
        Some((buffer, at, class))
    } else {
        None
    };
    lane.copies.clear();
    lane.memcpys.clear();
    let mut slot_at = 0u64;
    for piece in lane.pieces.drain(..) {
        match piece {
            Piece::Card {
                source,
                at,
                stage,
                len,
            } => lane.copies.push((source, at, stage, len)),
            Piece::Memory { title, stage, len } => {
                // `slot` is there whenever a piece goes by memory.
                let Some((buffer, _, _)) = slot.as_ref() else {
                    continue;
                };
                lane.memcpys.push((title, slot_at, len));
                lane.copies.push((buffer.clone(), slot_at, stage, len));
                slot_at += len;
            }
        }
    }

    // 3. The memcpys, the copy list, the fence.
    let memory = match &slot {
        Some((_, at, _)) => memcpy(*at, &lane.memcpys),
        None => 0,
    };
    let total: u64 = lane.copies.iter().map(|c| c.3).sum();
    {
        let (allocator, list) = &list;
        // SAFETY: the list and allocator are ours, free (the capture that
        // last used them has passed the copy fence) and closed; every source
        // and the stage are live buffers the job holds, and the ranges were
        // laid out inside them.
        unsafe {
            allocator.Reset()?;
            list.Reset(allocator, None)?;
            for (source, from, to, len) in &lane.copies {
                list.CopyBufferRegion(&stage, *to, source, *from, *len);
            }
            list.Close()?;
            // The stage may be made resident later (VICTORY_RESIDENT_LATER):
            // the queue waits for that before the copy runs.
            crate::host::before_send(&queue.queue);
            queue
                .queue
                .ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>()?)]);
            queue.queue.Signal(&queue.captured, number)?;
        }
    }
    // The list and the slot are in flight until the fence reaches `number`.
    lane.lists.push_back((number, list));
    if let Some((buffer, at, class)) = slot {
        lane.slots.push_back((number, buffer, at, class));
    }
    // What the list copied from stays alive: the opened parts are kept for
    // the run and the slot is on `lane.slots`; the clones are let go.
    lane.copies.clear();
    STATS[stat::BYTES_MEMCPY].fetch_add(memory, Relaxed);
    STATS[stat::BYTES_CARD].fetch_add(total.saturating_sub(memory), Relaxed);
    Ok(())
}

/// Reads each of `memcpys` (title address, offset in the slot, bytes) into the
/// upload slot mapped at `slot`; returns the bytes. Pages that are not there
/// read as zeros (`copy_mapped`). Spread over the kept threads when there are
/// four or more and over 256 KiB together.
fn memcpy(slot: usize, memcpys: &[(usize, u64, u64)]) -> u64 {
    let total: u64 = memcpys.iter().map(|m| m.2).sum();
    if slot == 0 || memcpys.is_empty() {
        return 0;
    }
    if memcpys.len() >= 4 && total > 256 << 10 {
        let jobs = Arc::new(memcpys.to_vec());
        crate::shadow::wide_each(jobs.len(), move |i| {
            let (title, at, len) = jobs[i];
            // SAFETY: the slot holds the sum of the lengths, each at its own
            // offset, so the ranges are inside it and do not overlap.
            crate::host::copy_mapped(
                (slot + at as usize) as *mut u8,
                title as *const u8,
                len as usize,
                false,
            );
        });
    } else {
        for &(title, at, len) in memcpys {
            crate::host::copy_mapped(
                (slot + at as usize) as *mut u8,
                title as *const u8,
                len as usize,
                false,
            );
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::host;

    #[test]
    fn the_layout_puts_runs_one_after_the_other() {
        let lens = vec![vec![4096, 8, 64], vec![], vec![12]];
        let (offsets, total) = layout(&lens).unwrap();
        assert_eq!(offsets, vec![vec![0, 4096, 4104], vec![], vec![4168]]);
        assert_eq!(total, 4096 + 8 + 64 + 12);
        // No two runs overlap, every offset is on 4 bytes.
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for (copy, runs) in lens.iter().enumerate() {
            for (run, &len) in runs.iter().enumerate() {
                assert_eq!(offsets[copy][run] % 4, 0);
                spans.push((offsets[copy][run], offsets[copy][run] + len as u64));
            }
        }
        spans.sort();
        assert!(spans.windows(2).all(|w| w[0].1 <= w[1].0));
        assert_eq!(layout(&[]), Some((vec![], 0)));
    }

    #[test]
    fn the_layout_refuses_runs_it_cannot_lay_out() {
        assert!(layout(&[vec![4, 0]]).is_none());
        assert!(layout(&[vec![4, 6]]).is_none());
        assert!(layout(&[vec![usize::MAX & !3, 8]]).is_none());
    }

    #[test]
    fn pieces_of_one_source_join_and_others_do_not() {
        let mut pieces = Vec::new();
        push(
            &mut pieces,
            Piece::Memory {
                title: 0x1000,
                stage: 0,
                len: 16,
            },
        );
        push(
            &mut pieces,
            Piece::Memory {
                title: 0x1010,
                stage: 16,
                len: 16,
            },
        );
        // Contiguous in title memory but not in the stage: a piece of its own.
        push(
            &mut pieces,
            Piece::Memory {
                title: 0x1020,
                stage: 64,
                len: 16,
            },
        );
        // Contiguous in the stage but not in title memory.
        push(
            &mut pieces,
            Piece::Memory {
                title: 0x9000,
                stage: 80,
                len: 16,
            },
        );
        assert_eq!(pieces.len(), 3);
        assert!(matches!(
            pieces[0],
            Piece::Memory {
                title: 0x1000,
                stage: 0,
                len: 32
            }
        ));
    }

    /// Three runs from memory of the test's own (no view of ours: the memcpy
    /// path) are in the stage byte for byte, and the gate and the fence agree.
    #[test]
    fn runs_from_private_memory_are_in_the_stage_byte_for_byte() {
        let Some(host) = host() else { return };
        let _one = crate::watch::one_view_test();
        let Some(copy) = super::super::queue::ensure(&host.device) else {
            return;
        };
        assert!(start(copy));
        let words: Vec<u32> = (0..40_000u32)
            .map(|i| i.wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a)
            .collect();
        let base = words.as_ptr() as usize;
        // Three runs in two copies: (word, count) each. Over 64 KiB together, so the
        // stage is not the made-ahead buffer other tests of the host count on.
        let picks = [
            vec![(10usize, 5000usize), (10_000, 12_000)],
            vec![(30_000, 9000)],
        ];
        let spans: Vec<Vec<(usize, usize)>> = picks
            .iter()
            .map(|runs| {
                runs.iter()
                    .map(|&(word, count)| (base + word * 4, count * 4))
                    .collect()
            })
            .collect();
        let (capture, _landed) = enqueue(host, &spans).expect("a capture");
        super::super::queue::wait(&copy.captured, capture.number);
        let mut rig = crate::inplace::Rig::new(&host.device).expect("a rig");
        for (copy_at, runs) in picks.iter().enumerate() {
            for (run_at, &(word, count)) in runs.iter().enumerate() {
                let got = rig
                    .fetch(&capture.stage, capture.offsets[copy_at][run_at], count * 4)
                    .expect("a fetch");
                let want: Vec<u8> = words[word..word + count]
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect();
                assert_eq!(got, want, "copy {copy_at} run {run_at}");
            }
        }
        give_back(capture);
        // A second capture of the same runs, once the first is done on the copy
        // queue, gets the next number and makes neither a list nor an upload
        // slot: the thread reuses what the first one used.
        let _ = UPLOADS.counts();
        let lists = LISTS_MADE.load(Relaxed);
        let (second, _) = enqueue(host, &spans).expect("a second capture");
        super::super::queue::wait(&copy.captured, second.number);
        assert_eq!(UPLOADS.counts()[0], 0, "an upload slot was made");
        assert_eq!(LISTS_MADE.load(Relaxed), lists, "a copy list was made");
        give_back(second);
    }
}
