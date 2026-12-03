//! The image's side of a submission: plan, take, record, land, done, and the
//! census (frame-build P8). `Host::submit` calls these in the order of
//! section 4.6 of the build spec; with `VICTORY_IMAGE` unset none of them is
//! reached (`image::on()` is false and every hook of the submit path tests it,
//! or `Shadow::imaged()`, first).
//!
//! Where the bytes are, and the hops this file adds (AGENTS.md, "Know your
//! copies"):
//!
//! 1. Title memory (PC). The title's CPU writes it; nothing here reads or
//!    copies it. [`plan`] only walks the write watch's journal.
//! 2. [`take`] has `ring::capture` enqueue the copy of the stale runs from
//!    title memory into a stage buffer in the card's memory (the copy queue's
//!    one bus crossing), and takes the streams whose landing was written
//!    before that capture read.
//! 3. [`record`] puts the prelude into a list of ours: stage -> LIVE, card to
//!    card, and the applies of the streams to SEEN. It executes that list on
//!    the drawing queue, behind a wait for the capture, ahead of the
//!    submission's lists; and it records the gather that goes behind them.
//! 4. [`land`] (relay thread) fetches the pairs the gather found and writes
//!    them into title memory; [`done`] gives the buffers back.
//!
//! Who reads the result: shaders read LIVE, the title's CPU reads title memory
//! after the landing.
//!
//! Threads: [`plan`], [`take`] and [`wait_issued`] run on the submitting
//! thread under the submission lock (the twins of a copy are made ahead, by
//! [`twins_ahead`], on the recording thread that declares a shader write to it;
//! the capture's resolving and reading run on the capture thread); [`record`]
//! on the submitting thread, or on the sender when the submission is published
//! or sent late; [`land`] and [`done`] on the relay
//! thread, or on the submitting thread for a submission that is waited for;
//! [`census`] on the threads that refresh copies.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::pool::Pool;
use super::ring::{self, Capture};
use super::{GATE, STATS, Stream, landing, passes, queue, send, stat};
use crate::host::{Declared, Host, Prelude, before_send, fail, name, send_thread};
use crate::shadow::{IMAGE_COPIES, ImageRun, Shadow};

/// Whether the wiring of the image into `Host::submit` is in this build. The
/// wiring (P8) sets this; `image::start` (P6) reads it and, while it is false,
/// never sets `shadow::IMAGE_READY`, so a build without the wiring runs the
/// layer as it was.
pub(super) const WIRED: bool = true;

/// Imaged spans above which [`plan`] spreads its walks over the helper
/// threads (a walk is a few microseconds; a few hundred are worth waking
/// them for).
const WIDE: usize = 48;

/// A part of a merge by dword is at most this many bytes (one group of the
/// merge pass: 64 threads of 16 dwords).
const PART: usize = 4096;

/// Free lists (an allocator and a DIRECT list, closed) kept for the prelude
/// and the gather.
static LISTS: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());
/// Most free lists kept.
const LISTS_KEPT: usize = 64;

/// The tables of parts for the merges by dword (upload memory, mapped): 16 MiB
/// kept at most. A table is the size class, the buffer and its mapping.
static TABLES: Pool<(ID3D12Resource, usize)> = Pool::new(16 << 20);

/// Copy ids already warned about for a refused twin: said once a copy.
static WARNED: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

