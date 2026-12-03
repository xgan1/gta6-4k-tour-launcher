//! The close autopsy: what to do when the driver refuses a host list at its
//! close.
//!
//! A release driver does not say which command poisoned a list: `Close` only
//! returns `E_INVALIDARG`. The list's recording is still known, though. A
//! title list is written down as streams of calls ([`super::thin`]) and
//! translated on a thread of ours, so after a refusal the same calls can be
//! translated again, on a list of our own, a prefix at a time, and closed
//! each time. The list is poisoned for good by its first bad command, so
//! "the prefix is refused" holds from one call on, and a binary search finds
//! that call in about log2 of the list's calls translations.
//!
//! This runs only after a close has failed; the normal path pays one branch on
//! the `Result` of the close. `VICTORY_CLOSE_AUTOPSY` (read once):
//!
//! - `0`: off. A failed close ends the run with the text it always had.
//! - `1` (default): the call is searched for and logged, and the run ends
//!   with its name in the failure text.
//! - `2`: as `1`, then the list is translated once more with the call left
//!   out (or, if a step of the close was refused, closed without that step)
//!   and the run goes on if that list closes. What is lost by that: a seed a
//!   view consumed is not given again, and the effect of the call left out is
//!   missing from that frame. Not done (the run ends as in `1`): for a list
//!   that holds work of ours that cannot be run twice ([`super::External`],
//!   upscaling), and for a refused copy or resolve of a texture, which
//!   marked its destination as written by the host for good
//!   ([`crate::texture::host_written`]) where nothing here can undo it.
//!
//! What is read here, and where the translation again differs from the first
//! one, is written at [`probe`] and [`survive`].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE3D};

use super::thin::{self, BARRIER, CLOSE, COPY_TEXTURE, EXTERNAL, OP_COPY_RESOURCE, OP_COPY_RESOURCE_X, OP_RESOLVE, RESET, UPLOAD};
use super::{CopyLocation, List, This};
use crate::host::{CLOSE_STEPS, HostList, quiet};

/// How many failed closes get an autopsy in one process. A list that fails
/// again and again is not worth a second look each time (and a replay that
/// fails must never begin another).
const MOST_RUNS: u32 = 4;

/// Failed closes looked at so far.
static RUNS: AtomicU32 = AtomicU32::new(0);