/// Bytes the old path refreshed since the last line, by `Shadow::image_why`
/// (`VICTORY_IMAGE=check`), and of the copies the image would take, those
/// refreshed under a shader write that is not done with. Added to by the
/// threads that refresh copies.
static CENSUS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static CENSUS_UNDER: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_IMAGE_TWINS_MB`: the most MiB of twins (SEEN and GATHERED, each the
/// size of its copy) the image makes, 1536 unless set. Past it a copy gets
/// none: its shader writes are not gathered and stay on the card, counted
/// (`stat::NO_TWINS`) and warned once a copy; the count must be 0 for a run to
/// be judged. Read once.
fn twins_most() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VICTORY_IMAGE_TWINS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(1536)
            .saturating_mul(1 << 20)
    })
}

fn add(index: usize, n: u64) {
    STATS[index].fetch_add(n, Relaxed);
}

fn us(since: Instant) -> u64 {
    since.elapsed().as_micros() as u64
}

/// What [`take`] leaves for [`record`]: the plan, the capture that was
/// enqueued for it, the streams taken off the gate (their landing was written
/// before the capture read title memory, so this submission applies them), the
/// copies whose twins were made just now, and the declared ranges of the
/// imaged copies that have twins.
pub(in crate::host) struct Take {
    plan: Vec<(Arc<Shadow>, Vec<ImageRun>)>,
    /// Per copy of `plan`: whether it had twins when this take was made.
    /// [`prelude`] goes by this and not by what the copy has when it records:
    /// twins made after the take (ahead, on a recording thread) are not filled
    /// by this take, so its runs must not be merged by dword against them.
    twinned: Vec<bool>,
    capture: Option<Capture>,
    applies: Vec<Arc<Stream>>,
    fresh: Vec<Arc<Shadow>>,
    declared: Vec<Declared>,
}

/// Where the sender leaves what [`record`] made for a submission it records
/// for ([`record`]'s `sender`): read by the relay once the submission's fence
/// is reached, which is after the job that filled it has run, so the slot is
/// full (or empty, when nothing was recorded) by then.
pub(in crate::host) type Later = Arc<Mutex<Option<Done>>>;

impl Take {
    /// A take that plans nothing, for tests.
    #[cfg(test)]
    pub(in crate::host) fn empty() -> Take {
        Take {
            plan: Vec::new(),
            twinned: Vec::new(),
            capture: None,
            applies: Vec::new(),
            fresh: Vec::new(),
            declared: Vec::new(),
        }
    }
}

/// What a submission holds until it has landed: the capture (its stage and
/// list), the prelude's and the gather's lists, the parts table of the merges,
/// the gather's plan, and the streams the prelude applied (the card reads them
/// until the submission's fence).
pub(in crate::host) struct Done {
    capture: Option<Capture>,
    lists: Vec<Prelude>,
    table: Option<(u64, ID3D12Resource, usize)>,
    gathered: Option<landing::Gathered>,
    applied: Vec<Arc<Stream>>,
}

impl Done {
    /// A record that holds nothing, for tests.
    #[cfg(test)]
    pub(in crate::host) fn empty() -> Done {
        Done {
            capture: None,
            lists: Vec::new(),
            table: None,
            gathered: None,
            applied: Vec::new(),
        }
    }
}

/// The imaged spans of `spans` that name something: the ones [`plan`] and
/// [`plan_begin`] walk.
fn imaged_spans(spans: &[(Arc<Shadow>, usize, usize)]) -> Vec<(Arc<Shadow>, usize, usize)> {
    spans
        .iter()
        .filter(|(shadow, from, to)| shadow.imaged() && to > from)
        .cloned()
        .collect()
}

/// Gathers the runs left in `slots` (one a span of `imaged`, in order) as
/// [`plan`] returns them: copies with no run are left out. Counts the spans
/// walked and the spans that gave a run.
fn collect_plan(
    imaged: &[(Arc<Shadow>, usize, usize)],
    slots: impl IntoIterator<Item = Vec<ImageRun>>,
) -> Vec<(Arc<Shadow>, Vec<ImageRun>)> {
    let mut planned = Vec::with_capacity(imaged.len());
    for (runs, (shadow, _, _)) in slots.into_iter().zip(imaged) {
        if !runs.is_empty() {
            planned.push((shadow.clone(), runs));
        }
    }
    add(stat::SPANS, imaged.len() as u64);
    add(stat::SPANS_STALE, planned.len() as u64);
    planned
}

/// Step 8 of section 4.6: for every `(copy, from, to)` of the submission's
/// refreshed spans whose copy is imaged, the stale runs of it, and the pages
/// are stamped as taken. Copies with no run are left out. No byte is copied:
/// title memory is only looked at, through the write watch.
///
/// Submitting thread, under the submission lock, inside the submission's one
/// asking (before `watch::ask_once_end`). Over [`WIDE`] spans the walks are
/// spread over the helper threads, one slot a span. A submission whose steps
/// write no title memory is planned beside them instead ([`plan_begin`],
/// [`plan_join`]); this is the plan of the rest.
pub(in crate::host) fn plan(
    spans: &[(Arc<Shadow>, usize, usize)],
) -> Vec<(Arc<Shadow>, Vec<ImageRun>)> {
    let began = Instant::now();
    // Only imaged copies, and spans that name something.
    let imaged: Vec<&(Arc<Shadow>, usize, usize)> = spans
        .iter()
        .filter(|(shadow, from, to)| shadow.imaged() && to > from)
        .collect();
    if imaged.is_empty() {
        return Vec::new();
    }
    let mut planned = Vec::with_capacity(imaged.len());
    if imaged.len() > WIDE {
        // One slot a span, written by whichever thread takes the span.
        let slots: Vec<Mutex<Vec<ImageRun>>> =
            imaged.iter().map(|_| Mutex::new(Vec::new())).collect();
        crate::shadow::wide_each_scoped(imaged.len(), 16, &|lo, hi| {
            for i in lo..hi {
                let (shadow, from, to) = imaged[i];
                let runs = shadow.image_stale(*from, to - from);
                *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = runs;
            }
        });
        for (slot, (shadow, _, _)) in slots.into_iter().zip(imaged.iter().copied()) {
            let runs = slot.into_inner().unwrap_or_else(|e| e.into_inner());
            if !runs.is_empty() {
                planned.push((shadow.clone(), runs));
            }
        }
    } else {
        for &(shadow, from, to) in &imaged {
            let runs = shadow.image_stale(*from, to - from);
            if !runs.is_empty() {
                planned.push((shadow.clone(), runs));
            }
        }
    }
    add(stat::SPANS, imaged.len() as u64);
    add(stat::SPANS_STALE, planned.len() as u64);
    add(stat::US_PLAN, us(began));
    planned
}

/// Spans each job of [`plan_begin`] walks, and the fewest imaged spans it
/// begins a plan for (under it the plan is made in place: a job is not worth
/// handing over).
const BESIDE_GRAIN: usize = 32;

/// A plan begun on the helper threads while the submission's steps run:
/// the imaged spans, one slot a span (written by whichever thread walks the
/// span, read only by [`plan_join`]), and the jobs.
pub(in crate::host) struct Planning {
    imaged: Arc<Vec<(Arc<Shadow>, usize, usize)>>,
    slots: Arc<Vec<Mutex<Vec<ImageRun>>>>,
    beside: crate::shadow::Beside,
}

/// Begins [`plan`] on the helper threads, for a submission whose steps store
/// nothing into title memory on the CPU (`writes_title_memory` is false), so
/// that [`plan_join`] after the steps gives what `plan` would have given
/// there. `spans` is the submission's `Batch::spans`, complete.
///
/// What the steps change meanwhile is only the copies' pending writes, which
/// decide `ImageRun::words`: a run found before this submission's own declared
/// ranges are pending is merged whole where `plan` after the steps would have
/// it merged by dword. Where no earlier flight is pending over it SEEN and
/// GATHERED equal LIVE, and the two merges leave the same bytes (model.rs,
/// `a_whole_merge_where_nothing_is_pending_is_a_merge_by_dword`); where one is
/// pending the answer is "by dword" either way.
///
/// `None` under [`BESIDE_GRAIN`] imaged spans. Submitting thread, under the
/// submission lock, inside the submission's asking.
pub(in crate::host) fn plan_begin(spans: &[(Arc<Shadow>, usize, usize)]) -> Option<Planning> {
    let began = Instant::now();
    let imaged = imaged_spans(spans);
    if imaged.len() < BESIDE_GRAIN {
        return None;
    }
    let imaged = Arc::new(imaged);
    let slots: Arc<Vec<Mutex<Vec<ImageRun>>>> =
        Arc::new(imaged.iter().map(|_| Mutex::new(Vec::new())).collect());
    // Jobs of BESIDE_GRAIN spans each, one slot a span.
    let jobs: Vec<Box<dyn FnOnce() + Send>> = (0..imaged.len())
        .step_by(BESIDE_GRAIN)
        .map(|lo| {
            let (imaged, slots) = (imaged.clone(), slots.clone());
            let hi = (lo + BESIDE_GRAIN).min(imaged.len());
            Box::new(move || {
                for i in lo..hi {
                    let (shadow, from, to) = &imaged[i];
                    let runs = shadow.image_stale(*from, to - from);
                    *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = runs;
                }
            }) as Box<dyn FnOnce() + Send>
        })
        .collect();
    let beside = crate::shadow::work_beside(jobs);
    add(stat::PLANS_BESIDE, 1);
    add(stat::US_PLAN, us(began));
    Some(Planning { imaged, slots, beside })
}

/// What [`plan`] would return, for a plan begun by [`plan_begin`]: this thread
/// runs the jobs that are left, waits for the rest, and collects the slots.
/// The stamps the helpers stored are read only by this thread after this, which
/// is before the take. Submitting thread, after the steps, inside the
/// submission's asking.
pub(in crate::host) fn plan_join(planning: Planning) -> Vec<(Arc<Shadow>, Vec<ImageRun>)> {
    let began = Instant::now();
    let Planning { imaged, slots, beside } = planning;
    beside.join();
    let planned = collect_plan(
        &imaged,
        slots
            .iter()
            .map(|slot| std::mem::take(&mut *slot.lock().unwrap_or_else(|e| e.into_inner()))),
    );
    let joined = us(began);
    add(stat::US_PLAN, joined);
    add(stat::US_PLAN_JOIN, joined);
    planned
}

/// Makes the twins of an imaged copy (SEEN and GATHERED, each the copy's
/// length, filled later from LIVE by the first prelude that sees them) if it
/// has none and the budget (`VICTORY_IMAGE_TWINS_MB`) allows. `Some(true)`:
/// made now; `Some(false)`: it had them; `None`: refused (not imaged, over the
/// budget, or no memory). Says nothing: [`take`] warns for a copy that still
/// has none when it is declared.
///
/// Called by `host::image_twins_ahead` on a recording thread where a shader
/// write is first declared for the copy (so a make of two buffers is not on the
/// submitting thread), and by [`take`] for any copy that still has none.
pub(in crate::host) fn twins_ahead(host: &Host, shadow: &Shadow) -> Option<bool> {
    if !shadow.imaged() {
        return None;
    }
    if shadow.image_twins().is_some() {
        return Some(false);
    }
    // The budget is reserved before anything is made: this runs on every
    // recording thread at once, and a check followed by a charge after the make
    // would let each of them pass the same figure. The reservation is the
    // gauge's own charge (`IMAGE_COPIES[2]`) for the pair; it is given back when
    // nothing was made (no memory, or another thread made the twins first).
    let need = shadow.span().1.saturating_mul(2);
    let most = twins_most();
    if IMAGE_COPIES[2]
        .fetch_update(Relaxed, Relaxed, |held| held.checked_add(need).filter(|total| *total <= most))
        .is_err()
    {
        return None;
    }
    let made = shadow.image_make_twins(|size| host.uav_buffer(size));
    if made != Some(true) {
        IMAGE_COPIES[2].fetch_sub(need, Relaxed);
    }
    made
}

/// Step 12 of section 4.6: twins for the imaged copies declared for the first
/// time, the capture of the plan enqueued under the gate (or, with nothing to
/// capture, the streams taken off the gate alone), and the declared ranges the
/// gather will look at.
///
/// A copy the twin budget (`VICTORY_IMAGE_TWINS_MB`) refuses is dropped from
/// the declared ranges: its shader writes stay on the card, counted and warned
/// once a copy. A capture that cannot be enqueued ends the run (`fail`): the
/// pages of its runs are already taken, and an imaged copy has no other way up.
/// `None` when there is nothing for the image to do in this submission.
///
/// Submitting thread, under the submission lock. Bytes: the twins are made in
/// the card's memory and filled from LIVE by the prelude; the capture's one
/// crossing is `ring`'s.
pub(in crate::host) fn take(
    host: &Host,
    plan: Vec<(Arc<Shadow>, Vec<ImageRun>)>,
    declared: Vec<Declared>,
) -> Option<Take> {
    let began = Instant::now();
    // 1. Twins. Made ahead by `twins_ahead` where the write was declared
    // (`host::image_twins_ahead`, a recording thread); a copy that still has
    // none gets them here, timed in `TWINS_US`, and that is the slow path. A
    // copy is fresh for the first take that sees its twins, whoever made them:
    // the prelude fills them from LIVE.
    let mut fresh: Vec<Arc<Shadow>> = Vec::new();
    let mut kept: Vec<Declared> = Vec::with_capacity(declared.len());
    for (shadow, ranges) in declared {
        if !shadow.imaged() || ranges.is_empty() {
            continue;
        }
        let making = Instant::now();
        match twins_ahead(host, &shadow) {
            Some(made) => {
                if made {
                    add(stat::TWINS_US, us(making));
                }
                if shadow.image_twins_fresh() {
                    fresh.push(shadow.clone());
                }
                kept.push((shadow, ranges));
            }
            None => {
                let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
                // Counted once a copy, not once a take: the stat is a number of
                // copies.
                if warned.get_or_insert_with(HashSet::new).insert(shadow.id()) {
                    add(stat::NO_TWINS, 1);
                    let (start, len) = shadow.span();
                    tracing::warn!(
                        "no twins for the imaged copy {} of title memory {start:#x}+{len:#x} (VICTORY_IMAGE_TWINS_MB or no memory): its shader writes stay on the card and never reach the title's memory",
                        shadow.id()
                    );
                }
            }
        }
    }
    // Twins are decided here, not when the prelude records: a copy of the plan
    // that has twins now is `twinned`, and this take fills them (they are fresh
    // to it) unless an earlier take already claimed them. The snapshot is taken
    // before the freshness is asked for, so twins that appear between the two
    // are left alone, still fresh, for the next take that sees them. A copy
    // whose twins appear after this point is merged whole by this take.
    let twinned: Vec<bool> = plan
        .iter()
        .map(|(shadow, _)| {
            let has = shadow.image_twins().is_some();
            if has && shadow.image_twins_fresh() {
                fresh.push(shadow.clone());
            }
            has
        })
        .collect();
    // 2. The capture, or the streams alone.
    let (capture, applies) = if plan.is_empty() {
        let gating = Instant::now();
        let landed = GATE.take_landed();
        if !landed.is_empty() {
            add(stat::US_GATE, us(gating));
        }
        (None, landed)
    } else {
        match ring::capture(host, &plan) {
            Some((capture, landed)) => (Some(capture), landed),
            // Nothing was enqueued: the shaders of this submission would read a
            // LIVE that was never merged, and the twins would be filled from it.
            // An imaged copy has no other way up, so the run ends.
            None => fail(format_args!(
                "title memory could not be brought to its image on the card (the capture was not made, VICTORY_IMAGE=1)"
            )),
        }
    };
    // 3. Nothing to do.
    let nothing = plan.is_empty() && applies.is_empty() && fresh.is_empty() && kept.is_empty();
    add(stat::US_TAKE, us(began));
    if nothing {
        return None;
    }
    Some(Take {
        plan,
        twinned,
        capture,
        applies,
        fresh,
        declared: kept,
    })
}

/// A list for the prelude or the gather: a free one, else a new one.
fn list_for(host: &Host) -> Option<Prelude> {
    let free = LISTS.lock().unwrap_or_else(|e| e.into_inner()).pop();
    free.or_else(|| host.make_prelude())
}

/// One merge by dword of a copy: where its parts are in the table.
struct Merge {
    /// Index in the plan.
    copy: usize,
    /// Index of its first part in the table, and how many.
    first: u32,
    parts: u32,
}

/// Step 13 of section 4.6: the prelude of section 4.7 if there is a run, a
/// stream or a twin just made, executed alone on the drawing queue behind a
/// wait for the capture; and the gather, recorded and returned for the caller
/// to push behind the submission's lists. `(None, None)` when there is
/// nothing to do. Any failure ends the run: an imaged copy has no other way
/// up.
///
/// Submitting thread, or the sender with the submission. The prelude is
/// executed here before the submission's lists are handed to anything, and
/// after the list `card_record` executes for the copies of the old path.
/// `sender` is true on the send thread ([`send_thread::Job::run`]): that
/// thread is in send order by being itself, so it does not wait for itself
/// before the prelude, and its time is counted apart ([`stat::US_RECORD_SENDER`]).
/// Bytes: stage -> LIVE (and SEEN, GATHERED), card to card; streams -> SEEN,
/// card to card.
pub(in crate::host) fn record(
    host: &Host,
    take: Take,
    sender: bool,
) -> (Option<Done>, Option<ID3D12CommandList>) {
    let began = Instant::now();
    let Take {
        plan,
        twinned,
        capture,
        applies,
        fresh,
        declared,
    } = take;
    let mut lists: Vec<Prelude> = Vec::new();
    let mut table = None;
    if !plan.is_empty() || !applies.is_empty() || !fresh.is_empty() {
        match prelude(host, &plan, &twinned, capture.as_ref(), &applies, &fresh, sender) {
            Ok((used, parts)) => {
                lists.push(used);
                table = parts;
            }
            Err(e) => fail(format_args!(
                "title memory could not be brought to its image on the card ({e}, VICTORY_IMAGE=1)"
            )),
        }
    }
    // The gather goes behind the submission's lists.
    let gathered = landing::plan_gather(host, &declared);
    let mut behind = None;
    if let Some(gathered) = &gathered {
        match gather(host, gathered) {
            Ok((used, list)) => {
                lists.push(used);
                behind = Some(list);
            }
            Err(e) => fail(format_args!(
                "title memory could not be brought to its image on the card ({e}, VICTORY_IMAGE=1)"
            )),
        }
    }
    add(if sender { stat::US_RECORD_SENDER } else { stat::US_RECORD }, us(began));
    // Nothing was recorded: no prelude (so no capture and no stream either) and
    // no gather.
    if lists.is_empty() {
        return (None, None);
    }
    (
        Some(Done {
            capture,
            lists,
            table,
            gathered,
            applied: applies,
        }),
        behind,
    )
}

/// Records, closes and executes the prelude (section 4.7). Returns its list,
/// to be kept until the submission has landed, and the table of parts of its
/// merges by dword.
fn prelude(
    host: &Host,
    plan: &[(Arc<Shadow>, Vec<ImageRun>)],
    twinned: &[bool],
    capture: Option<&Capture>,
    applies: &[Arc<Stream>],
    fresh: &[Arc<Shadow>],
    sender: bool,
) -> windows::core::Result<(Prelude, Option<(u64, ID3D12Resource, usize)>)> {
    // Whether copy `copy` of the plan had twins before this take and so keeps
    // them in step with LIVE: by the take's snapshot, never by what the copy
    // has now. A copy fresh to this take has them filled from LIVE in step 3.
    let had_twins = |copy: usize| {
        twinned.get(copy).copied().unwrap_or(false)
            && !fresh.iter().any(|f| Arc::ptr_eq(f, &plan[copy].0))
    };
    // The runs, sorted by how they merge: whole (stage -> LIVE, and the twins
    // of a copy that had them), or by dword (a part table, one part of at most
    // 4 KiB a group). A run flagged `words` on a copy with no twins is whole.
    // (copy, stage offset, offset in the copy, bytes)
    let mut wholes: Vec<(usize, u64, u64, u64)> = Vec::new();
    let mut parts: Vec<[u32; 3]> = Vec::new();
    let mut merges: Vec<Merge> = Vec::new();
    // `plan` is empty when `take` found no capture; an empty plan makes no run.
    for (copy, (shadow, runs)) in plan.iter().enumerate() {
        let Some(capture) = capture else { break };
        let twinned = twinned.get(copy).copied().unwrap_or(false);
        let first = parts.len();
        for (run_at, run) in runs.iter().enumerate() {
            let Some(&from) = capture.offsets.get(copy).and_then(|of| of.get(run_at)) else {
                // The capture places every run it was given: a missing offset
                // is a bug, and its pages are already taken.
                fail(format_args!(
                    "a run of an imaged copy has no place in the stage (VICTORY_IMAGE=1)"
                ))
            };
            let mut by_dword = run.words && twinned;
            if by_dword {
                // The part table holds 32-bit offsets: a run that does not fit
                // is merged whole, which only matters for a stage or a copy of
                // 4 GiB and over.
                let fits = u32::try_from(from + run.len as u64).is_ok()
                    && u32::try_from(run.at + run.len).is_ok();
                if !fits {
                    tracing::warn!("a run of an imaged copy is past 4 GiB: merged whole");
                    by_dword = false;
                }
            }
            if by_dword {
                add(stat::BYTES_WORDS, run.len as u64);
                let mut at = 0usize;
                while at < run.len {
                    let n = (run.len - at).min(PART);
                    // Cannot fail: checked above, and `at + n <= run.len`.
                    if let (Ok(s), Ok(c)) =
                        (u32::try_from(from + at as u64), u32::try_from(run.at + at))
                    {
                        parts.push([s, c, (n / 4) as u32]);
                    }
                    at += n;
                }
            } else {
                wholes.push((copy, from, run.at as u64, run.len as u64));
            }
        }
        if parts.len() > first {
            merges.push(Merge {
                copy,
                first: first as u32,
                parts: (parts.len() - first) as u32,
            });
        }
    }
    // The table of parts, in upload memory.
    let table = if parts.is_empty() {
        None
    } else {
        let bytes = parts.len() as u64 * 12;
        let Some((class, (buffer, data))) = TABLES.take(bytes, |class| {
            let made = host.upload_buffer(class)?;
            name(&made.0, || "victory: the image's merge parts".into());
            Some((made.0, made.1 as usize))
        }) else {
            fail(format_args!(
                "no upload memory of {bytes} bytes for the image's merge"
            ));
        };
        // SAFETY: the mapping of upload memory is `class` bytes, at least
        // `bytes`; the parts are plain 12-byte records.
        unsafe {
            std::ptr::copy_nonoverlapping(
                parts.as_ptr().cast::<u8>(),
                data as *mut u8,
                parts.len() * 12,
            );
        }
        Some((class, buffer, data))
    };

    let Some(used) = list_for(host) else {
        fail(format_args!("no host list for the image's prelude"));
    };
    let (allocator, list) = &used;
    // SAFETY: the list's last run finished (it was given back after the
    // submission that used it landed); live buffers whose sizes the runs and
    // parts were cut to; the caller keeps all of them alive until this
    // submission has landed (`Done`).
    unsafe {
        allocator.Reset()?;
        list.Reset(allocator, None)?;
        let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Sync);
        let mut states = passes::States::new();
        let mut applied_any = false;

        // 1. Applies, in landing order: SEEN[x] = w for every pair of every
        // stream taken.
        if let Some(pass) = send::pass(host) {
            for stream in applies {
                let stretches: Vec<_> = stream.stretches.iter().filter(|s| s.pairs > 0).collect();
                if stretches.is_empty() {
                    continue;
                }
                // A later landing's value must win over an earlier one's on the
                // same dword.
                if applied_any {
                    crate::barstat::rb(list, &[passes::uav_barrier()]);
                }
                states.want(
                    &stream.buffer,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                );
                for stretch in &stretches {
                    if let Some((seen, _)) = stretch.shadow.image_twins() {
                        states.want(seen, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                    }
                }
                states.flush(list);
                let stream_gpu = stream.buffer.GetGPUVirtualAddress();
                for stretch in stretches {
                    let Some((seen, _)) = stretch.shadow.image_twins() else {
                        tracing::warn!(
                            "a stream of the image names a copy with no twins: not applied"
                        );
                        continue;
                    };
                    passes::record_apply(
                        pass,
                        list,
                        stream_gpu,
                        stretch.base,
                        stretch.pairs,
                        seen.GetGPUVirtualAddress(),
                    );
                    add(stat::APPLIES, 1);
                    add(stat::PAIRS_APPLIED, u64::from(stretch.pairs));
                    applied_any = true;
                }
            }
        } else if !applies.is_empty() {
            tracing::warn!("the apply pass is not there: streams of the image were not applied");
        }

        // 2. Whole runs: stage -> LIVE, and SEEN and GATHERED of a copy that
        // had twins before this take.
        if let (Some(capture), false) = (capture, wholes.is_empty()) {
            states.want(&capture.stage, D3D12_RESOURCE_STATE_COPY_SOURCE);
            for &(copy, ..) in &wholes {
                let shadow = &plan[copy].0;
                states.want(&shadow.buffer, D3D12_RESOURCE_STATE_COPY_DEST);
                if had_twins(copy)
                    && let Some((seen, gathered)) = shadow.image_twins()
                {
                    states.want(seen, D3D12_RESOURCE_STATE_COPY_DEST);
                    states.want(gathered, D3D12_RESOURCE_STATE_COPY_DEST);
                }
            }
            states.flush(list);
            for &(copy, from, at, len) in &wholes {
                let shadow = &plan[copy].0;
                list.CopyBufferRegion(&shadow.buffer, at, &capture.stage, from, len);
                if had_twins(copy)
                    && let Some((seen, gathered)) = shadow.image_twins()
                {
                    list.CopyBufferRegion(seen, at, &capture.stage, from, len);
                    list.CopyBufferRegion(gathered, at, &capture.stage, from, len);
                }
            }
        }

        // 3. Twins just made: LIVE (with the whole runs in it) into both.
        let mut filled = false;
        for shadow in fresh {
            if let Some((seen, gathered)) = shadow.image_twins() {
                states.want(&shadow.buffer, D3D12_RESOURCE_STATE_COPY_SOURCE);
                states.want(seen, D3D12_RESOURCE_STATE_COPY_DEST);
                states.want(gathered, D3D12_RESOURCE_STATE_COPY_DEST);
                filled = true;
            }
        }
        if filled {
            states.flush(list);
            for shadow in fresh {
                if let Some((seen, gathered)) = shadow.image_twins() {
                    // Both twins are the copy's title length, not the width of
                    // its buffer.
                    let len = shadow.span().1;
                    list.CopyBufferRegion(seen, 0, &shadow.buffer, 0, len);
                    list.CopyBufferRegion(gathered, 0, &shadow.buffer, 0, len);
                }
            }
        }

        // 4. Runs by dword.
        if let (Some(capture), Some((_, buffer, _)), Some(merge)) =
            (capture, table.as_ref(), passes::get())
            && !merges.is_empty()
        {
            states.want(
                &capture.stage,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            );
            for m in &merges {
                let shadow = &plan[m.copy].0;
                states.want(&shadow.buffer, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                if let Some((seen, gathered)) = shadow.image_twins() {
                    states.want(seen, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                    states.want(gathered, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                }
            }
            states.flush(list);
            // What the applies stored into SEEN, before the merges read it
            // (no transition falls between them for a copy that is only
            // merged by dword).
            if applied_any {
                crate::barstat::rb(list, &[passes::uav_barrier()]);
            }
            let (table_gpu, stage_gpu) = (
                buffer.GetGPUVirtualAddress(),
                capture.stage.GetGPUVirtualAddress(),
            );
            for m in &merges {
                let shadow = &plan[m.copy].0;
                let Some((seen, gathered)) = shadow.image_twins() else {
                    continue;
                };
                let (live_gpu, seen_gpu, gathered_gpu) = (
                    shadow.buffer.GetGPUVirtualAddress(),
                    seen.GetGPUVirtualAddress(),
                    gathered.GetGPUVirtualAddress(),
                );
                // Cut at the most groups one dispatch takes; the parts of one
                // copy never overlap, so the pieces need no barrier.
                let (mut first, mut left) = (m.first, m.parts);
                while left > 0 {
                    let groups = left.min(passes::GROUPS_MOST);
                    passes::record_merge(
                        merge,
                        list,
                        table_gpu,
                        first,
                        groups,
                        stage_gpu,
                        live_gpu,
                        seen_gpu,
                        gathered_gpu,
                    );
                    first += groups;
                    left -= groups;
                }
            }
        }
        crate::cardmeter::end(list, timed);
        list.Close()?;

        // The previous submission's lists may still be on their way to the
        // queue on the send thread, and this one comes after them (the send
        // thread itself has run every job before this one). Then the
        // drawing queue waits for the capture the stage is read from. The
        // list is not numbered into the order of `QUEUE_ORDER`: it touches no
        // copy of the old path, which is what that order is for.
        if !sender {
            send_thread::wait_idle();
        }
        if let Some(capture) = capture {
            let Some(copying) = queue::get() else {
                fail(format_args!("the image's copy queue is gone at a prelude"));
            };
            host.queue.Wait(&copying.captured, capture.number)?;
        }
        before_send(&host.queue);
        host.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
    }
    Ok((used, table))
}

/// Records and closes the gather: `landing::record_gather` between the card
/// meter's marks. Returns its list, kept until the submission has landed, and
/// the list as the queue takes it.
fn gather(
    host: &Host,
    gathered: &landing::Gathered,
) -> windows::core::Result<(Prelude, ID3D12CommandList)> {
    let Some(used) = list_for(host) else {
        fail(format_args!("no host list for the image's gather"));
    };
    let (allocator, list) = &used;
    // SAFETY: the list's last run finished; `gathered` is kept alive by the
    // submission's `Done` until it has landed.
    unsafe {
        allocator.Reset()?;
        list.Reset(allocator, None)?;
        let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Check);
        landing::record_gather(list, gathered);
        crate::cardmeter::end(list, timed);
        list.Close()?;
        let closed: ID3D12CommandList = list.cast()?;
        Ok((used, closed))
    }
}

/// Step 15 of section 4.6: the pairs the submissions' gathers found are
/// fetched and written into title memory, flights in the order given, before
/// anything of them is told. Relay thread, or the submitting thread for a
/// submission that is waited for (its fence is reached either way).
pub(in crate::host) fn land(host: &Host, done: &mut [&mut Done]) {
    let mut gathered: Vec<&mut landing::Gathered> = done
        .iter_mut()
        .filter_map(|d| d.gathered.as_mut())
        .collect();
    if gathered.is_empty() {
        return;
    }
    landing::land(host, &mut gathered);
}

/// The submission has landed: its capture, lists, table, gather and applied
/// streams go back to their pools. Relay thread (or the submitting thread for
/// a submission that was waited for), after the drawing fence.
pub(in crate::host) fn done(done: Done) {
    let Done {
        capture,
        lists,
        table,
        gathered,
        applied,
    } = done;
    if let Some(capture) = capture {
        ring::give_back(capture);
    }
    {
        let mut free = LISTS.lock().unwrap_or_else(|e| e.into_inner());
        for list in lists {
            if free.len() < LISTS_KEPT {
                free.push(list);
            }
        }
    }
    if let Some((class, buffer, data)) = table {
        TABLES.give(class, (buffer, data));
    }
    if let Some(gathered) = gathered {
        landing::give_back(gathered);
    }
    for stream in applied {
        landing::give_stream(stream);
    }
}

/// Before the submitting thread writes title memory itself (a copy done on the
/// CPU, a step that may write anywhere): waits for the copy fence of the last
/// capture issued, so a capture still on the copy queue cannot read what this
/// submission writes. Submitting thread, under the submission lock; returns at
/// once when no capture is in flight or the image has no queue.
pub(in crate::host) fn wait_issued() {
    let Some(copying) = queue::get() else {
        return;
    };
    let began = Instant::now();
    GATE.wait_issued(copying);
    add(stat::WAITS_TITLE_WRITES, 1);
    add(stat::US_GATE, us(began));
}

/// `VICTORY_IMAGE=check`: the old path refreshed `copied` bytes of `shadow`
/// over `[from, to)`; they are counted by whether the image would take that
/// copy (`Shadow::image_why`), and, of those it would take, by whether a
/// shader write is not done with over the range. Added to by the threads that
/// refresh copies; read by the periodic line.
pub(in crate::host) fn census(shadow: &Shadow, from: usize, to: usize, copied: usize) {
    if copied == 0 {
        return;
    }
    let why = usize::from(shadow.image_why());
    let Some(slot) = CENSUS.get(why) else {
        return;
    };
    slot.fetch_add(copied as u64, Relaxed);
    if why == 0 && shadow.writes_pending_in(from, to) {
        CENSUS_UNDER.fetch_add(copied as u64, Relaxed);
    }
}

/// The census as a line of `VICTORY_IMAGE=check` ("refreshed bytes per frame
/// by whether the image would take the copy"), read and cleared.
pub(super) fn census_line(frames: f64) {
    let mb = |n: u64| n as f64 / (1 << 20) as f64 / frames;
    let took = CENSUS[0].swap(0, Relaxed);
    let under = CENSUS_UNDER.swap(0, Relaxed);
    let mut line = format!(
        "refreshed bytes per frame by whether the image would take the copy (VICTORY_IMAGE=check): {:.2} MB of copies it would take ({:.2} of them under shaders' writes); not:",
        mb(took),
        mb(under)
    );
    for (why, slot) in CENSUS.iter().enumerate().skip(1) {
        let name = crate::shadow::IMAGE_WHYS.get(why).copied().unwrap_or("?");
        line.push_str(&format!(" {:.2} {name},", mb(slot.swap(0, Relaxed))));
    }
    line.pop();
    tracing::info!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shadow::IMAGE_WHYS;

    /// An imaged copy beside an old one over the same kind of span: only the
    /// imaged one gives runs, and a second call over the same pages gives
    /// none. Plain heap memory is not write-watched, which would hand out the
    /// same run every time, so the title memory here is allocated with write
    /// watching, as the layer's own is.
    #[test]
    fn only_imaged_copies_are_planned_and_pages_are_taken_once() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const WATCH: u32 = 0x20_0000;
        const PAGE: usize = 64 << 10;
        let _one = crate::watch::one_view_test();
        // SAFETY: a fresh write-watched allocation, freed at the end.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                2 * PAGE,
                MEM_RESERVE | MEM_COMMIT | WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert!(at != 0);
        let imaged = Shadow::unbacked_imaged(at as u64, PAGE as u64);
        let old = Shadow::unbacked((at + PAGE) as u64, std::ptr::null_mut(), PAGE as u64, true);
        let spans = vec![
            (old.clone(), at + PAGE, at + 2 * PAGE),
            (imaged.clone(), at, at + PAGE),
            // An empty span names nothing.
            (imaged.clone(), at, at),
        ];
        let planned = plan(&spans);
        assert_eq!(planned.len(), 1);
        assert!(Arc::ptr_eq(&planned[0].0, &imaged));
        assert_eq!(
            planned[0].1,
            [ImageRun {
                at: 0,
                len: PAGE,
                words: false
            }]
        );
        // Taken: nothing again until the title writes.
        assert!(plan(&spans).is_empty());
        // SAFETY: the allocation made above.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// `count` imaged copies of one write-watched page each, as spans over
    /// their whole page, in memory the caller frees with `VirtualFree`.
    fn imaged_pages(count: usize) -> (usize, Vec<(Arc<Shadow>, usize, usize)>) {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        };
        const WATCH: u32 = 0x20_0000;
        const PAGE: usize = 64 << 10;
        // SAFETY: a fresh write-watched allocation, freed by the caller.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                count * PAGE,
                MEM_RESERVE | MEM_COMMIT | WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert!(at != 0);
        let spans = (0..count)
            .map(|i| {
                let start = at + i * PAGE;
                (Shadow::unbacked_imaged(start as u64, PAGE as u64), start, start + PAGE)
            })
            .collect();
        (at, spans)
    }

    /// The runs of a plan, without the copies, in order.
    fn runs_of(planned: &[(Arc<Shadow>, Vec<ImageRun>)]) -> Vec<Vec<ImageRun>> {
        planned.iter().map(|(_, runs)| runs.clone()).collect()
    }

    /// A plan begun beside the steps and joined gives the runs `plan` gives
    /// over a second set made the same way, only once, and is not begun for
    /// fewer than 32 imaged spans.
    #[test]
    fn a_plan_begun_beside_the_steps_gives_the_plan() {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        let _one = crate::watch::one_view_test();
        let (a, in_place) = imaged_pages(200);
        let (b, beside) = imaged_pages(200);
        let expected = plan(&in_place);
        assert_eq!(expected.len(), 200);
        let begun = plan_begin(&beside).expect("200 spans are begun");
        let got = plan_join(begun);
        assert_eq!(runs_of(&got), runs_of(&expected));
        for ((shadow, _), (copy, _, _)) in got.iter().zip(&beside) {
            assert!(Arc::ptr_eq(shadow, copy));
        }
        // Taken: a second begin and join over the same spans gives nothing.
        let again = plan_begin(&beside).expect("200 spans are begun");
        assert!(plan_join(again).is_empty());
        // Under 32 imaged spans nothing is begun.
        assert!(plan_begin(&beside[..31]).is_none());
        assert!(plan_begin(&[]).is_none());
        // SAFETY: the allocations made above.
        unsafe {
            VirtualFree(a as *mut _, 0, MEM_RELEASE);
            VirtualFree(b as *mut _, 0, MEM_RELEASE);
        }
    }

    /// The words of `bytes`, as the card holds them.
    fn words(bytes: &[u8]) -> Vec<u32> {
        bytes
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    }

    /// Waits until the drawing queue has run everything sent so far.
    fn settled(host: &Host, fence: &ID3D12Fence, value: u64) {
        // SAFETY: the host's queue and a fence of this test's own.
        unsafe { host.queue.Signal(fence, value) }.expect("a signal");
        queue::wait(fence, value);
    }

    /// The whole path of a submission on a device, on constructed bytes: the
    /// first plan, take and record bring the title's bytes up to LIVE through
    /// the stage; a declared copy gets twins that start as LIVE; a title write
    /// under a declared range is merged by dword; a shader's write is gathered
    /// and lands in title memory without disturbing the title's own write; the
    /// next take applies the stream to SEEN.
    #[test]
    fn a_run_goes_up_a_shader_write_comes_back_and_its_stream_is_applied() {
        a_run_goes_through(false);
    }

    /// The same path with [`record`] called as the sender, from a thread of
    /// the test's own: the same title memory, LIVE and twins.
    #[test]
    fn a_run_recorded_as_the_sender_gives_the_same_bytes() {
        a_run_goes_through(true);
    }

    /// [`record`] for `take`, on this thread, or with `sender` on a thread of
    /// its own that is joined (nothing is outstanding on the send thread in a
    /// test, so the order is the same).
    fn recorded(host: &Host, take: Take, sender: bool) -> (Option<Done>, Option<ID3D12CommandList>) {
        if !sender {
            return record(host, take, false);
        }
        /// A take and what it makes cross to the thread and back; every object
        /// in it is free-threaded, as in `send_thread::Job`.
        struct Moved<T>(T);
        // SAFETY: free-threaded D3D12 objects and plain data, handed over once.
        unsafe impl<T> Send for Moved<T> {}
        let moved = Moved(take);
        let made = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let moved = moved;
                    Moved(record(host, moved.0, true))
                })
                .join()
                .expect("the recording thread")
        });
        made.0
    }

    /// The body of the two tests above, recording as `sender` or not.
    fn a_run_goes_through(sender: bool) {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        let Some(host) = crate::host::host() else {
            return;
        };
        let Some(copying) = queue::ensure(&host.device) else {
            return;
        };
        if passes::ensure(&host.device).is_none()
            || !ring::start(copying)
            || send::pass(host).is_none()
        {
            return;
        }
        let _one = crate::watch::one_view_test();
        const PAGE: usize = 64 << 10;
        const WATCH: u32 = 0x20_0000;
        // Over 64 KiB, so the stage is not the made-ahead buffer other tests of
        // the host count on.
        const WORDS: usize = 17 * 1024;
        let bytes = WORDS * 4;
        let pattern = |i: usize| (i as u32).wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a;
        // SAFETY: a fresh write-watched allocation of two pages, freed at the end.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                2 * PAGE,
                MEM_RESERVE | MEM_COMMIT | WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert!(at != 0);
        let title = at as *mut u32;
        // SAFETY: committed pages of ours, `WORDS` dwords of them.
        unsafe {
            for i in 0..WORDS {
                title.add(i).write_volatile(pattern(i));
            }
        }
        let read_title = |i: usize| {
            // SAFETY: inside the allocation.
            unsafe { title.add(i).read_volatile() }
        };
        let live = host.uav_buffer(bytes as u64).expect("a buffer");
        let shadow = Shadow::imaged_on(live.clone(), at as u64, bytes as u64);
        let mut rig = crate::inplace::Rig::new(&host.device).expect("a rig");
        // SAFETY: plain creation on a live device.
        let own: ID3D12Fence =
            unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("a fence");
        let mut fenced = 0u64;

        // 1. The first take brings the whole copy up.
        let planned = plan(&[(shadow.clone(), at, at + bytes)]);
        assert_eq!(planned.len(), 1);
        assert_eq!(
            planned[0].1,
            [ImageRun {
                at: 0,
                len: bytes,
                words: false
            }]
        );
        let first = take(host, planned, Vec::new()).expect("a take");
        assert!(first.capture.is_some());
        let (done_first, behind) = recorded(host, first, sender);
        let done_first = done_first.expect("a prelude");
        assert!(behind.is_none());
        fenced += 1;
        settled(host, &own, fenced);
        let up = words(&rig.fetch(&live, 0, bytes).expect("LIVE"));
        assert!(
            up.iter().enumerate().all(|(i, &w)| w == pattern(i)),
            "LIVE is the title's bytes"
        );
        done(done_first);

        // 2. Shaders may write the first 4 KiB; the title writes in them too.
        shadow.writing(at, 4096);
        // SAFETY: inside the allocation.
        unsafe { title.add(2).write_volatile(0xAAAA_0001) };
        let planned = plan(&[(shadow.clone(), at, at + bytes)]);
        assert!(
            planned.iter().flat_map(|p| &p.1).any(|r| r.words),
            "a run under a declared range is merged by dword"
        );
        let declared: Vec<Declared> = vec![(shadow.clone(), vec![(at, at + 4096)])];
        let second = take(host, planned, declared).expect("a take");
        assert_eq!(second.fresh.len(), 1, "twins are made for a declared copy");
        let (done_second, behind) = recorded(host, second, sender);
        let mut done_second = done_second.expect("a prelude and a gather");
        let gather = behind.expect("a gather");
        fenced += 1;
        settled(host, &own, fenced);
        // A shader writes dword 100; the gather finds it.
        rig.store(&live, 400, &0x0BAD_F00Du32.to_le_bytes())
            .expect("a store");
        // SAFETY: a closed list of ours.
        unsafe { host.queue.ExecuteCommandLists(&[Some(gather)]) };
        fenced += 1;
        settled(host, &own, fenced);
        let now = words(&rig.fetch(&live, 0, bytes).expect("LIVE"));
        assert_eq!(now[2], 0xAAAA_0001, "the title's write was merged by dword");
        assert_eq!(now[100], 0x0BAD_F00D);
        let (seen, gathered) = shadow.image_twins().expect("twins");
        let seen_now = words(&rig.fetch(seen, 0, bytes).expect("SEEN"));
        let gathered_now = words(&rig.fetch(gathered, 0, bytes).expect("GATHERED"));
        assert_eq!(seen_now[2], 0xAAAA_0001);
        assert_eq!(
            seen_now[100],
            pattern(100),
            "SEEN is title memory as the card learned it"
        );
        assert_eq!(gathered_now[2], 0xAAAA_0001);
        assert_eq!(
            gathered_now[100], 0x0BAD_F00D,
            "GATHERED is LIVE as it was looked at"
        );
        // The landing writes the shader's dword and leaves the title's own.
        land(host, &mut [&mut done_second]);
        assert_eq!(read_title(100), 0x0BAD_F00D);
        assert_eq!(read_title(2), 0xAAAA_0001);
        assert_eq!(read_title(3), pattern(3));
        shadow.copy_back_done(&[(at, at + 4096)]);
        done(done_second);

        // 3. The next take applies what was landed to SEEN, if the gate still
        // holds it (another test's capture may have taken it off the list).
        let planned = plan(&[(shadow.clone(), at, at + bytes)]);
        if let Some(third) = take(host, planned, Vec::new()) {
            let applied = !third.applies.is_empty();
            let (done_third, behind) = recorded(host, third, sender);
            assert!(behind.is_none());
            fenced += 1;
            settled(host, &own, fenced);
            let live_now = words(&rig.fetch(&live, 0, bytes).expect("LIVE"));
            assert_eq!(
                live_now[100], 0x0BAD_F00D,
                "a landed value does not undo the shader's"
            );
            assert_eq!(live_now[2], 0xAAAA_0001);
            if applied {
                let seen_now = words(&rig.fetch(seen, 0, bytes).expect("SEEN"));
                assert_eq!(seen_now[100], 0x0BAD_F00D, "the stream was applied to SEEN");
            }
            if let Some(done_third) = done_third {
                done(done_third);
            }
        }
        // SAFETY: the allocation made above.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// Twins made ahead of a take (on a recording thread, where a shader write
    /// was declared) and not filled yet: a take that plans the copy without
    /// declaring it claims them, fills them from LIVE in its prelude, and
    /// merges its by-dword run against the filled twins, so the title's change
    /// reaches LIVE.
    #[test]
    fn twins_made_ahead_are_filled_by_the_take_that_plans_the_copy() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        let Some(host) = crate::host::host() else {
            return;
        };
        let Some(copying) = queue::ensure(&host.device) else {
            return;
        };
        if passes::ensure(&host.device).is_none()
            || !ring::start(copying)
            || send::pass(host).is_none()
        {
            return;
        }
        let _one = crate::watch::one_view_test();
        const PAGE: usize = 64 << 10;
        const WATCH: u32 = 0x20_0000;
        const WORDS: usize = 17 * 1024;
        let bytes = WORDS * 4;
        // SAFETY: a fresh write-watched allocation of two pages, freed at the end.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                2 * PAGE,
                MEM_RESERVE | MEM_COMMIT | WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert!(at != 0);
        let title = at as *mut u32;
        // SAFETY: committed pages of ours, `WORDS` dwords of them.
        unsafe {
            for i in 0..WORDS {
                title.add(i).write_volatile(i as u32 + 1);
            }
        }
        let live = host.uav_buffer(bytes as u64).expect("a buffer");
        let shadow = Shadow::imaged_on(live.clone(), at as u64, bytes as u64);
        let mut rig = crate::inplace::Rig::new(&host.device).expect("a rig");
        // SAFETY: plain creation on a live device.
        let own: ID3D12Fence =
            unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("a fence");
        let mut fenced = 0u64;

        // The first take brings the copy up, with no twins.
        let planned = plan(&[(shadow.clone(), at, at + bytes)]);
        let first = take(host, planned, Vec::new()).expect("a take");
        assert_eq!(first.twinned, [false]);
        let (done_first, _) = record(host, first, false);
        fenced += 1;
        settled(host, &own, fenced);
        done(done_first.expect("a prelude"));

        // A recording thread makes the twins ahead; a shader write is pending
        // and the title changes a dword under it.
        assert_eq!(twins_ahead(host, &shadow), Some(true));
        shadow.writing(at, 4096);
        // SAFETY: inside the allocation.
        unsafe { title.add(2).write_volatile(0xAAAA_0001) };
        let planned = plan(&[(shadow.clone(), at, at + bytes)]);
        assert!(planned.iter().flat_map(|p| &p.1).any(|r| r.words));
        let second = take(host, planned, Vec::new()).expect("a take");
        assert_eq!(second.twinned, [true]);
        assert_eq!(second.fresh.len(), 1, "the take that plans the copy fills its twins");
        let (done_second, _) = record(host, second, false);
        fenced += 1;
        settled(host, &own, fenced);
        let now = words(&rig.fetch(&live, 0, bytes).expect("LIVE"));
        assert_eq!(now[2], 0xAAAA_0001, "the title's change reached LIVE");
        let (seen, _) = shadow.image_twins().expect("twins");
        let seen_now = words(&rig.fetch(seen, 0, bytes).expect("SEEN"));
        assert_eq!(seen_now[2], 0xAAAA_0001);
        assert_eq!(seen_now[3], 4, "the twins were filled from LIVE");
        done(done_second.expect("a prelude"));
        // SAFETY: the allocation made above.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// The census counts a refresh by why the copy is or is not imaged, and
    /// the under-writes figure only for copies the image would take.
    #[test]
    fn the_census_counts_by_why_a_copy_is_not_imaged() {
        let before: Vec<u64> = CENSUS.iter().map(|c| c.load(Relaxed)).collect();
        let under = CENSUS_UNDER.load(Relaxed);
        let imaged = Shadow::unbacked_imaged(0x10_0000, 0x1000);
        census(&imaged, 0x10_0000, 0x10_1000, 100);
        // Not on the card at all: why 1.
        let plain = Shadow::unbacked(0x20_0000, std::ptr::null_mut(), 0x1000, false);
        census(&plain, 0x20_0000, 0x20_1000, 7);
        // A refresh that copied nothing counts nothing.
        census(&plain, 0x20_0000, 0x20_1000, 0);
        // Carded but not on 4 bytes: why 5.
        let odd = Shadow::unbacked(0x30_0002, std::ptr::null_mut(), 0x1001, true);
        assert_eq!(odd.image_why(), 5);
        census(&odd, 0x30_0002, 0x30_1003, 9);
        let after: Vec<u64> = CENSUS.iter().map(|c| c.load(Relaxed)).collect();
        assert_eq!(after.len(), IMAGE_WHYS.len());
        assert!(after[0] >= before[0] + 100);
        assert!(after[1] >= before[1] + 7);
        assert!(after[5] >= before[5] + 9);
        // Nothing declared: none of it is under a shader's write.
        assert_eq!(CENSUS_UNDER.load(Relaxed), under);
    }
}