/// Lists that did not close and went on after the autopsy (mode 2).
static SURVIVED: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_CLOSE_AUTOPSY` as a mode: unset is 1; anything but 0, 1 and 2 is
/// 1 as well, said once.
pub(super) fn parse_mode(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        None | Some("1") => 1,
        Some("0") => 0,
        Some("2") => 2,
        Some(other) => {
            tracing::warn!(value = other, "VICTORY_CLOSE_AUTOPSY is 0, 1 or 2: taken as 1");
            1
        }
    }
}

/// The mode, read once.
fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| parse_mode(std::env::var("VICTORY_CLOSE_AUTOPSY").ok().as_deref()))
}

/// One call of a recording: in which of its streams, where its header word
/// is, its word `op` and how many words of arguments follow the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Call {
    pub(super) stream: usize,
    pub(super) at: usize,
    pub(super) op: u64,
    pub(super) len: usize,
}

/// The calls of `streams`, in order, and how many words are left unread: a
/// stream whose last header claims more words than there are ends the walk
/// there (the translation itself would index past the end; this must not).
pub(super) fn calls(streams: &[&[u64]]) -> (Vec<Call>, usize) {
    let mut found = Vec::new();
    for (stream, words) in streams.iter().enumerate() {
        let mut at = 0;
        while at < words.len() {
            let (op, len) = (words[at] & 0xffff, (words[at] >> 16) as usize);
            let end = at.checked_add(1).and_then(|n| n.checked_add(len)).filter(|&end| end <= words.len());
            let Some(end) = end else {
                return (found, words.len() - at);
            };
            found.push(Call { stream, at, op, len });
            at = end;
        }
    }
    (found, 0)
}

/// The argument words of `call`.
fn arguments<'a>(streams: &[&'a [u64]], call: &Call) -> &'a [u64] {
    &streams[call.stream][call.at + 1..call.at + 1 + call.len]
}

/// The words of the first `k` calls, as one stream to translate: without
/// `skip` (a call's index), and without the calls that cannot be made twice:
/// uploads and work of ours ([`super::External`]) were boxed and taken out of
/// the stream by the first translation (their words now name freed memory),
/// and the close is the caller's. (The title's clears of unordered access
/// views are plain words, [`thin::put_clear_uav`], and are kept.)
pub(super) fn prefix(streams: &[&[u64]], calls: &[Call], k: usize, skip: Option<usize>) -> Vec<u64> {
    let mut words = Vec::new();
    for (i, call) in calls.iter().enumerate().take(k) {
        if Some(i) == skip || call.op == UPLOAD || call.op == EXTERNAL || call.op == CLOSE {
            continue;
        }
        words.extend_from_slice(&streams[call.stream][call.at..=call.at + call.len]);
    }
    words
}

/// The least `k` in `1..=n` for which `probe(k)` holds, if `probe` holds from
/// some `k` on (a prefix that is refused is refused with more calls after
/// it); `None` if it does not hold for `n`. At most `1 + ceil(log2 n)` calls
/// of `probe`.
pub(super) fn first_failing(n: usize, mut probe: impl FnMut(usize) -> bool) -> Option<usize> {
    if n == 0 || !probe(n) {
        return None;
    }
    // `probe(hi)` holds, `probe(lo - 1)` does not (or `lo` is 1).
    let (mut lo, mut hi) = (1, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if probe(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Some(hi)
}

/// What the search found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Finding {
    /// The call with this index (in the recording) is the first whose
    /// prefix is refused. Never the reset that begins the recording.
    Call(usize),
    /// The list is refused with nothing but the reset that begins its
    /// recording: not a call's doing (a list of ours that cannot be used, a
    /// device that went).
    Unattributed,
    /// All the calls were taken; the close step with this index (0 based,
    /// [`HostList::close_step_name`]) recorded what the driver refused.
    Step(usize),
    /// The list closed when translated again.
    NotReproduced,
}

/// The ceiling of the base 2 logarithm of `n` (0 for 0 and 1).
const fn log2_ceil(n: usize) -> u32 {
    usize::BITS - n.saturating_sub(1).leading_zeros()
}

/// The most new host lists a search over `body` calls may need: one for each
/// translation that can be refused (the search over the calls, then the one
/// over the close steps, each `1 + ceil(log2 n)` translations, [`first_failing`])
/// and one for the report's own translation.
const fn lists_most(body: usize) -> u32 {
    (1 + log2_ceil(body)) + (1 + log2_ceil(CLOSE_STEPS)) + 1
}

/// What the answer to "is this list usable again" was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Renewed {
    /// The list had not been refused: it is reset by the next recording.
    Kept,
    /// A new host list took the place of the one that was refused.
    Made,
    /// The list was refused and a new host list could not be made.
    Failed,
    /// The list was refused and the most new host lists were made already.
    Most,
}

/// What is known of the host list the search translates on. A list whose
/// close the driver refused is left open and in error: Direct3D 12 resets only
/// a list that was closed, so the next recording of it (which begins with a
/// reset) cannot be made and a refused probe would end the search. A refused
/// list is spent for good: never reset, never given back; the next probe
/// gets a new host list with an allocator of its own, and there are only as
/// many of those as the search needs ([`lists_most`]).
struct Spent {
    /// The driver refused the close of the list as it is.
    spent: std::cell::Cell<bool>,
    /// New host lists made so far.
    made: std::cell::Cell<u32>,
    /// The most that may be made.
    most: u32,
}

impl Spent {
    fn new(most: u32) -> Self {
        Self { spent: std::cell::Cell::new(false), made: std::cell::Cell::new(0), most }
    }

    /// The driver refused the close of the list.
    fn refuse(&self) {
        self.spent.set(true);
    }

    /// Whether the list was refused and must go.
    fn is_spent(&self) -> bool {
        self.spent.get()
    }

    /// The list can be used for another recording: as it is, or after `make`
    /// (which puts a new host list in its place) if it was refused.
    fn renewed(&self, make: impl FnOnce() -> bool) -> Renewed {
        if !self.spent.get() {
            return Renewed::Kept;
        }
        if self.made.get() >= self.most {
            return Renewed::Most;
        }
        if !make() {
            return Renewed::Failed;
        }
        self.made.set(self.made.get() + 1);
        self.spent.set(false);
        Renewed::Made
    }
}

/// A list of our own that the recording is translated on again.
struct Scratch<'a> {
    list: This,
    streams: &'a [&'a [u64]],
    calls: &'a [Call],
    /// Translations made.
    probes: std::cell::Cell<u32>,
    /// Whether the host list of `list` can be used again, and how many were
    /// made for it.
    lists: Spent,
    /// Why the search cannot go on, if it cannot: a reset of the list was
    /// refused (it cannot be used, and nothing found with it can be
    /// trusted), or no new host list could be had.
    broken: std::cell::Cell<Option<&'static str>>,
    /// The refusal that was seen with the fewest calls: how many calls the
    /// prefix had and how many steps of the close were done. What is known
    /// when the search cannot go on.
    refused_at: std::cell::Cell<Option<(usize, usize)>>,
}

impl Scratch<'_> {
    /// The list is ready for a recording: a refused one gets a new host list
    /// ([`super::renew_host`]). `false` (and [`Scratch::broken`] says why) if
    /// it cannot be had.
    fn renew(&self) -> bool {
        let list = self.list;
        let why = match self.lists.renewed(|| super::renew_host(list)) {
            Renewed::Kept | Renewed::Made => return true,
            Renewed::Failed => "no new host list could be made for the list of our own",
            Renewed::Most => "the most new host lists were made for the list of our own",
        };
        self.broken.set(Some(why));
        false
    }

    /// What is known of the refusal so far, as words.
    fn known(&self) -> String {
        let Some((k, upto)) = self.refused_at.get() else {
            return "no translation was refused".to_string();
        };
        let last = self.calls.get(k.wrapping_sub(1)).map_or_else(|| "none".to_string(), |c| describe(self.streams, c));
        let steps = if upto > 1 { format!(" and {upto} steps of its close") } else { String::new() };
        format!("its first {k} calls{steps} were refused, the last of them call {}: {last}", k.wrapping_sub(1))
    }

    /// Lets the list go: given back to the lists nobody uses if it can be
    /// used again, else (it was refused, or a reset of it was) freed, with its
    /// descriptor slots given back, for good.
    fn finish(&self) {
        if self.broken.get().is_some() || self.lists.is_spent() {
            thin::discard_scratch(self.list);
            return;
        }
        // SAFETY: a list of ours that nothing else holds.
        unsafe { (*self.list.cast::<List>()).state.lock().unwrap_or_else(|e| e.into_inner()).tables_done(true) };
        // A replay cuts the list at a wait, and a part whose close was
        // refused stays in `earlier`: it is dropped here, neither reset nor
        // submitted, as the list's own reset does, so none goes to the pool.
        // SAFETY: as above.
        let list = unsafe { &mut *self.list.cast_mut().cast::<List>() };
        list.earlier.clear();
        list.gate.clear();
        thin::give_scratch(self.list);
    }

    /// Whether the first `k` calls, then the first `upto` steps of the
    /// close, are refused by the driver on the list of our own.
    ///
    /// The prefix is translated whole from its `RESET`, not only the state
    /// calls and the window around the one looked at: the work between
    /// them changes what the host list tracks (the states of textures that
    /// the next transition starts from, depth twins, unordered access
    /// barriers owed, indirect arguments, the mesh binding) and a shorter
    /// replay would record other barriers than the failed list had. The
    /// `RESET` empties what the list of our own held from the probe before.
    /// Closes the replay makes by itself (a list is cut at a wait for a
    /// memory value) are counted by [`quiet::quietly`], not fatal.
    ///
    /// Not the same as the first translation: uploads and work of ours are
    /// not made again ([`prefix`]), and a texture is not claimed again for
    /// an upload (that is done at a submission, which this is not).
    fn probe(&self, k: usize, upto: usize) -> bool {
        // A list whose close was refused by the probe before is not reset:
        // a new host list takes its place first.
        if self.broken.get().is_some() || !self.renew() {
            return false;
        }
        self.probes.set(self.probes.get() + 1);
        let words = prefix(self.streams, self.calls, k, None);
        let resets = quiet::resets_failed();
        // (On the scratch flag: the frame's passes over the heaps are left
        // for the lists that run, [`quiet::on_scratch`].)
        let (refused, cut_refused) = quiet::quietly_on_scratch(|| {
            thin::replay(self.list, &words);
            super::close_part(self.list, upto, usize::MAX).is_err()
        });
        // The close was refused: the list is open and in error, and is not
        // reset again.
        if refused {
            self.lists.refuse();
        }
        // A reset the driver refused (the list this replays on cannot be
        // used) is not an answer about any call.
        if quiet::resets_failed() != resets {
            self.broken.set(Some("a reset of the list of our own was refused"));
            return false;
        }
        let answer = refused || cut_refused > 0;
        // (The pair is compared: in the search over the close steps every
        // probe has the same calls and the fewest steps is what is kept.)
        if answer && self.refused_at.get().is_none_or(|least| (k, upto) < least) {
            self.refused_at.set(Some((k, upto)));
        }
        answer
    }
}

/// The call text of `call` ([`thin::describe_op`]).
fn describe(streams: &[&[u64]], call: &Call) -> String {
    thin::describe_op(call.op, arguments(streams, call))
}

/// Whether the driver refuses a copy between two formats
/// ([`crate::resource::copy_formats_refused`], the rule the copy loops of
/// `crate::list` decide by too): its message 0x36A, "formats incompatible".
fn explain_formats(a: u32, b: u32) -> Option<&'static str> {
    crate::resource::copy_formats_refused(a, b).then_some("formats incompatible")
}

/// The ways two textures' host descriptions differ that make the driver
/// refuse a copy of the one into the other (what its validation of a
/// resource copy compares: dimension, size, levels, format, samples).
fn explain_copy(a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC) -> Vec<&'static str> {
    let mut why = Vec::new();
    if a.Dimension != b.Dimension {
        why.push("dimensions differ");
    }
    if a.Width != b.Width {
        why.push("width differs");
    }
    if a.Height != b.Height {
        why.push("height differs");
    }
    if a.DepthOrArraySize != b.DepthOrArraySize {
        why.push("array size differs");
    }
    if a.MipLevels != b.MipLevels {
        why.push("levels differ");
    }
    // (A copy takes formats of one family: typed and typeless alike, or an
    // approved pair of the driver's.)
    if explain_formats(a.Format.0 as u32, b.Format.0 as u32).is_some() {
        why.push("format differs");
    }
    if a.SampleDesc.Count != b.SampleDesc.Count {
        why.push("sample counts differ");
    }
    why
}

/// The size of the level a subresource names: width, height and depth shifted
/// by the level, and for a block format rounded up to whole blocks (a copy of
/// a whole level of 2x2 texels takes the 4x4 block, and is no overrun).
fn level_size(desc: &D3D12_RESOURCE_DESC, sub: u32) -> [u32; 3] {
    let level = sub % u32::from(desc.MipLevels).max(1);
    let shrunk = |size: u64| (size >> level.min(63)).max(1).min(u64::from(u32::MAX)) as u32;
    let three = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    // (`element` reads a format number; the width of a block is 1 for the rest.)
    let block = crate::resource::element(desc.Format.0 as u32).map_or(1, |(_, w)| w.max(1) as u32);
    [
        shrunk(desc.Width).next_multiple_of(block),
        shrunk(u64::from(desc.Height)).next_multiple_of(block),
        if three { shrunk(u64::from(desc.DepthOrArraySize)) } else { 1 },
    ]
}

/// The ways a copy's place in a texture is refused: a subresource that is not
/// one of its levels and layers, and a box (`extent`, from `origin`) that
/// does not fit the level.
fn explain_location(desc: &D3D12_RESOURCE_DESC, sub: u32, extent: Option<[u32; 3]>, origin: [u32; 3]) -> Vec<&'static str> {
    let mut why = Vec::new();
    let levels = u32::from(desc.MipLevels).max(1);
    let three = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let layers = if three { 1 } else { u32::from(desc.DepthOrArraySize).max(1) };
    // Depth with stencil has a plane of each: the stencil's subresources
    // follow all of the depth's, and a copy of them is not out of range.
    let planes = crate::device::planes(desc.Format.0 as u32).unwrap_or(1);
    if sub >= levels.saturating_mul(layers).saturating_mul(planes) {
        why.push("subresource >= count");
        return why;
    }
    let [width, height, depth] = level_size(desc, sub);
    if let Some(extent) = extent {
        if origin[0].saturating_add(extent[0]) > width {
            why.push("box wider than the level");
        }
        if origin[1].saturating_add(extent[1]) > height {
            why.push("box taller than the level");
        }
        if origin[2].saturating_add(extent[2]) > depth {
            why.push("box deeper than the level");
        }
    }
    why
}

/// One resource of a call for the report: where it is, the title's and the
/// host's description ([`crate::resource::autopsy_line`]) and the state the
/// host list tracks for its copy.
fn resource_line(role: &str, this: This, list: Option<&HostList>) -> String {
    // (`made_copy` reads the resource: only one of ours is asked.)
    let copy = crate::resource::is_resource(this).then(|| crate::resource::made_copy(this)).flatten();
    let state = list
        .zip(copy)
        .and_then(|(list, copy)| list.tracked_state(&copy))
        .map_or(String::new(), |state| format!("; the list tracks state {state:#x}"));
    format!("{role} {this:?}: {}{state}", crate::resource::autopsy_line(this))
}

/// The lines about the resources a call names: each one's descriptions, and
/// what the descriptions say about why a copy of one into another, or a
/// subresource of one, is refused. `list`: a host list that replayed the calls
/// before this one, for the states it tracks.
fn resources(streams: &[&[u64]], call: &Call, list: Option<&HostList>) -> Vec<String> {
    let w = arguments(streams, call);
    let word = |i: usize| w.get(i).copied().unwrap_or(0);
    let mut lines = Vec::new();
    match call.op {
        op if op == OP_COPY_RESOURCE || op == OP_COPY_RESOURCE_X => {
            let (dst, src) = (word(0) as This, word(1) as This);
            lines.push(resource_line("destination", dst, list));
            lines.push(resource_line("source", src, list));
            if let (Some(a), Some(b)) = (crate::resource::host_desc(dst), crate::resource::host_desc(src)) {
                lines.push(format!("host copies: {:?}; formats: {:?}", explain_copy(&a, &b), explain_formats(a.Format.0 as u32, b.Format.0 as u32)));
            }
        }
        OP_RESOLVE => {
            let (dst, src) = (word(0) as This, word(2) as This);
            lines.push(resource_line("destination", dst, list));
            lines.push(resource_line("source", src, list));
            for (role, this, sub) in [("destination", dst, word(1) as u32), ("source", src, word(3) as u32)] {
                if let Some(desc) = crate::resource::host_desc(this) {
                    lines.push(format!("{role} subresource {sub}: {:?}", explain_location(&desc, sub, None, [0; 3])));
                }
            }
        }
        COPY_TEXTURE => {
            let step = size_of::<CopyLocation>().div_ceil(8);
            let boxed = (word(1) >> 32) != 0;
            let needs = 2 + 2 * step + if boxed { 3 } else { 0 };
            if w.len() < needs {
                lines.push(format!("a copy of {} words, {needs} needed", w.len()));
                return lines;
            }
            let origin = [word(0) as u32, (word(0) >> 32) as u32, word(1) as u32];
            // SAFETY: both locations lie in the call's words (checked above),
            // which are those the title's call wrote; unaligned reads.
            let (dst, src) = unsafe {
                (
                    std::ptr::read_unaligned(w[2..].as_ptr().cast::<CopyLocation>()),
                    std::ptr::read_unaligned(w[2 + step..].as_ptr().cast::<CopyLocation>()),
                )
            };
            // The box is six u32: left, top, front, right, bottom, back.
            let source_box: Option<[u32; 6]> = boxed.then(|| {
                let b = &w[2 + 2 * step..];
                [b[0] as u32, (b[0] >> 32) as u32, b[1] as u32, (b[1] >> 32) as u32, b[2] as u32, (b[2] >> 32) as u32]
            });
            let extent = source_box.map(|b| [b[3].saturating_sub(b[0]), b[4].saturating_sub(b[1]), b[5].saturating_sub(b[2])]);
            lines.push(resource_line("destination", dst.resource, list));
            lines.push(resource_line("source", src.resource, list));
            // Without a box the copy takes the whole source subresource, so
            // its size is what the destination must hold.
            let copied = extent.or_else(|| {
                (src.kind == 0).then(|| crate::resource::host_desc(src.resource).map(|desc| level_size(&desc, src.footprint.offset as u32))).flatten()
            });
            // (A subresource index is carried in the footprint's offset.)
            if dst.kind == 0
                && let Some(desc) = crate::resource::host_desc(dst.resource)
            {
                let sub = dst.footprint.offset as u32;
                lines.push(format!(
                    "destination subresource {sub} at {origin:?}, box {extent:?}, copies {copied:?}: {:?}",
                    explain_location(&desc, sub, copied, origin)
                ));
            }
            if src.kind == 0
                && let Some(desc) = crate::resource::host_desc(src.resource)
            {
                let sub = src.footprint.offset as u32;
                let from = source_box.map_or([0; 3], |b| [b[0], b[1], b[2]]);
                lines.push(format!("source subresource {sub} from {from:?}, box {extent:?}: {:?}", explain_location(&desc, sub, extent, from)));
            }
            // The title's copy as the host takes it: the two formats, and
            // whether both sides are one host object.
            if let (Some(a), Some(b)) = (crate::resource::host_desc(dst.resource), crate::resource::host_desc(src.resource)) {
                lines.push(format!(
                    "host formats {} and {}: {:?}; one host object: {}",
                    a.Format.0,
                    b.Format.0,
                    explain_formats(b.Format.0 as u32, a.Format.0 as u32),
                    crate::resource::made_copy(dst.resource).zip(crate::resource::made_copy(src.resource)).is_some_and(|(x, y)| std::sync::Arc::ptr_eq(&x, &y))
                ));
            }
            // Each view placed over the destination before this copy gets the
            // copy too (`crate::resource::placed_twins`): the subresource the
            // loop names and what the host says of it, which this line of the
            // report is the only place to show.
            if dst.kind == 0
                && let Some(dst_desc) = crate::resource::host_desc(dst.resource)
            {
                let dst_levels = crate::resource::texture_memory(dst.resource).map_or(1, |(_, d)| {
                    // SAFETY: 56 bytes in the description's layout.
                    (unsafe { std::ptr::from_ref(&d).cast::<[u32; 14]>().read_unaligned() }[7] >> 16).max(1)
                });
                let sub = dst.footprint.offset as u32;
                let (level, layer) = (sub % dst_levels, sub / dst_levels);
                for (twin, twin_levels) in crate::resource::placed_twins(dst.resource).into_iter().take(16) {
                    lines.push(resource_line("twin", twin, list));
                    // The decisions of the loop in `crate::list`: a twin of
                    // fewer levels than the destination's level is left out,
                    // one the host refuses the copy of is seeded at its next
                    // use, the rest are copied into the same level and layer.
                    if level >= twin_levels.max(1) {
                        lines.push(format!("twin (levels {twin_levels}) left out: fewer levels than the level {level}"));
                        continue;
                    }
                    let named = level + layer * twin_levels.max(1);
                    let Some(desc) = crate::resource::host_desc(twin) else {
                        lines.push(format!("twin subresource {named}: no host copy made"));
                        continue;
                    };
                    let refused = explain_formats(dst_desc.Format.0 as u32, desc.Format.0 as u32);
                    if refused.is_some() {
                        lines.push(format!("twin (levels {twin_levels}) seeded, not copied: formats {} and {}: {refused:?}", dst_desc.Format.0, desc.Format.0));
                        continue;
                    }
                    lines.push(format!(
                        "twin subresource {named} (levels {twin_levels}) at {origin:?}, copies {copied:?}: {:?}; formats {} and {}",
                        explain_location(&desc, named, copied, origin),
                        dst_desc.Format.0,
                        desc.Format.0
                    ));
                }
            }
        }
        BARRIER => {
            // The barriers follow the count, four words each: type and flags,
            // the resource, then the subresource and state before (a
            // transition) or the second resource (aliasing), then the state
            // after ([`super::Barrier`]).
            let count = (word(0) as usize).min(w.len().saturating_sub(1) / 4).min(32);
            for i in 0..count {
                let e = &w[1 + i * 4..5 + i * 4];
                let (kind, flags, resource) = (e[0] as u32, (e[0] >> 32) as u32, e[1] as This);
                match kind {
                    0 => {
                        lines.push(format!(
                            "barrier {i}: transition, flags {flags:#x}, subresource {:#x}, from {:#x} to {:#x}",
                            e[2] as u32,
                            e[2] >> 32,
                            e[3]
                        ));
                        lines.push(resource_line("  resource", resource, list));
                    }
                    1 => {
                        lines.push(format!("barrier {i}: aliasing, flags {flags:#x}"));
                        lines.push(resource_line("  before", resource, list));
                        lines.push(resource_line("  after", e[2] as This, list));
                    }
                    2 => lines.push(format!("barrier {i}: unordered access, flags {flags:#x}, resource {resource:?}")),
                    other => lines.push(format!("barrier {i}: type {other}, flags {flags:#x}")),
                }
            }
        }
        _ => {}
    }
    lines
}

/// The calls of the recording that cannot be translated again (work of ours,
/// [`super::External`]), by index: left out of every translation here.
fn left_out(found: &[Call], body: usize) -> Vec<usize> {
    found.iter().take(body).enumerate().filter(|(_, c)| c.op == EXTERNAL).map(|(i, _)| i).collect()
}

/// `left_out` as the words of a line: how many, and the first of their places.
fn left_out_text(left_out: &[usize]) -> String {
    const SHOWN: usize = 16;
    let shown: Vec<String> = left_out.iter().take(SHOWN).map(usize::to_string).collect();
    let more = if left_out.len() > SHOWN { ", ..." } else { "" };
    format!("{} calls cannot be translated again (work of ours; calls {}{more})", left_out.len(), shown.join(", "))
}

/// What was found, as the words the log and the failure text use: for a call,
/// the call itself (its line, [`describe`]), not only its place.
fn text_of(streams: &[&[u64]], found: &[Call], finding: Finding, left_out: &[usize]) -> String {
    match finding {
        Finding::Call(i) => {
            let call = found.get(i).map_or_else(|| "none".to_string(), |c| describe(streams, c));
            format!("first refused at call {i}: {call}")
        }
        Finding::Unattributed => "refused with only its reset: not a call's doing".to_string(),
        Finding::Step(j) => format!("refused at close step {j} ({})", HostList::close_step_name(j)),
        // Without the calls that cannot be translated again the list may be
        // refused for one of them: not a race, then.
        Finding::NotReproduced if !left_out.is_empty() => {
            format!("not reproduced without {}", left_out_text(left_out))
        }
        Finding::NotReproduced => "not reproduced: the list was valid when translated again".to_string(),
    }
}

/// What came of it.
enum Outcome {
    /// The list was translated again and closed: the run goes on.
    Survived,
    /// The run ends; the text names what was found.
    Named(String),
    /// The run ends; the text says what was found but names no command, so
    /// the failure keeps the hint to run a diagnostics build that does.
    Told(String),
}

/// A close of the host list of `back` failed with `error` at the end of
/// `stream` (`kept`: the streams of the recording translated before, in
/// order). Whether the list is closed after all (mode 2); otherwise the run
/// ends here with what was found in the text.
pub(super) fn after_failed_close(kind: u32, back: This, kept: &[Vec<u64>], stream: &[u64], error: windows::core::Error) -> bool {
    let plain = format!("a host command list did not close ({error}): a command recorded into it was invalid");
    let mode = mode();
    if mode == 0 {
        crate::host::fail(format_args!("{plain}"));
    }
    // The refusal first, in the log: what follows replays the recording on
    // lists of ours, and anything that goes wrong there must not take the
    // line that says what failed with it.
    tracing::error!("{plain}");
    // A refusal that is not the driver's verdict on a command (a device that
    // went, an out of memory) has no call to look for, and replaying the
    // recording would only be refused again for the same reason.
    let code = error.code();
    if (code != E_INVALIDARG && code != E_FAIL) || crate::host::device_removed() {
        crate::host::fail(format_args!("{plain}"));
    }
    let run = RUNS.fetch_add(1, Relaxed);
    let streams: Vec<&[u64]> = kept.iter().map(Vec::as_slice).chain(std::iter::once(stream)).collect();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| investigate(kind, back, &streams, mode, run < MOST_RUNS)));
    match outcome {
        Ok(Some(Outcome::Survived)) => true,
        Ok(Some(Outcome::Named(text))) => crate::host::fail_named(format_args!("{plain}; the close autopsy: {text}")),
        Ok(Some(Outcome::Told(text))) => crate::host::fail(format_args!("{plain}; the close autopsy: {text}")),
        // Past the last autopsy, or one that could not read the recording
        // (or panicked): the text a failed close always had.
        Ok(None) | Err(_) => crate::host::fail(format_args!("{plain}")),
    }
}

/// Whether the call with word `op`, left out of a second translation, leaves
/// something behind that the second translation cannot undo: a copy or
/// resolve into a texture marked it as written by the host
/// ([`crate::texture::host_written`], a set of the process that a reset of the
/// list does not clear), and it would stay so with no copy made.
fn marks_destination(op: u64) -> bool {
    op == OP_COPY_RESOURCE || op == OP_COPY_RESOURCE_X || op == COPY_TEXTURE || op == OP_RESOLVE
}

/// The search, the report and, in mode 2, the second translation. `None`:
/// nothing to say (no autopsy left, an unreadable recording, a list of ours
/// that could not be used, or mode 2 without an autopsy left whose second
/// translation also failed).
fn investigate(kind: u32, back: This, streams: &[&[u64]], mode: u8, autopsy: bool) -> Option<Outcome> {
    let (found, unread) = calls(streams);
    // The recording ends with its close, which is the caller's.
    let body = found.len() - usize::from(found.last().is_some_and(|c| c.op == CLOSE));
    if found.first().is_none_or(|c| c.op != RESET) || body == 0 {
        tracing::error!(kind, calls = found.len(), unread, "close autopsy: a recording that does not begin with its reset");
        return None;
    }
    let left_out = left_out(&found, body);
    if !autopsy {
        // The autopsies are used: mode 2 translates the list again as it was
        // (not one that holds work of ours, which cannot be run twice).
        if mode == 2 && left_out.is_empty() {
            return survive(back, streams, &found, body, None, usize::MAX, "no autopsy left").then_some(Outcome::Survived);
        }
        return None;
    }
    let scratch = Scratch {
        list: thin::scratch_list(kind),
        streams,
        calls: &found,
        probes: std::cell::Cell::new(0),
        lists: Spent::new(lists_most(body)),
        broken: std::cell::Cell::new(None),
        refused_at: std::cell::Cell::new(None),
    };
    // The first call whose prefix is refused; else the close step.
    let finding = if let Some(k) = first_failing(body, |k| scratch.probe(k, 1)) {
        // (Only the reset: it names no call.)
        if k == 1 { Finding::Unattributed } else { Finding::Call(k - 1) }
    } else if let Some(j) = first_failing(CLOSE_STEPS, |j| scratch.probe(body, j)) {
        Finding::Step(j - 1)
    } else {
        Finding::NotReproduced
    };
    if let Some(why) = scratch.broken.get() {
        // The search cannot go on (the driver refused a reset of the list of
        // ours, or no new host list could be had): what it found before is
        // not trusted as a finding, but what was refused is told. The run
        // ends with the text of the close that failed.
        tracing::error!(
            translations = scratch.probes.get(),
            new_lists = scratch.lists.made.get(),
            "close autopsy: the search cannot go on ({why}): nothing found; known so far: {}",
            scratch.known()
        );
        scratch.finish();
        return None;
    }
    let text = text_of(streams, &found, finding, &left_out);
    report(kind, streams, &found, body, unread, &scratch, finding, &text, &left_out);
    // The list of our own goes back, closed ([`report`] closed it again after
    // reading it) with its tables' slots given back, as a submitted list gives
    // them; one that was refused, or reset in vain, is freed instead.
    scratch.finish();
    if mode == 2 {
        let (skip, leave) = match finding {
            Finding::Call(i) => (Some(i), usize::MAX),
            Finding::Step(j) => (None, j),
            Finding::Unattributed | Finding::NotReproduced => (None, usize::MAX),
        };
        // What a second translation cannot make again, or cannot undo, ends
        // the run as in mode 1.
        let refused = if finding == Finding::Unattributed {
            Some("it was refused with only its reset".to_string())
        } else if !left_out.is_empty() {
            Some(left_out_text(&left_out))
        } else if matches!(finding, Finding::Call(i) if marks_destination(found[i].op)) {
            Some("the call marked its destination texture as written by the host".to_string())
        } else {
            None
        };
        match refused {
            Some(why) => tracing::warn!("close autopsy: the list is not translated again: {why}"),
            None if survive(back, streams, &found, body, skip, leave, &text) => return Some(Outcome::Survived),
            None => {}
        }
    }
    match finding {
        // No command is named: the failure keeps the hint to run a diagnostics
        // build that names it.
        Finding::NotReproduced | Finding::Unattributed => Some(Outcome::Told(text)),
        Finding::Call(_) | Finding::Step(_) => Some(Outcome::Named(text)),
    }
}

/// The log lines of a finding: one error line with the numbers and the call,
/// and a warning line for each of the calls up to it and for each resource it
/// names. `text`: what was found ([`text_of`]); `left_out`: the calls that
/// were not translated again.
///
/// Leaves the list of our own closed: the calls before the one found are
/// translated on it once more to read the states the host list tracked, and
/// a list that goes back to the lists nobody uses must not be left recording.
#[allow(clippy::too_many_arguments)]
fn report(kind: u32, streams: &[&[u64]], found: &[Call], body: usize, unread: usize, scratch: &Scratch, finding: Finding, text: &str, left_out: &[usize]) {
    let call = |i: usize| found.get(i).map_or_else(|| "none".to_string(), |c| describe(streams, c));
    let calls_left = if left_out.is_empty() || finding == Finding::NotReproduced { String::new() } else { format!("; {}", left_out_text(left_out)) };
    tracing::error!(
        "close autopsy: list kind {kind}, {} streams, {body} calls ({unread} words unread), {} translations; reproduced: {}; {text}{calls_left}",
        streams.len(),
        scratch.probes.get(),
        if matches!(finding, Finding::NotReproduced | Finding::Unattributed) { "no" } else { "yes" },
    );
    let Finding::Call(i) = finding else {
        return;
    };
    // The calls before it, to tell what it follows.
    for before in i.saturating_sub(2)..i {
        tracing::warn!("close autopsy: call {before}: {}", call(before));
    }
    // The states the host list tracked just before the call: the calls before
    // it translated once more on the list of our own, read while it is open
    // and then closed (its words, which the records point into, stay alive
    // until then).
    let words = prefix(streams, found, i, None);
    // The last probe may have left the list refused: a new host list first.
    if !scratch.renew() {
        tracing::warn!("close autopsy: the resources of the call are not read: no host list for the calls before it");
        return;
    }
    let resets = quiet::resets_failed();
    let (lines, refused) = quiet::quietly_on_scratch(|| {
        if i > 0 {
            thin::replay(scratch.list, &words);
        }
        let lines = resources(streams, &found[i], super::host_list_held(scratch.list));
        // (A refusal is not looked at, only that the list is spent by it:
        // the state of the list is what matters here.)
        let spent = i > 0 && quiet::resets_failed() == resets && super::close_part(scratch.list, CLOSE_STEPS, usize::MAX).is_err();
        (lines, spent)
    })
    .0;
    if refused {
        scratch.lists.refuse();
    }
    if quiet::resets_failed() != resets {
        // The list was not reset and is not closed: it is not given back.
        scratch.broken.set(Some("a reset of the list of our own was refused"));
    }
    for line in lines {
        tracing::warn!("close autopsy: {line}");
    }
}

/// Translates the recording again on the list `back` itself (mode 2), without
/// the call `skip` or the close step `leave`, and closes it: whether the
/// driver took it. `why`: what was found, for the line it logs.
///
/// Differences from the first translation, each so that nothing is made
/// twice or lost:
/// - the list's host list, whose close was refused and which cannot be reset,
///   is replaced by a new one ([`super::renew_host`]) before the recording
///   (which begins with a reset) is translated, and let go of;
/// - the upload memory the first one gave the list is taken out before the
///   reset (which clears it) and put back: the card reads it at the
///   submission, and the words that name it are not translated again;
/// - the host work and buffer refreshes of the list's steps are taken out
///   before the reset and put back after it ([`HostList::carry_out`]): some
///   of them are not recorded by any call (the frame's passes over the
///   descriptor heaps, done once a frame), so a second translation could not
///   make them again;
/// - the caller has seen that the recording holds no work of ours
///   ([`super::External`]), which cannot be run twice, and that the call left
///   out does not mark its destination ([`marks_destination`]);
/// - the reset clears the rest of what the failed list had deferred and
///   tracked, so each is recorded once.
fn survive(back: This, streams: &[&[u64]], found: &[Call], body: usize, skip: Option<usize>, leave: usize, why: &str) -> bool {
    let words = prefix(streams, found, body, skip);
    // SAFETY: a list of ours, which this recording owns until it is translated.
    let uploads = unsafe { &(*back.cast::<List>()).uploads };
    let held = std::mem::take(&mut *uploads.lock().unwrap_or_else(|e| e.into_inner()));
    let carried = super::host_list_held(back).map(HostList::carry_out);
    // The host list of `back` had its close refused: it is open and in error
    // and cannot be reset, which is how the recording begins. A new one takes
    // its place for the submission, and the refused one is let go of.
    let renewed = super::renew_host(back);
    let resets = quiet::resets_failed();
    let (_, cut_refused) = quiet::quietly(|| {
        if renewed {
            thin::replay(back, &words);
        }
    });
    uploads.lock().unwrap_or_else(|e| e.into_inner()).extend(held);
    if let (Some(host), Some(carried)) = (super::host_list_held(back), carried) {
        host.carry_in(carried);
    }
    if !renewed {
        tracing::error!("close autopsy: no new host list could be made to translate the list again ({why})");
        return false;
    }
    if quiet::resets_failed() != resets {
        tracing::error!("close autopsy: a reset of the list was refused when translating it again ({why})");
        return false;
    }
    if cut_refused > 0 || super::close_part(back, CLOSE_STEPS, leave).is_err() {
        tracing::error!("close autopsy: the list was refused again when translated without it ({why})");
        return false;
    }
    let survived = SURVIVED.fetch_add(1, Relaxed) + 1;
    if survived <= 16 || survived.is_multiple_of(64) {
        tracing::warn!(survived, "a host list that did not close was translated again and closed ({why})");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::thin::CLEAR_UAV;
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

    /// A call as `Front::put` writes it: the word `op | len << 16`, then the
    /// arguments.
    fn written(op: u64, args: &[u64]) -> Vec<u64> {
        let mut words = vec![op | (args.len() as u64) << 16];
        words.extend_from_slice(args);
        words
    }

    /// The calls of a recording `RESET, DRAW, COPY_RESOURCE, DRAW, CLOSE`,
    /// in two streams (the cut between streams is where the title's thread
    /// stopped writing).
    fn recording() -> (Vec<u64>, Vec<u64>) {
        let draw = || written(thin::describe_test::DRAW, &[3, 1, 0, 0]);
        let mut first = written(RESET, &[0x44]);
        first.extend(draw());
        let mut second = written(OP_COPY_RESOURCE, &[0x10, 0x10]);
        second.extend(draw());
        second.extend(written(CLOSE, &[]));
        (first, second)
    }

    /// The search finds the least failing prefix wherever the call is, and
    /// asks a few times.
    #[test]
    fn first_failing_finds_the_least_prefix() {
        for n in [1usize, 2, 3, 7, 64, 1000] {
            for offender in [1, n.div_ceil(2), n] {
                let mut asked = 0;
                let found = first_failing(n, |k| {
                    asked += 1;
                    k >= offender
                });
                assert_eq!(found, Some(offender), "n {n}");
                let most = (usize::BITS - (n - 1).leading_zeros()) as usize + 2;
                assert!(asked <= most, "{asked} asks for {n} calls");
            }
        }
        // A list that is not refused whole is not refused.
        assert_eq!(first_failing(9, |_| false), None);
        assert_eq!(first_failing(0, |_| true), None);
    }

    /// Calls are found over streams with their place; a header that claims
    /// more than there is ends the walk.
    #[test]
    fn calls_walk_the_streams() {
        let (a, b) = recording();
        let streams: [&[u64]; 2] = [&a, &b];
        let (found, unread) = calls(&streams);
        assert_eq!(unread, 0);
        let ops: Vec<u64> = found.iter().map(|c| c.op).collect();
        assert_eq!(ops, [RESET, thin::describe_test::DRAW, OP_COPY_RESOURCE, thin::describe_test::DRAW, CLOSE]);
        assert_eq!(found[0], Call { stream: 0, at: 0, op: RESET, len: 1 });
        assert_eq!(found[2], Call { stream: 1, at: 0, op: OP_COPY_RESOURCE, len: 2 });
        assert_eq!(found[4].stream, 1);
        // A last header that names words that are not there.
        let mut cut = a.clone();
        cut.push(OP_COPY_RESOURCE | 2 << 16);
        cut.push(7);
        let (found, unread) = calls(&[cut.as_slice()]);
        assert_eq!((found.len(), unread), (2, 2));
        let (found, unread) = calls(&[[u64::MAX].as_slice()]);
        assert_eq!((found.len(), unread), (0, 1));
    }

    /// A prefix keeps the words of the calls it takes, but for those that
    /// cannot be made twice and the one left out.
    #[test]
    fn a_prefix_drops_what_cannot_be_made_twice() {
        let mut a = written(RESET, &[0x44]);
        a.extend(written(UPLOAD, &[0xdead]));
        a.extend(written(EXTERNAL, &[0xbeef]));
        a.extend(written(OP_COPY_RESOURCE, &[1, 2]));
        a.extend(written(thin::describe_test::DRAW, &[3, 1, 0, 0]));
        a.extend(written(CLOSE, &[]));
        let streams: [&[u64]; 1] = [&a];
        let (found, _) = calls(&streams);
        let all = prefix(&streams, &found, found.len(), None);
        let mut kept = written(RESET, &[0x44]);
        kept.extend(written(OP_COPY_RESOURCE, &[1, 2]));
        kept.extend(written(thin::describe_test::DRAW, &[3, 1, 0, 0]));
        assert_eq!(all, kept);
        // Left out: exactly the call asked for.
        let mut without = written(RESET, &[0x44]);
        without.extend(written(thin::describe_test::DRAW, &[3, 1, 0, 0]));
        assert_eq!(prefix(&streams, &found, found.len(), Some(3)), without);
        assert_eq!(prefix(&streams, &found, 2, None), written(RESET, &[0x44]));
    }

    /// A call that is refused without a device: the search names the copy of
    /// a resource into itself and the calls before it.
    #[test]
    fn the_report_names_the_call_that_is_refused() {
        let (a, b) = recording();
        let streams: [&[u64]; 2] = [&a, &b];
        let (found, _) = calls(&streams);
        let body = found.len() - 1;
        // "Refused" is a prefix that holds a copy whose two words are equal.
        let refused = |k: usize| {
            let words = prefix(&streams, &found, k, None);
            let (list, _) = calls(&[words.as_slice()]);
            list.iter().any(|c| c.op == OP_COPY_RESOURCE && {
                let w = &words[c.at + 1..c.at + 1 + c.len];
                w[0] == w[1]
            })
        };
        let k = first_failing(body, refused).unwrap();
        assert_eq!(k - 1, 2);
        let line = describe(&streams, &found[k - 1]);
        assert_eq!(line, "copy_resource(dst: 0x10, src: 0x10)");
        assert_eq!(describe(&streams, &found[k - 2]), "draw(vertices: 0x3, instances: 0x1, first: 0x0, first_instance: 0x0)");
        assert_eq!(describe(&streams, &found[k - 3]), "reset(0x44)");
    }

    /// A word has a name and its arguments, or its hex words, at most 32.
    #[test]
    fn every_op_has_a_text() {
        let long = vec![7u64; 40];
        let text = thin::describe_op(thin::describe_test::DRAW, &[1, 2, 3, 4]);
        assert!(text.starts_with("draw(vertices: 0x1"), "{text}");
        assert_eq!(thin::describe_op(CLOSE, &[]), "close()");
        assert_eq!(thin::describe_op(RESET, &[0x44]), "reset(0x44)");
        assert_eq!(thin::describe_op(BARRIER, &[1]), "barrier(0x1)");
        assert_eq!(thin::describe_op(COPY_TEXTURE, &[]), "copy_texture_region()");
        let capped = thin::describe_op(BARRIER, &long);
        assert_eq!(capped.matches("0x7").count(), 32);
        assert!(capped.contains("40 words"), "{capped}");
        // A word the file does not know.
        assert_eq!(thin::describe_op(60000, &[0x5]), "op 60000(0x5)");
        // Every plain call has a text with its name.
        for op in 0..thin::describe_test::PLAIN_END {
            let text = thin::describe_op(op, &[0; 8]);
            assert!(text.contains('(') && !text.starts_with("op "), "op {op}: {text}");
        }
    }

    /// A texture's description: `width` by `width`, `levels` levels.
    fn texture(width: u64, levels: u16) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width,
            Height: width as u32,
            DepthOrArraySize: 1,
            MipLevels: levels,
            Format: DXGI_FORMAT(98),
            ..Default::default()
        }
    }

    /// A copy made from level 1 on is not a copy of the whole texture: the
    /// descriptions say so, and a level or box of the whole one does not fit.
    #[test]
    fn descriptions_tell_why_a_copy_is_refused() {
        let whole = texture(256, 9);
        let from_one = texture(128, 8);
        let why = explain_copy(&whole, &from_one);
        for expect in ["levels differ", "width differs", "height differs"] {
            assert!(why.contains(&expect), "{why:?}");
        }
        assert_eq!(explain_location(&from_one, 8, None, [0; 3]), ["subresource >= count"]);
        assert_eq!(explain_location(&from_one, 7, None, [0; 3]), Vec::<&str>::new());
        // 256 wide and tall into level 0 of the copy of 128.
        let wide = explain_location(&from_one, 0, Some([256, 256, 1]), [0; 3]);
        assert!(wide.contains(&"box wider than the level"), "{wide:?}");
        assert!(wide.contains(&"box taller than the level"), "{wide:?}");
        // A box that fits, and the same texture: nothing to say.
        assert!(explain_location(&from_one, 1, Some([64, 64, 1]), [0; 3]).is_empty());
        assert!(explain_copy(&whole, &texture(256, 9)).is_empty());
    }

    /// The stencil plane's subresources are a depth-stencil texture's own, and
    /// a typed format copies to its typeless family.
    #[test]
    fn planes_and_format_families_are_allowed() {
        // 3 levels of one layer: depth is 0..3, stencil 3..6.
        let mut depth = texture(64, 3);
        depth.Format = DXGI_FORMAT(45);
        assert!(explain_location(&depth, 5, None, [0; 3]).is_empty());
        assert_eq!(explain_location(&depth, 6, None, [0; 3]), ["subresource >= count"]);
        // One plane for a colour format of the same sizes.
        assert_eq!(explain_location(&texture(64, 3), 3, None, [0; 3]), ["subresource >= count"]);
        let (typed, typeless) = (DXGI_FORMAT(28), DXGI_FORMAT(27));
        let (mut a, mut b) = (texture(64, 1), texture(64, 1));
        (a.Format, b.Format) = (typed, typeless);
        assert!(explain_copy(&a, &b).is_empty());
        b.Format = DXGI_FORMAT(2);
        assert_eq!(explain_copy(&a, &b), ["format differs"]);
    }

    /// The driver refuses a copy between block formats of different
    /// families (a BC3 texture into a BC7 view of it), and takes one family's
    /// typed and sRGB formats and the pairs it approves.
    #[test]
    fn block_families_are_refused_across() {
        // BC3 sRGB against BC7 sRGB, BC5, BC6H and BC2: refused.
        for other in [99, 98, 83, 95, 74] {
            assert!(explain_formats(78, other).is_some(), "{other}");
            assert!(explain_formats(other, 78).is_some(), "{other}");
        }
        // UNORM and sRGB of one family, and itself.
        assert_eq!(explain_formats(78, 77), None);
        assert_eq!(explain_formats(98, 99), None);
        assert_eq!(explain_formats(78, 78), None);
        // The approved casts: float RGBA with BC3, 16-bit RGBA with BC1,
        // 32-bit with shared exponent; BC1 against BC4 is not one.
        assert_eq!(explain_formats(2, 78), None);
        assert_eq!(explain_formats(10, 71), None);
        assert_eq!(explain_formats(67, 41), None);
        assert!(explain_formats(71, 80).is_some());
        // And the description's way of saying it.
        let (mut a, mut b) = (texture(256, 9), texture(256, 9));
        (a.Format, b.Format) = (DXGI_FORMAT(78), DXGI_FORMAT(98));
        assert_eq!(explain_copy(&a, &b), ["format differs"]);
    }

    /// Failed closes are counted inside `quietly` and fatal outside it again;
    /// a nested call puts the outer count back.
    #[test]
    fn quiet_counts_failed_closes() {
        assert!(!quiet::active());
        let ((inner, active), failed) = quiet::quietly(|| {
            quiet::failed();
            let inner = quiet::quietly(|| {
                quiet::failed();
                quiet::failed();
            });
            quiet::failed();
            (inner.1, quiet::active())
        });
        assert_eq!((inner, active, failed), (2, true, 2));
        assert!(!quiet::active());
    }

    /// The text that ends the run names the call, not only its place; a
    /// search that found nothing says what it could not translate again.
    #[test]
    fn the_text_names_the_call_and_what_was_left_out() {
        let (a, b) = recording();
        let streams: [&[u64]; 2] = [&a, &b];
        let (found, _) = calls(&streams);
        let text = text_of(&streams, &found, Finding::Call(2), &[]);
        assert_eq!(text, "first refused at call 2: copy_resource(dst: 0x10, src: 0x10)");
        assert_eq!(text_of(&streams, &found, Finding::NotReproduced, &[]), "not reproduced: the list was valid when translated again");
        let left = text_of(&streams, &found, Finding::NotReproduced, &[3, 5]);
        assert!(left.contains("without 2 calls cannot be translated again"), "{left}");
        assert!(left.contains("calls 3, 5"), "{left}");
        assert!(text_of(&streams, &found, Finding::Unattributed, &[]).contains("only its reset"));
    }

    /// Work of ours is found by its place and left out of every prefix; the
    /// title's clear of a view is plain words and is kept.
    #[test]
    fn work_of_ours_is_left_out_and_a_title_clear_is_not() {
        let mut a = written(RESET, &[0x44]);
        a.extend(written(EXTERNAL, &[0xbeef]));
        a.extend(written(CLEAR_UAV, &[0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        a.extend(written(EXTERNAL, &[0xbeef]));
        a.extend(written(CLOSE, &[]));
        let streams: [&[u64]; 1] = [&a];
        let (found, _) = calls(&streams);
        assert_eq!(left_out(&found, found.len() - 1), [1, 3]);
        let kept = prefix(&streams, &found, found.len(), None);
        let (kept_calls, _) = calls(&[kept.as_slice()]);
        let ops: Vec<u64> = kept_calls.iter().map(|c| c.op).collect();
        assert_eq!(ops, [RESET, CLEAR_UAV]);
        assert!(thin::describe_op(CLEAR_UAV, &[0x10]).starts_with("clear_uav("));
        assert!(left_out_text(&(0..40).collect::<Vec<_>>()).contains("..."));
    }

    /// A copy or resolve marks its destination for good; a draw does not.
    #[test]
    fn a_call_that_marks_its_destination_is_not_left_out() {
        for op in [OP_COPY_RESOURCE, OP_COPY_RESOURCE_X, COPY_TEXTURE, OP_RESOLVE] {
            assert!(marks_destination(op), "{op}");
        }
        assert!(!marks_destination(thin::describe_test::DRAW));
        assert!(!marks_destination(BARRIER));
    }

    /// A reset that fails is counted for the thread, inside `quietly` only the
    /// replay flag is set inside `quietly_on_scratch`, and both go back.
    #[test]
    fn reset_failures_and_the_scratch_flag_are_scoped() {
        assert!(!quiet::on_scratch());
        let before = quiet::resets_failed();
        let (seen, _) = quiet::quietly(|| {
            quiet::reset_failed();
            quiet::on_scratch()
        });
        assert!(!seen);
        assert_eq!(quiet::resets_failed(), before + 1);
        let ((seen, active), _) = quiet::quietly_on_scratch(|| (quiet::on_scratch(), quiet::active()));
        assert!(seen && active);
        assert!(!quiet::on_scratch() && !quiet::active());
    }

    /// A list whose close was refused is spent: the next probe asks for a new
    /// host list, a list that closed is kept, and a refusal to make one leaves
    /// the list spent.
    #[test]
    fn a_refused_list_is_spent_and_replaced() {
        let lists = Spent::new(2);
        let mut made = 0;
        // Not refused: kept as it is, nothing made.
        assert_eq!(lists.renewed(|| unreachable!()), Renewed::Kept);
        lists.refuse();
        assert!(lists.is_spent());
        // A new list could not be made: still spent, nothing counted.
        assert_eq!(lists.renewed(|| false), Renewed::Failed);
        assert!(lists.is_spent() && lists.made.get() == 0);
        // Made: usable, and kept until it is refused in its turn.
        assert_eq!(
            lists.renewed(|| {
                made += 1;
                true
            }),
            Renewed::Made
        );
        assert!(!lists.is_spent());
        assert_eq!(lists.renewed(|| unreachable!()), Renewed::Kept);
        lists.refuse();
        assert_eq!(lists.renewed(|| true), Renewed::Made);
        // The most were made: no more, and the closure is not asked.
        lists.refuse();
        assert_eq!(lists.renewed(|| unreachable!()), Renewed::Most);
        assert!(lists.is_spent());
        assert_eq!((made, lists.made.get()), (1, 2));
    }

    /// Whatever the offender and however many calls, the two searches over a
    /// recording ask for no more new lists than [`lists_most`] allows, each
    /// refused probe leaving its list spent.
    #[test]
    fn the_new_lists_are_bounded_by_the_search() {
        assert_eq!((log2_ceil(0), log2_ceil(1), log2_ceil(2), log2_ceil(3), log2_ceil(4096)), (0, 0, 1, 2, 12));
        for body in [1usize, 2, 3, 7, 64, 1000, 4096] {
            // The offender is a call, a close step, or none.
            let mut cases: Vec<(Option<usize>, Option<usize>)> = vec![(None, None)];
            cases.extend([1, body.div_ceil(2), body].into_iter().map(|k| (Some(k), None)));
            cases.extend([1, CLOSE_STEPS / 2, CLOSE_STEPS].into_iter().map(|j| (None, Some(j))));
            for (call, step) in cases {
                let lists = Spent::new(lists_most(body));
                // One translation: a new list if the last was refused; refused
                // if the offender is in it.
                let probe = |refused: bool| {
                    assert!(matches!(lists.renewed(|| true), Renewed::Kept | Renewed::Made), "{body} {call:?} {step:?}");
                    if refused {
                        lists.refuse();
                    }
                    refused
                };
                let found = first_failing(body, |k| probe(call.is_some_and(|c| k >= c)));
                if found.is_none() {
                    first_failing(CLOSE_STEPS, |j| probe(body > 0 && step.is_some_and(|s| j >= s)));
                }
                // (The report's own translation.)
                assert!(matches!(lists.renewed(|| true), Renewed::Kept | Renewed::Made));
                assert!(lists.made.get() <= lists_most(body), "{} lists for {body} calls", lists.made.get());
            }
        }
    }

    /// With the most new lists made the search cannot go on and says why; what
    /// it knows of the refusal is the prefix that was refused, with its last
    /// call named.
    #[test]
    fn a_search_that_cannot_go_on_says_what_is_known() {
        let (a, b) = recording();
        let streams: [&[u64]; 2] = [&a, &b];
        let (found, _) = calls(&streams);
        let scratch = Scratch {
            list: std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast(),
            streams: &streams,
            calls: &found,
            probes: std::cell::Cell::new(0),
            lists: Spent::new(0),
            broken: std::cell::Cell::new(None),
            refused_at: std::cell::Cell::new(None),
        };
        assert_eq!(scratch.known(), "no translation was refused");
        // The first probe of the search: all the calls, the close bare.
        scratch.refused_at.set(Some((3, 1)));
        let known = scratch.known();
        assert!(known.contains("its first 3 calls were refused"), "{known}");
        assert!(known.contains("call 2: copy_resource(dst: 0x10, src: 0x10)"), "{known}");
        // Its list is refused, and none may be made: the next probe stops.
        scratch.lists.refuse();
        assert!(!scratch.probe(2, 1));
        assert_eq!(scratch.broken.get(), Some("the most new host lists were made for the list of our own"));
        assert_eq!(scratch.probes.get(), 0);
    }

    /// The switch: unset and unknown are 1.
    #[test]
    fn the_switch_is_read() {
        assert_eq!(parse_mode(None), 1);
        assert_eq!(parse_mode(Some("0")), 0);
        assert_eq!(parse_mode(Some("1")), 1);
        assert_eq!(parse_mode(Some("2")), 2);
        assert_eq!(parse_mode(Some("x")), 1);
    }
}
