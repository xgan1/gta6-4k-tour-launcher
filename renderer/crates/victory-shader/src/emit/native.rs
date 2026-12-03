//! The lane walk the card drives (`VICTORY_RT_HW=native`, [`super::RAY_QUERY_NATIVE`]
//! and the two modes beside it).
//!
//! The title's lane walk is one loop around one node test. A box test returns
//! up to four child pointers; the title takes the first, pushes the others, and
//! takes a triangle before a box. A pointer of kind 6 (an instance) is answered
//! all ones by the node test and the title enters the instance itself: its mask
//! test, its transform, the bottom level's root. So the walk can be steered by
//! the answers of its box tests alone, and that is what is done here: the first
//! box test of a walk traces the top level's DXR structure once with
//! `FORCE_NON_OPAQUE` (the card commits nothing by itself, every triangle its
//! ray crosses is a candidate at a `Proceed`), and from then on each box test
//! hands the title the instance and the leaf of the next candidate, in the order
//! the title's own loop asks for them. The title's own mask test, transform,
//! culling, opacity rule, candidate block and commit run on what it is handed
//! and decide. When its extent shortened (it committed), the card is told
//! (`CommitNonOpaqueTriangleHit`) and `Proceed` runs again. No lane of such a
//! walk tests a box of the title's tree.
//!
//! The states a lane keeps ([`bvh::NAT_START`] to [`bvh::NAT_AFTER`]) and the
//! answer of each box and triangle test are written out in [`bvh::native_box`]
//! and [`bvh::native_triangle`], the reference this lowering follows value for
//! value (the tests run both). A walk the card cannot drive (no row, a slot the
//! seal does not call whole, a ray the card cannot be given, a candidate that
//! does not resolve to a leaf of the title's) becomes the title's own walk
//! from the origin ([`bvh::NAT_OWN`]), as every lane walk is with the switch
//! off.
//!
//! Where the bytes are: the node tests read the title's nodes through its host
//! copies of title memory ([`Lower::memory`]) as the other walks do, and the
//! slot table's rows, the seal and the leaf tables on the card (the table in an
//! upload buffer the host keeps mapped, the seal and the tables in one buffer
//! of the card's). Nothing here writes memory but the lane's own variables, the
//! counts, and the query. The code runs in the shader, on the card, one lane to
//! a walk, the title's thread having already recorded and submitted it.

use super::guide::{HitOf, Resolved};
use super::{
    Bin, Floor, HardwareCheck, HardwareGuide, HardwareMade, HardwareNative, Lower, NodeAt, Query,
    QueryVector, Ray, RayDesc, Shape, Term, UNASSISTED, V, flags, pred, rt_count,
};
use crate::bvh;
use crate::emit::shader::{RT_PLACES_AT, RT_SEAL_AT, candidate, ray_flags};
use crate::resource::Site;

#[cfg(test)]
thread_local! {
    /// A test's choice for [`seal_at`], for its thread only: the byte of the
    /// leaves' view the seal begins at (the tests have no 64 MiB view).
    pub(in crate::emit) static TEST_SEAL_AT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The byte of the leaf tables' buffer the seal's slot words begin at
/// ([`RT_SEAL_AT`]), or a test's choice ([`TEST_SEAL_AT`]).
pub(in crate::emit) fn seal_at() -> u32 {
    #[cfg(test)]
    if let Some(at) = TEST_SEAL_AT.get() {
        return at;
    }
    RT_SEAL_AT
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`places_at`], for its thread only: the byte of the
    /// leaves' view the table of places begins at.
    pub(in crate::emit) static TEST_PLACES_AT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The byte of the leaf tables' buffer the tables of places begin at
/// ([`RT_PLACES_AT`]), or a test's choice ([`TEST_PLACES_AT`]).
pub(in crate::emit) fn places_at() -> u32 {
    #[cfg(test)]
    if let Some(at) = TEST_PLACES_AT.get() {
        return at;
    }
    RT_PLACES_AT
}

/// The counts a lane walk left to the title's own walk at its first step is
/// told by, `nat_advance`'s reason 1 to 13 in order (reason 0 is none).
const OWN_COUNTS: [u32; 13] = [
    rt_count::OWN_PROCEDURAL,
    rt_count::OWN_UNMAPPED,
    rt_count::OWN_NAMED_LOW,
    rt_count::OWN_NAMED_OTHER,
    rt_count::OWN_NAMED_NONE,
    rt_count::OWN_PLACE_EMPTY,
    rt_count::OWN_PLACE_CONFLICT,
    rt_count::OWN_ROOT,
    rt_count::OWN_NO_TABLE,
    rt_count::OWN_ENTRY_OUT,
    rt_count::OWN_NO_ENTRY,
    rt_count::OWN_NOT_ELEMENT,
    rt_count::OWN_OTHER_LEAF,
];

#[cfg(test)]
thread_local! {
    /// The masks [`Lower::nat_mask`] chose in a test's lowering, in order: the
    /// constant, or `None` for one computed from a scalar's value.
    pub(in crate::emit) static TEST_MASKS: std::cell::RefCell<Vec<Option<u32>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// What a node test of a lane walk the card drives works with.
#[derive(Clone, Copy)]
pub(super) struct Native {
    /// What a lane keeps of the walk.
    pub(super) n: HardwareNative,
    /// What it shares with the guided walk (the leaves' view, the roots, the
    /// instance, the leaf and the extent).
    pub(super) kept: HardwareGuide,
    /// What every walk asking the hardware shares (the query of the guide, the
    /// table, the views, the slot).
    pub(super) made: HardwareMade,
    /// `native-card`: the handed leaf's answer is the card's.
    pub(super) card: bool,
    /// `check-native`: the counts.
    pub(super) check: Option<HardwareCheck>,
    /// `VICTORY_RT_HW_PLACES`: the resolve finds the title's instance node by
    /// the table of places ([`super::RAY_QUERY_PLACES`]).
    pub(super) places: bool,
    /// The diagnostic floor the host asked for (`VICTORY_RT_HW_OWN_DONE`,
    /// `VICTORY_RT_HW_FLOOR_TRACE`, `VICTORY_RT_HW_FLOOR_MISS`): a wrong picture.
    pub(super) floor: Floor,
}

/// What [`Lower::nat_advance`] hands back, in the block it ends in.
pub(super) struct Advance {
    /// 0: no candidate, 1: a candidate resolved to a leaf, 2: an anomaly.
    pub(super) outcome: V,
    /// The candidate's instance index (-1 for the first and the last).
    pub(super) index: V,
    /// `check-native`: which link failed, 0 none, then [`OWN_COUNTS`] in order.
    pub(super) reason: Option<V>,
    /// `check-native`: the index is at or past the header's instance count, with
    /// the table's entry empty.
    pub(super) past: Option<V>,
}

impl<'a> Lower<'a> {
    /// What the node test `site` of a walk works with when it is of a lane
    /// walk the card drives: the host's mode is native, the walk is of the lane
    /// shape and the program keeps the state a driven walk needs. None for
    /// every other node test (the lowering is then what it was).
    pub(super) fn nat_site(&self, site: Site) -> Option<Native> {
        let hw = self.hw.as_ref()?;
        if !hw.native {
            return None;
        }
        let made = hw.made?;
        let (n, kept) = (made.native?, made.guided?);
        let nest = *hw.walks.nest_of.get(&site)?;
        if !matches!(hw.walks.nests.get(nest)?.shape, Shape::Lane { .. }) {
            return None;
        }
        Some(Native {
            n,
            kept,
            made,
            card: hw.card,
            check: made.check,
            places: hw.places,
            floor: hw.floor,
        })
    }

    /// The instance mask of the driven walk's trace (an `i32`, its low byte
    /// counts), in the current block: the walk's own mask where the host asked
    /// for it ([`super::RAY_QUERY_MASKED`]) and one was recognised
    /// ([`Lower::nat_walk_mask`]), else every instance. `check-native` always
    /// traces with every instance: it counts what the recognised mask would
    /// have hidden instead (`MASK_WRONG`), so the title's own mask test is
    /// what decides while the mask is being proved.
    pub(super) fn nat_mask(&mut self, site: Site) -> V {
        if self.hw_check().is_some() {
            #[cfg(test)]
            TEST_MASKS.with_borrow_mut(|m| m.push(Some(0xFF)));
            return self.s.m.i32(0xFF);
        }
        self.nat_walk_mask(site)
    }

    /// The mask the nest of `site` is recognised to use
    /// ([`crate::emit::walks::WalkMask`]), as an `i32` whose low byte counts,
    /// in the current block: a literal's byte, a scalar's low byte (a value
    /// the lowering cannot give is every instance), or 0xFF when the host did
    /// not ask for the mask or none was recognised.
    fn nat_walk_mask(&mut self, site: Site) -> V {
        use crate::emit::walks::WalkMask;
        let mask = self
            .hw
            .as_ref()
            .filter(|hw| hw.masked)
            .and_then(|hw| {
                hw.walks
                    .nest_of
                    .get(&site)
                    .and_then(|&n| hw.walks.nests.get(n))
            })
            .map_or(WalkMask::All, |nest| nest.mask);
        // (the constants chosen are what the tests read back)
        #[cfg(test)]
        match mask {
            WalkMask::All => TEST_MASKS.with_borrow_mut(|m| m.push(Some(0xFF))),
            WalkMask::Literal(x) => TEST_MASKS.with_borrow_mut(|m| m.push(Some(x & 0xFF))),
            WalkMask::Scalar(_) => {}
        }
        match mask {
            WalkMask::All => self.s.m.i32(0xFF),
            WalkMask::Literal(m) => self.s.m.i32(m & 0xFF),
            WalkMask::Scalar(v) => match self.i32_of(v) {
                Ok(x) => {
                    #[cfg(test)]
                    TEST_MASKS.with_borrow_mut(|m| m.push(None));
                    let (c, low) = (self.cur, self.s.m.i32(0xFF));
                    self.s.m.bin(c, Bin::And, x, low)
                }
                Err(_) => self.s.m.i32(0xFF),
            },
        }
    }

    /// `x == value`, in `block`.
    fn nat_is(&mut self, block: usize, x: V, value: u32) -> V {
        let k = self.s.m.i32(value);
        self.s.m.cmp(block, pred::EQ, x, k)
    }

    /// `a & b` of two booleans, in `block`.
    pub(super) fn nat_and(&mut self, block: usize, a: V, b: V) -> V {
        self.s.m.bin(block, Bin::And, a, b)
    }

    /// `a | b` of two booleans, in `block`.
    pub(super) fn nat_or(&mut self, block: usize, a: V, b: V) -> V {
        self.s.m.bin(block, Bin::Or, a, b)
    }

    /// `!a` of a boolean, in `block`.
    pub(super) fn nat_not(&mut self, block: usize, a: V) -> V {
        let on = self.s.m.bool(true);
        self.s.m.bin(block, Bin::Xor, a, on)
    }

    /// Whether the node (`node`, low and high dwords) is the one kept in the
    /// variables `vars`, in `block`.
    fn nat_place(&mut self, block: usize, node: [V; 2], vars: [V; 2]) -> V {
        let (lo, hi) = (self.s.m.load(block, vars[0]), self.s.m.load(block, vars[1]));
        let same_lo = self.s.m.cmp(block, pred::EQ, node[0], lo);
        let same_hi = self.s.m.cmp(block, pred::EQ, node[1], hi);
        self.nat_and(block, same_lo, same_hi)
    }

    /// The seal's word of slot `k` says whole with the row's start
    /// (`start`, low and high dwords): 1, then the start the slot was sealed
    /// with. Read in the current block from the leaf tables' buffer (`leaves`,
    /// the view of [`super::HardwareGuide::leaves`]) at [`seal_at`] + 16 a slot;
    /// a lane with no row (`mirrored` false) reads slot 0's word and is not
    /// believed. A read past the buffer is zeros, which is not whole. The seal
    /// is on the card and read by the lane only; four dwords of the row and
    /// three of the seal a walk.
    pub(super) fn nat_sealed(&mut self, leaves: V, k: V, mirrored: V, start: [V; 2]) -> V {
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let slot = self.s.m.select(c, mirrored, k, zero);
        let (shift, at) = (self.s.m.i32(4), self.s.m.i32(seal_at()));
        let byte = self.s.m.bin(c, Bin::Shl, slot, shift);
        let byte = self.s.m.bin(c, Bin::Add, byte, at);
        let words = self.bvh_node_words(
            NodeAt::Buffer {
                handle: leaves,
                byte,
            },
            None,
            0,
            3,
        );
        let c = self.cur;
        let one = self.s.m.i32(1);
        let flag = self.s.m.cmp(c, pred::EQ, words[0], one);
        let low = self.s.m.cmp(c, pred::EQ, words[1], start[0]);
        let high = self.s.m.cmp(c, pred::EQ, words[2], start[1]);
        let whole = self.nat_and(c, mirrored, flag);
        let whole = self.nat_and(c, whole, low);
        self.nat_and(c, whole, high)
    }

    /// The box test of a lane walk the card drives ([`bvh::native_box`] is the
    /// reference): four result dwords, from the current block, leaving
    /// `self.cur` at the block it ends in. `site` names the node test (the
    /// instance mask of the trace), `at` the node in title memory, `node` its
    /// address (low and high dwords), `kind` its pointer's low three bits.
    ///
    /// ```text
    /// start    the walk's first test: the rows, the seal, the ray; trace once, then step
    /// driven   state known: where the node is against the roots
    /// quiet    no step of the card's: hand over the instance or the leaf, or leave the walk
    /// ask      the title took or declined what it was handed: commit if its extent shortened
    /// step     the card's next candidate (`nat_advance`): hand over its instance or leaf
    /// decided  the walk's own box test, or the answers above
    /// ```
    ///
    /// With `check-native` ([`Native::check`]) every point the reference names
    /// is counted (`shader.rs` `rt_count`), and the walk goes on after its end
    /// as the title's own ([`bvh::NAT_AFTER`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn nat_boxes(
        &mut self,
        w: Native,
        site: Site,
        at: NodeAt,
        node: [V; 2],
        kind: V,
        ray: &Ray,
        sort: bool,
    ) -> [V; 4] {
        let checking = w.check.is_some();
        let (start, driven, quiet, ask, commit) = (
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
        );
        let (step, decided, told, walked, join) = (
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
        );
        let none = self.s.m.i32(bvh::NONE);

        // The entry block: whether this is the walk's first node test.
        let c = self.cur;
        let state = self.s.m.load(c, w.n.state);
        let starting = self.nat_is(c, state, bvh::NAT_START);
        if let Some(check) = w.check {
            // (the tests past the first, in the states the driven walk keeps)
            let mut rounds = self.nat_is(c, state, bvh::NAT_TOP);
            for s in [bvh::NAT_ENTER, bvh::NAT_LEAF, bvh::NAT_DONE] {
                let is = self.nat_is(c, state, s);
                rounds = self.nat_or(c, rounds, is);
            }
            let mut counts = vec![(rt_count::ROUNDS, rounds)];
            // (the title's own walk after the driven one committed nearer than the
            // extent it began with: once a walk, then the mark is taken back)
            if let Some(after) = w.n.after {
                let is_after = self.nat_is(c, state, bvh::NAT_AFTER);
                let was = self.s.m.load(c, after);
                let nearer = self.s.m.cmp(c, pred::OLT, ray.extent, was);
                let late = self.nat_and(c, is_after, nearer);
                let gone = self.s.m.f32(f32::NEG_INFINITY.to_bits());
                let kept = self.s.m.select(c, late, gone, was);
                self.s.m.store(c, after, kept);
                counts.push((rt_count::LATE_COMMIT, late));
            }
            self.hw_count(check, &counts);
        }
        let entry = self.cur;
        self.s
            .m
            .terminate(entry, Term::CondBr(starting, start, driven));

        // The first test of the walk: the rows hold the node, the seal says
        // the slot whole, and the card can be given the ray; then one trace
        // and the first step.
        self.cur = start;
        self.s.flags |= flags::INT64;
        let tested = self.join64(node[0], node[1]);
        let (k, header) = self.hw_rows(w.made.table, tested, true);
        let zero = self.s.m.i32(0);
        let mirrored = self.s.m.cmp(self.cur, pred::SGE, k, zero);
        let whole = self.nat_sealed(w.kept.leaves, k, mirrored, header);
        let fine = self.hw_finite(self.cur, ray);
        let c = self.cur;
        let go = self.nat_and(c, mirrored, whole);
        let go = self.nat_and(c, go, fine);
        if let Some(check) = w.check {
            let unsealed = self.nat_not(c, whole);
            let not_whole = self.nat_and(c, mirrored, unsealed);
            let unassisted = self.nat_not(c, go);
            self.hw_count(
                check,
                &[
                    (rt_count::NOT_WHOLE, not_whole),
                    (rt_count::UNASSISTED, unassisted),
                ],
            );
        }
        let (trace, lost) = (self.s.m.new_block(), self.s.m.new_block());
        let before = self.cur;
        self.s.m.terminate(before, Term::CondBr(go, trace, lost));
        // Not driven: the walk is the title's alone.
        let (own, unassisted) = (self.s.m.i32(bvh::NAT_OWN), self.s.m.i32(UNASSISTED));
        self.s.m.store(lost, w.n.state, own);
        self.s.m.store(lost, w.made.slot, unassisted);
        self.s.m.terminate(lost, Term::Br(decided));
        // The trace: every triangle is a candidate (the query's own flag), no
        // flags of its own, from 0 to the extent the title tests boxes to.
        self.s.m.store(trace, w.made.slot, k);
        self.s.m.store(trace, w.kept.root[0], node[0]);
        self.s.m.store(trace, w.kept.root[1], node[1]);
        self.s.m.store(trace, w.n.head[0], header[0]);
        self.s.m.store(trace, w.n.head[1], header[1]);
        let index = self.s.m.bin(trace, Bin::Add, w.made.views, k);
        let structure = self.s.structure_handle(trace, index, true);
        self.cur = trace;
        // (a floor: no candidate is ever handed to the title, so the walk
        // ends here and none of the steps below is reached from the trace)
        let floored = matches!(w.floor, Floor::Trace | Floor::Miss);
        let mask = self.nat_mask(site);
        let (no_flags, at_origin) = (self.s.m.i32(ray_flags::NONE), self.s.m.f32(0));
        let desc = RayDesc {
            origin: ray.origin,
            t_min: at_origin,
            direction: ray.direction,
            t_max: ray.extent,
        };
        // Miss: no trace at all. Trace: the opaque query (the host's shared
        // one, FORCE_OPAQUE) walks to the end and its status is read; a lane
        // whose status is 3 (none ever is) goes to the title's own test, which
        // keeps the compiler from dropping a trace whose result is unused.
        let floor_own = match w.floor {
            Floor::Trace => {
                self.s.trace_ray_inline(trace, w.made.query, structure, no_flags, mask, &desc);
                let (walk, finished) = (self.s.m.new_block(), self.s.m.new_block());
                self.s.m.terminate(trace, Term::Br(walk));
                let more = self.s.proceed(walk, w.made.query);
                self.s.m.terminate(walk, Term::CondBr(more, walk, finished));
                let status = self.s.query(finished, w.made.query, Query::CommittedStatus);
                let odd = self.s.m.i32(3);
                let own_now = self.s.m.cmp(finished, pred::EQ, status, odd);
                let (own_state, done_state) = (self.s.m.i32(bvh::NAT_OWN), self.s.m.i32(bvh::NAT_DONE));
                let state_now = self.s.m.select(finished, own_now, own_state, done_state);
                self.s.m.store(finished, w.n.state, state_now);
                self.cur = finished;
                Some(own_now)
            }
            Floor::Miss => {
                let done_state = self.s.m.i32(bvh::NAT_DONE);
                self.s.m.store(trace, w.n.state, done_state);
                Some(self.s.m.bool(false))
            }
            Floor::None | Floor::OwnDone => {
                self.s
                    .trace_ray_inline(trace, w.n.query, structure, no_flags, mask, &desc);
                None
            }
        };
        if let Some(check) = w.check {
            let traced = self.s.m.bool(true);
            self.hw_count(check, &[(rt_count::NATIVE, traced)]);
        }
        let trace_end = self.cur;
        self.s
            .m
            .terminate(trace_end, Term::Br(if floored { decided } else { step }));

        // The walk is on: where the node is against the roots the lane kept,
        // and which state it is in.
        self.cur = driven;
        let at_root = self.nat_place(driven, node, w.kept.root);
        let at_bottom = self.nat_place(driven, node, w.kept.bottom);
        let not_root = self.nat_not(driven, at_root);
        let at_bottom = self.nat_and(driven, at_bottom, not_root);
        let topped = self.nat_is(driven, state, bvh::NAT_TOP);
        let entered = self.nat_is(driven, state, bvh::NAT_ENTER);
        let leafed = self.nat_is(driven, state, bvh::NAT_LEAF);
        let done = self.nat_is(driven, state, bvh::NAT_DONE);
        let owned = self.nat_is(driven, state, bvh::NAT_OWN);
        let after = self.nat_is(driven, state, bvh::NAT_AFTER);
        // (the title would not enter the instance it was handed, or it is
        // back at a root with a candidate's hit in or declined)
        let declined = self.nat_and(driven, entered, at_root);
        let roots = self.nat_or(driven, at_root, at_bottom);
        let back = self.nat_and(driven, leafed, roots);
        let asking = self.nat_or(driven, declined, back);
        self.s.m.terminate(driven, Term::CondBr(asking, ask, quiet));

        // No step of the card's: hand over the instance or the leaf already
        // resolved, or leave the walk.
        self.cur = quiet;
        let give_instance = self.nat_and(quiet, topped, at_root);
        let give_leaf = self.nat_and(quiet, entered, at_bottom);
        let own_walk = self.nat_or(quiet, owned, after);
        let resume = if checking {
            self.nat_and(quiet, done, at_root)
        } else {
            self.s.m.bool(false)
        };
        let handing = self.nat_or(quiet, give_instance, give_leaf);
        let known = self.nat_or(quiet, handing, done);
        let known = self.nat_or(quiet, known, own_walk);
        let strayed = self.nat_not(quiet, known);
        // (own done: a stray lane is done, not the title's own)
        let own_done = w.floor == Floor::OwnDone;
        let q_own = if own_done {
            own_walk
        } else {
            let q_own = self.nat_or(quiet, own_walk, strayed);
            self.nat_or(quiet, q_own, resume)
        };
        let stray_state = if own_done { bvh::NAT_DONE } else { bvh::NAT_OWN };
        // (the next state: later rows win, as `hw_guided_boxes`' loop does)
        let mut next = state;
        for (holds, then) in [
            (give_instance, bvh::NAT_ENTER),
            (give_leaf, bvh::NAT_LEAF),
            (resume, bvh::NAT_AFTER),
            (strayed, stray_state),
        ] {
            let then = self.s.m.i32(then);
            next = self.s.m.select(quiet, holds, then, next);
        }
        self.s.m.store(quiet, w.n.state, next);
        // (check native: the extent the title's own walk begins with)
        if let Some(after) = w.n.after {
            let was = self.s.m.load(quiet, after);
            let kept = self.s.m.select(quiet, resume, ray.extent, was);
            self.s.m.store(quiet, after, kept);
        }
        let (waiting, inside) = (
            self.s.m.load(quiet, w.n.index),
            self.s.m.load(quiet, w.n.cur),
        );
        let inside = self.s.m.select(quiet, give_leaf, waiting, inside);
        self.s.m.store(quiet, w.n.cur, inside);
        let was = self.s.m.load(quiet, w.kept.extent);
        let extent = self.s.m.select(quiet, give_leaf, ray.extent, was);
        self.s.m.store(quiet, w.kept.extent, extent);
        let (instance, leaf) = (
            self.s.m.load(quiet, w.kept.instance),
            self.s.m.load(quiet, w.kept.leaf),
        );
        let (root_pointer, bottom_pointer) = (
            self.s.m.load(quiet, w.kept.root_pointer),
            self.s.m.load(quiet, w.n.bottom_ptr),
        );
        let q_first = self.s.m.select(quiet, give_leaf, leaf, none);
        let q_first = self.s.m.select(quiet, give_instance, instance, q_first);
        let q_second = self.s.m.select(quiet, give_leaf, bottom_pointer, none);
        let q_second = self
            .s
            .m
            .select(quiet, give_instance, root_pointer, q_second);
        if let Some(check) = w.check {
            // The counts this walk makes. Only a walk that keeps the hidden variable (the
            // mask asked for) counts MASK_WRONG: plain check-native emits no extra wave
            // reduction, so its bytes stay as they were.
            let mut counts = vec![
                (rt_count::ENTERED, give_leaf),
                (rt_count::LEAF_GIVEN, give_leaf),
                (rt_count::NAT_OWN, strayed),
                (rt_count::OWN_STRAY, strayed),
            ];
            self.nat_offer_counts(quiet, w, give_instance, &mut counts);
            if let Some(hidden) = w.n.hidden {
                // (the title entered an instance the recognised mask would have
                // hidden from the trace: the mask is wrong, and stays off)
                let was = self.s.m.load(quiet, hidden);
                let set = self.nat_is(quiet, was, 1);
                let wrong = self.nat_and(quiet, give_leaf, set);
                counts.push((rt_count::MASK_WRONG, wrong));
            }
            self.hw_count(check, &counts);
        }
        let quiet_end = self.cur;
        self.s.m.terminate(quiet_end, Term::Br(decided));

        // A candidate is waiting: the title took what it was handed (its
        // extent shortened at the candidate's end or nearer: tell the card),
        // or declined the instance (remember it).
        self.cur = ask;
        let t = self.s.query(ask, w.n.query, Query::CandidateTriangleRayT);
        let end = self.hw_end(t);
        let kept_extent = self.s.m.load(ask, w.kept.extent);
        let shorter = self.s.m.cmp(ask, pred::OLT, ray.extent, kept_extent);
        let near = self.s.m.cmp(ask, pred::OLE, ray.extent, end);
        let arrived = self.nat_and(ask, shorter, near);
        let arrived = self.nat_and(ask, back, arrived);
        let (waiting, skipped) = (self.s.m.load(ask, w.n.index), self.s.m.load(ask, w.n.skip));
        let skipped = self.s.m.select(ask, declined, waiting, skipped);
        self.s.m.store(ask, w.n.skip, skipped);
        if let Some(check) = w.check {
            let mut counts = vec![
                (rt_count::COMMITS, arrived),
                (rt_count::DECLINED_INSTANCE, declined),
            ];
            // (a decline of an instance the recognised mask would have hidden)
            if let Some(hidden) = w.n.hidden {
                let was = self.s.m.load(ask, hidden);
                let set = self.nat_is(ask, was, 1);
                let hid = self.nat_and(ask, declined, set);
                counts.push((rt_count::DECLINED_HIDDEN, hid));
            }
            self.hw_count(check, &counts);
        }
        let ask_end = self.cur;
        self.s
            .m
            .terminate(ask_end, Term::CondBr(arrived, commit, step));
        self.s.commit_triangle(commit, w.n.query);
        self.s.m.terminate(commit, Term::Br(step));

        // The card's next candidate: three ways in (the trace, the ask with
        // or without a commit); what the test was is what decides the answer.
        let i1 = self.s.t.i1;
        let p_root = self.s.m.phi(step, i1);
        let p_back = self.s.m.phi(step, i1);
        let (yes, no) = (self.s.m.bool(true), self.s.m.bool(false));
        // (a floor's trace ends the walk and does not come here)
        let mut from_root = vec![(at_root, ask_end), (at_root, commit)];
        let mut from_back = vec![(back, ask_end), (back, commit)];
        if !floored {
            from_root.insert(0, (yes, trace_end));
            from_back.insert(0, (no, trace_end));
        }
        self.s.m.set_phi(p_root, from_root);
        self.s.m.set_phi(p_back, from_back);
        // (check native: whether this step is the walk's first, after the trace)
        let p_trace = checking.then(|| {
            let phi = self.s.m.phi(step, i1);
            self.s
                .m
                .set_phi(phi, vec![(yes, trace_end), (no, ask_end), (no, commit)]);
            phi
        });
        self.cur = step;
        let Advance { outcome, index: candidate_index, reason, past } = self.nat_advance(w, site);
        let s = self.cur;
        let found = self.nat_is(s, outcome, 1);
        let nothing = self.nat_is(s, outcome, 0);
        let anomaly = self.nat_is(s, outcome, 2);
        // (a candidate of the instance the title is inside, met at a root of
        // it: its next leaf)
        let inside = self.s.m.load(s, w.n.cur);
        let same_instance = self.s.m.cmp(s, pred::EQ, candidate_index, inside);
        let not_top = self.nat_not(s, p_root);
        let same = self.nat_and(s, found, p_back);
        let same = self.nat_and(s, same, not_top);
        let give_leaf = self.nat_and(s, same, same_instance);
        let not_same = self.nat_not(s, give_leaf);
        let give_instance = self.nat_and(s, found, not_same);
        let give_instance = self.nat_and(s, give_instance, p_root);
        let resume = if checking {
            self.nat_and(s, nothing, p_root)
        } else {
            self.s.m.bool(false)
        };
        // (check native: a candidate found at any step of this walk, for the
        // hits of the title's that follow the card's miss)
        if let Some(had) = w.n.had {
            let (one, was) = (self.s.m.i32(1), self.s.m.load(s, had));
            let had_now = self.s.m.select(s, found, one, was);
            self.s.m.store(s, had, had_now);
        }
        let stray = self.nat_and(s, anomaly, p_root);
        let a_own = if own_done { resume } else { self.nat_or(s, stray, resume) };
        // (a candidate of another instance met at the bottom level's root
        // leaves the state at TOP: the title goes back to the top level)
        let mut next = self.s.m.i32(bvh::NAT_TOP);
        for (holds, then) in [
            (give_instance, bvh::NAT_ENTER),
            (give_leaf, bvh::NAT_LEAF),
            (nothing, bvh::NAT_DONE),
            (resume, bvh::NAT_AFTER),
            (anomaly, stray_state),
        ] {
            let then = self.s.m.i32(then);
            next = self.s.m.select(s, holds, then, next);
        }
        self.s.m.store(s, w.n.state, next);
        // (check native: the extent the title's own walk begins with)
        if let Some(after) = w.n.after {
            let was = self.s.m.load(s, after);
            let kept = self.s.m.select(s, resume, ray.extent, was);
            self.s.m.store(s, after, kept);
        }
        let was = self.s.m.load(s, w.kept.extent);
        let extent = self.s.m.select(s, give_leaf, ray.extent, was);
        self.s.m.store(s, w.kept.extent, extent);
        let (instance, leaf) = (
            self.s.m.load(s, w.kept.instance),
            self.s.m.load(s, w.kept.leaf),
        );
        let (root_pointer, bottom_pointer) = (
            self.s.m.load(s, w.kept.root_pointer),
            self.s.m.load(s, w.n.bottom_ptr),
        );
        let a_first = self.s.m.select(s, give_leaf, leaf, none);
        let a_first = self.s.m.select(s, give_instance, instance, a_first);
        let a_second = self.s.m.select(s, give_leaf, bottom_pointer, none);
        let a_second = self.s.m.select(s, give_instance, root_pointer, a_second);
        if let (Some(check), Some(p_trace), Some(reason)) = (w.check, p_trace, reason) {
            // A lane that left the walk at this step: at a later step, or at the
            // first one, where `nat_advance`'s reason says which link failed
            // (1 to 11, `OWN_COUNTS`). Exclusive: one count
            // for each lane walk left, so they add up to NAT_OWN.
            let later = self.nat_not(s, p_trace);
            let later = self.nat_and(s, anomaly, later);
            let first = self.nat_and(s, anomaly, p_trace);
            let mut counts = vec![
                (rt_count::LEAF_GIVEN, give_leaf),
                (rt_count::NAT_OWN, anomaly),
                (rt_count::OWN_LATER, later),
            ];
            for (n, count) in OWN_COUNTS.into_iter().enumerate() {
                let is = self.nat_is(s, reason, n as u32 + 1);
                // (a later step: the same cause, apart)
                let again = self.nat_and(s, later, is);
                counts.push((rt_count::OWN_LATER_BY + n as u32, again));
                let is = self.nat_and(s, first, is);
                counts.push((count, is));
                // (an empty place, the index past the header's count; the rehydrated
                // mark of the bottom level of a candidate with no entry)
                if count == rt_count::OWN_PLACE_EMPTY
                    && let Some(past) = past
                {
                    let beyond = self.nat_and(s, is, past);
                    counts.push((rt_count::PLACE_EMPTY_PAST, beyond));
                }
                if count == rt_count::OWN_NO_ENTRY
                    && let Some(var) = w.n.statics
                {
                    let mark = self.s.m.load(s, var);
                    let mark = self.nat_is(s, mark, 1);
                    let marked = self.nat_and(s, is, mark);
                    counts.push((rt_count::OWN_NO_ENTRY_STATIC, marked));
                }
            }
            self.nat_offer_counts(s, w, give_instance, &mut counts);
            self.hw_count(check, &counts);
        }
        let step_end = self.cur;
        self.s.m.terminate(step_end, Term::Br(decided));

        // The three ways meet: what the test answers, and whether the title's
        // own box test answers it instead.
        let (i32t, i1t) = (self.s.t.i32, self.s.t.i1);
        let mut firsts = vec![(none, lost), (q_first, quiet_end), (a_first, step_end)];
        let mut seconds = vec![(none, lost), (q_second, quiet_end), (a_second, step_end)];
        let yes = self.s.m.bool(true);
        let mut owns = vec![(yes, lost), (q_own, quiet_end), (a_own, step_end)];
        // (a floor's trace answers four NONE itself, and the title's own test
        // only where its status was the one that never comes)
        if let Some(floor_own) = floor_own {
            firsts.push((none, trace_end));
            seconds.push((none, trace_end));
            owns.push((floor_own, trace_end));
        }
        let first = self.s.m.phi(decided, i32t);
        self.s.m.set_phi(first, firsts);
        let second = self.s.m.phi(decided, i32t);
        self.s.m.set_phi(second, seconds);
        let own = self.s.m.phi(decided, i1t);
        self.s.m.set_phi(own, owns);
        self.s.m.terminate(decided, Term::CondBr(own, walked, told));
        self.s.m.terminate(told, Term::Br(join));
        // The title's own box test from the origin, once.
        self.cur = walked;
        let ids = self.bvh_boxes(at, kind, ray, sort, None);
        let walked_end = self.cur;
        self.s.m.terminate(walked_end, Term::Br(join));
        self.cur = join;
        let answers = [first, second, none, none];
        let mut out = [none; 4];
        for (k, id) in out.iter_mut().enumerate() {
            let phi = self.s.m.phi(join, i32t);
            self.s
                .m
                .set_phi(phi, vec![(answers[k], told), (ids[k], walked_end)]);
            *id = phi;
        }
        out
    }

    /// `check-native`, in `block`: the counts of the instance a walk offers to
    /// the title (`give`, at the step that found it or a later quiet one), from
    /// the flags `nat_advance` kept for the candidate: `ID_OFF` where the node's
    /// id is not the candidate's, and with places `PLACE_MOVED` where the node
    /// is not at the candidate's own index (a part of entered + declined).
    fn nat_offer_counts(&mut self, block: usize, w: Native, give: V, counts: &mut Vec<(u32, V)>) {
        let Some(var) = w.n.offer else {
            return;
        };
        let (flags, zero) = (self.s.m.load(block, var), self.s.m.i32(0));
        let mut bits = vec![(rt_count::ID_OFF, 2)];
        if w.places {
            bits.push((rt_count::PLACE_MOVED, 1));
        }
        for (count, bit) in bits {
            let bit = self.s.m.i32(bit);
            let set = self.s.m.bin(block, Bin::And, flags, bit);
            let set = self.s.m.cmp(block, pred::NE, set, zero);
            let offered = self.nat_and(block, give, set);
            counts.push((count, offered));
        }
    }

    /// The card's next candidate for a driven walk, from the current block:
    /// `Proceed` in a loop that passes over the candidates of the instance the
    /// title declined and resolves the first other one to the title's instance,
    /// top level's root, bottom level's root and leaf ([`Lower::hw_resolve`]
    /// on the candidate's accessors), keeping them in the lane's variables.
    /// Returns, in the block it ends in (`self.cur`), the outcome (0: no
    /// candidate, 1: a candidate resolved to a leaf, 2: an anomaly, a
    /// procedural candidate or one that does not resolve) and the candidate's
    /// instance index (-1 for the first and the last). `Proceed`'s result is
    /// only ever a branch condition (`Shader::proceed`). In `check-native` a
    /// third value says, for an anomaly, which link failed: 0 none, 1 a
    /// procedural candidate, then the first that held of the resolve's
    /// ([`Resolved::why`]): 2 a page with no copy, 3 the node names the index
    /// in its low 16 bits only, 4 it names another instance, 5 it names none,
    /// 6 the table's place is empty, 7 it holds the conflict value, 8 not at
    /// the root, 9 no table, 10 outside the table's prefix, 11 no entry, 12 not
    /// an element, 13 another leaf (the codes after 1 are [`OWN_COUNTS`] less
    /// one). `past` is [`Resolved::past`]. A candidate that resolved also leaves
    /// its bottom level's rehydrated mark in `walk_nat_static` and, in
    /// `check-native`, the flags of its offer (bit 0: the node found at a place other
    /// than its own index, bit 1: its id not the candidate's, bit 2: its bottom
    /// level is framed, header dword 15 negative) in `walk_nat_offer`.
    pub(super) fn nat_advance(&mut self, w: Native, site: Site) -> Advance {
        let q = w.n.query;
        let (step, cand, tri, resolve, out) = (
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
        );
        let from = self.cur;
        self.s.m.terminate(from, Term::Br(step));
        // The card's next candidate: none ends the loop (no candidate).
        let more = self.s.proceed(step, q);
        self.s.m.terminate(step, Term::CondBr(more, cand, out));
        // A procedural candidate is an anomaly: a box must never read as a
        // miss, and with the seal no whole slot holds one.
        let kind = self.s.query(cand, q, Query::CandidateType);
        let procedural = self.s.m.i32(candidate::PROCEDURAL_PRIMITIVE);
        let boxed = self.s.m.cmp(cand, pred::EQ, kind, procedural);
        self.s.m.terminate(cand, Term::CondBr(boxed, out, tri));
        // An instance the title declined: the next candidate.
        let index = self.s.query(tri, q, Query::CandidateInstanceIndex);
        let declined = self.s.m.load(tri, w.n.skip);
        let passed = self.s.m.cmp(tri, pred::EQ, index, declined);
        self.s.m.terminate(tri, Term::CondBr(passed, step, resolve));
        // The candidate against the title's own structure.
        self.cur = resolve;
        // (with places, the top-level slot the trace stored: the table's row)
        let places = w.places.then(|| self.s.m.load(resolve, w.made.slot));
        let at = [
            self.s.m.load(resolve, w.n.head[0]),
            self.s.m.load(resolve, w.n.head[1]),
            self.s.m.load(resolve, w.kept.root[0]),
            self.s.m.load(resolve, w.kept.root[1]),
        ];
        let Resolved {
            valid,
            instance,
            instance_at,
            root_pointer,
            bottom,
            bottom_pointer,
            leaf,
            triangle,
            why,
            moved,
            past,
            id_off,
            rehydrated,
            framed,
            ..
        } = self.hw_resolve(w.kept, q, at, None, HitOf::Candidate, true, w.check.is_some(), places);
        // `check-native` with the mask asked for: whether the recognised mask
        // would have hidden this instance from the trace, from the mask byte
        // of its node (dword 12, bits 31:24) read through title memory as the
        // resolve's own loads are, every lane in the block running. Zero
        // where the node's page has no copy (the resolve is not valid then).
        let hidden = match w.n.hidden {
            Some(hidden) => {
                let (node, there) = self.hw_node(instance_at[0], instance_at[1]);
                let word = self.bvh_node_words(node, None, 48, 1)[0];
                let c = self.cur;
                let (k24, zero) = (self.s.m.i32(24), self.s.m.i32(0));
                let byte = self.s.m.bin(c, Bin::LShr, word, k24);
                let mask = self.nat_walk_mask(site);
                let shared = self.s.m.bin(c, Bin::And, byte, mask);
                let none = self.s.m.cmp(c, pred::EQ, shared, zero);
                Some((hidden, self.nat_and(c, there, none)))
            }
            None => None,
        };
        let e = self.cur;
        if let Some((var, hid)) = hidden {
            let (one, zero) = (self.s.m.i32(1), self.s.m.i32(0));
            let hid = self.s.m.select(e, hid, one, zero);
            self.s.m.store(e, var, hid);
        }
        let none = self.s.m.i32(bvh::NONE);
        let has_leaf = self.s.m.cmp(e, pred::NE, leaf, none);
        let ok = self.nat_and(e, valid, has_leaf);
        self.s.m.store(e, w.kept.instance, instance);
        self.s.m.store(e, w.kept.root_pointer, root_pointer);
        self.s.m.store(e, w.kept.bottom[0], bottom[0]);
        self.s.m.store(e, w.kept.bottom[1], bottom[1]);
        self.s.m.store(e, w.n.bottom_ptr, bottom_pointer);
        self.s.m.store(e, w.kept.leaf, leaf);
        // (asked for, so always there)
        if let Some(triangle) = triangle {
            self.s.m.store(e, w.n.tri[0], triangle[0]);
            self.s.m.store(e, w.n.tri[1], triangle[1]);
        }
        self.s.m.store(e, w.n.index, index);
        // (check native: whether this candidate's bottom level is a rehydrated static)
        if let (Some(var), Some(mark)) = (w.n.statics, rehydrated) {
            let (yes, no) = (self.s.m.i32(1), self.s.m.i32(0));
            let mark = self.s.m.select(e, mark, yes, no);
            self.s.m.store(e, var, mark);
        }
        // (check native: the offer's flags, for the counts where it is handed)
        if let Some(var) = w.n.offer {
            let (zero, one, two) = (self.s.m.i32(0), self.s.m.i32(1), self.s.m.i32(2));
            let mut bits = zero;
            if let Some(moved) = moved {
                bits = self.s.m.select(e, moved, one, bits);
            }
            if let Some(id_off) = id_off {
                let with = self.s.m.bin(e, Bin::Or, bits, two);
                bits = self.s.m.select(e, id_off, with, bits);
            }
            // (bit 2: the bottom level is framed, so the title's object ray is not the card's)
            if let Some(framed) = framed {
                let four = self.s.m.i32(4);
                let with = self.s.m.bin(e, Bin::Or, bits, four);
                bits = self.s.m.select(e, framed, with, bits);
            }
            self.s.m.store(e, var, bits);
        }
        let (one, two) = (self.s.m.i32(1), self.s.m.i32(2));
        let got = self.s.m.select(e, ok, one, two);
        // (the first link that failed, the earliest check winning: the
        // selects run from the last to the first)
        let code = why.map(|why| {
            let mut code = self.s.m.i32(0);
            for (n, fails) in why.into_iter().enumerate().rev() {
                let n = self.s.m.i32(n as u32 + 2);
                code = self.s.m.select(e, fails, n, code);
            }
            code
        });
        self.s.m.terminate(e, Term::Br(out));
        // The loop's ways out: no candidate, an anomaly, a candidate.
        let (zero, minus) = (self.s.m.i32(0), self.s.m.i32(u32::MAX));
        let i32t = self.s.t.i32;
        let outcome = self.s.m.phi(out, i32t);
        self.s
            .m
            .set_phi(outcome, vec![(zero, step), (two, cand), (got, e)]);
        let candidate_index = self.s.m.phi(out, i32t);
        self.s.m.set_phi(
            candidate_index,
            vec![(minus, step), (minus, cand), (index, e)],
        );
        let reason = code.map(|code| {
            let (none, procedural) = (self.s.m.i32(0), self.s.m.i32(1));
            let reason = self.s.m.phi(out, i32t);
            self.s
                .m
                .set_phi(reason, vec![(none, step), (procedural, cand), (code, e)]);
            reason
        });
        // (only the check program reads them)
        let flagged = |l: &mut Self, flag: Option<V>| {
            flag.filter(|_| w.check.is_some()).map(|flag| {
                let (i1, never) = (l.s.t.i1, l.s.m.bool(false));
                let phi = l.s.m.phi(out, i1);
                l.s.m.set_phi(phi, vec![(never, step), (never, cand), (flag, e)]);
                phi
            })
        };
        let past = flagged(self, past);
        self.cur = out;
        Advance { outcome, index: candidate_index, reason, past }
    }

    /// Check native, in the current block of a triangle test (`own`, the
    /// title's four result dwords): for the lanes whose test is of the
    /// triangle the card presented (`handed`), whether the title's distance
    /// ([`bvh::hit_t_off`]), barycentrics ([`bvh::uv_off`]) and face
    /// ([`bvh::facing_off`]) are off the card's, with the float operations of
    /// `hw_guided_triangle`. The card's values are the candidate's: no
    /// `Proceed` runs between a hand-over and the tests of its leaf. They are
    /// read in a block only the handed lanes enter, since a candidate's
    /// accessors are defined only at one. Leaves `self.cur` at the block
    /// after; false for every lane not handed. A fourth answer says the title's
    /// test missed, a fifth that its ray at the leaf (object-space origin or
    /// direction, any component) is further from the card's than the walks'
    /// slack allows.
    fn nat_compared(&mut self, w: Native, handed: V, ray: &Ray, own: [V; 4]) -> [V; 5] {
        let (read, after) = (self.s.m.new_block(), self.s.m.new_block());
        let before = self.cur;
        self.s.m.terminate(before, Term::CondBr(handed, read, after));
        let q = w.n.query;
        // The card's distance, barycentrics and face.
        let card_t = self.s.query(read, q, Query::CandidateTriangleRayT);
        let card_u = self
            .s
            .query_vector(read, q, QueryVector::CandidateTriangleBarycentrics, 0);
        let card_v = self
            .s
            .query_vector(read, q, QueryVector::CandidateTriangleBarycentrics, 1);
        let front = self.s.query(read, q, Query::CandidateTriangleFrontFace);
        self.cur = read;
        let [num, den, i, j] = own.map(|x| self.as_float(x));
        let c = self.cur;
        // (the title's test answered a miss: bvh::MISS's numerator, plus infinity)
        let miss_bits = self.s.m.i32(bvh::MISS[0].to_bits());
        let missed = self.s.m.cmp(c, pred::EQ, own[0], miss_bits);
        let t = self.s.m.bin(c, Bin::SDiv, num, den);
        // bvh::hit_t_off
        let slack = self.s.m.f32(bvh::HW_START_SLACK.to_bits());
        let near = self.s.m.f32(bvh::HW_START_NEAR.to_bits());
        let part = self.s.m.bin(c, Bin::Mul, card_t, slack);
        let part = self.s.m.bin(c, Bin::Add, part, near);
        let apart = self.s.m.bin(c, Bin::Sub, t, card_t);
        // (dx.op FAbs)
        let apart = self.unary(6, apart);
        let t_off = self.s.m.cmp(c, pred::UGT, apart, part);
        // bvh::uv_off
        let uv_slack = self.s.m.f32(bvh::UV_SLACK.to_bits());
        let mut uv_off = self.s.m.bool(false);
        for (weight, card) in [(i, card_u), (j, card_v)] {
            let mine = self.s.m.bin(c, Bin::SDiv, weight, den);
            let apart = self.s.m.bin(c, Bin::Sub, mine, card);
            let apart = self.unary(6, apart);
            let off = self.s.m.cmp(c, pred::UGT, apart, uv_slack);
            uv_off = self.s.m.bin(c, Bin::Or, uv_off, off);
        }
        // bvh::facing_off: the title's clockwise against the card's front.
        let fzero = self.s.m.f32(0);
        let clockwise = self.s.m.cmp(c, pred::OGT, den, fzero);
        let facing_off = self.s.m.bin(c, Bin::Xor, clockwise, front);
        // The title's ray at the leaf against the card's object-space ray, each
        // component with the same slack the distance has (relative, plus a floor).
        let mut ray_off = self.s.m.bool(false);
        for (what, mine) in [
            (QueryVector::CandidateObjectRayOrigin, ray.origin),
            (QueryVector::CandidateObjectRayDirection, ray.direction),
        ] {
            for (k, mine) in mine.into_iter().enumerate() {
                let theirs = self.s.query_vector(c, q, what, k as u8);
                let size = self.unary(6, theirs);
                let part = self.s.m.bin(c, Bin::Mul, size, slack);
                let part = self.s.m.bin(c, Bin::Add, part, near);
                let apart = self.s.m.bin(c, Bin::Sub, mine, theirs);
                let apart = self.unary(6, apart);
                let off = self.s.m.cmp(c, pred::UGT, apart, part);
                ray_off = self.s.m.bin(c, Bin::Or, ray_off, off);
            }
        }
        // (a framed bottom level folds a frame into the title's ray, so the two never compare: not
        // counted as off there; t is the same under the frame)
        if let Some(var) = w.n.offer {
            let (flags, four, zero) = (self.s.m.load(c, var), self.s.m.i32(4), self.s.m.i32(0));
            let framed = self.s.m.bin(c, Bin::And, flags, four);
            let framed = self.s.m.cmp(c, pred::NE, framed, zero);
            let plain = self.nat_not(c, framed);
            ray_off = self.nat_and(c, ray_off, plain);
        }
        self.s.m.terminate(c, Term::Br(after));
        // The other lanes: none off.
        let i1 = self.s.t.i1;
        let never = self.s.m.bool(false);
        self.cur = after;
        [t_off, uv_off, facing_off, missed, ray_off].map(|off| {
            let phi = self.s.m.phi(after, i1);
            self.s.m.set_phi(phi, vec![(never, before), (off, c)]);
            phi
        })
    }

    /// The triangle test of a lane walk the card drives ([`bvh::native_triangle`]
    /// is the reference): four result dwords, from the current block, leaving
    /// `self.cur` at the block it ends in. `at`, `node`, `kind` as for
    /// [`Lower::nat_boxes`]. The title's own test where the walk is its own and
    /// at the leaf the card presented (`native-card`: the card's answer from its
    /// distance, barycentrics and face, which are the title's bits: the
    /// title's denominator is positive for what DXR calls front facing in an
    /// instance without the counter-clockwise flag, and dividing by plus or
    /// minus 1.0 is exact); a miss for every other test of a driven walk.
    pub(super) fn nat_triangle(
        &mut self,
        w: Native,
        at: NodeAt,
        node: [V; 2],
        kind: V,
        ray: &Ray,
    ) -> [V; 4] {
        let c = self.cur;
        let state = self.s.m.load(c, w.n.state);
        let start = self.nat_is(c, state, bvh::NAT_START);
        let owned = self.nat_is(c, state, bvh::NAT_OWN);
        let after = self.nat_is(c, state, bvh::NAT_AFTER);
        let own = self.nat_or(c, start, owned);
        let own = self.nat_or(c, own, after);
        // (the leaf's node as the lane keeps it: the address with the half
        // or'ed into its low dword)
        let named = self.s.m.bin(c, Bin::Or, node[0], kind);
        let (want_lo, want_hi) = (self.s.m.load(c, w.n.tri[0]), self.s.m.load(c, w.n.tri[1]));
        let same_lo = self.s.m.cmp(c, pred::EQ, named, want_lo);
        let same_hi = self.s.m.cmp(c, pred::EQ, node[1], want_hi);
        let leafed = self.nat_is(c, state, bvh::NAT_LEAF);
        let handed = self.nat_and(c, same_lo, same_hi);
        let handed = self.nat_and(c, leafed, handed);
        if let Some(check) = w.check {
            let mut rounds = self.nat_is(c, state, bvh::NAT_TOP);
            for s in [bvh::NAT_ENTER, bvh::NAT_LEAF, bvh::NAT_DONE] {
                let is = self.nat_is(c, state, s);
                rounds = self.nat_or(c, rounds, is);
            }
            self.hw_count(check, &[(rt_count::ROUNDS, rounds)]);
        }
        let real = if w.card {
            own
        } else {
            self.nat_or(self.cur, own, handed)
        };
        let (test, other, join) = (
            self.s.m.new_block(),
            self.s.m.new_block(),
            self.s.m.new_block(),
        );
        let head = self.cur;
        self.s.m.terminate(head, Term::CondBr(real, test, other));
        // The title's own test.
        self.cur = test;
        let own_test = self.bvh_triangle(at, kind, ray);
        // Check native: a hit of the title's short of the extent once the
        // driven walk is over (an upper bound of what it lost: the title's
        // walk meets the triangles it was handed again), of those the ones in
        // a walk whose card found no candidate at any step, and the title's
        // test of the triangle the card presented against the card's.
        if let (Some(check), Some(had)) = (w.check, w.n.had) {
            let c = self.cur;
            let miss = self.s.m.i32(bvh::MISS[0].to_bits());
            let hit = self.s.m.cmp(c, pred::NE, own_test[0], miss);
            let (num, den) = (self.as_float(own_test[0]), self.as_float(own_test[1]));
            let t = self.s.m.bin(c, Bin::SDiv, num, den);
            let fzero = self.s.m.f32(0);
            let ahead = self.s.m.cmp(c, pred::OGE, t, fzero);
            let short = self.s.m.cmp(c, pred::OLT, t, ray.extent);
            let candidate = self.nat_and(c, hit, ahead);
            let candidate = self.nat_and(c, candidate, short);
            let lost = self.nat_and(c, after, candidate);
            let (zero, seen) = (self.s.m.i32(0), self.s.m.load(c, had));
            let unseen = self.s.m.cmp(c, pred::EQ, seen, zero);
            let lost_on_miss = self.nat_and(c, lost, unseen);
            let [t_off, uv_off, facing_off, t_miss, ray_off] = self.nat_compared(w, handed, ray, own_test);
            let c = self.cur;
            let mut counts = vec![
                (rt_count::NATIVE_LOST, lost),
                (rt_count::LOST_ON_MISS, lost_on_miss),
                (rt_count::LEAF_TESTED, handed),
                (rt_count::T_OFF, t_off),
                (rt_count::UV_OFF, uv_off),
                (rt_count::FACING_OFF, facing_off),
            ];
            // (the same, once a walk: the lane keeps whether it lost a hit already)
            if let Some(var) = w.n.lost {
                let (zero, was) = (self.s.m.i32(0), self.s.m.load(c, var));
                let fresh = self.s.m.cmp(c, pred::EQ, was, zero);
                let first = self.nat_and(c, lost, fresh);
                let first_on_miss = self.nat_and(c, lost_on_miss, fresh);
                let one = self.s.m.i32(1);
                let now = self.s.m.select(c, lost, one, was);
                self.s.m.store(c, var, now);
                counts.push((rt_count::NATIVE_LOST_WALKS, first));
                counts.push((rt_count::LOST_ON_MISS_WALKS, first_on_miss));
            }
            // (where the triangle compared is in a rehydrated static's leaves)
            if let Some(var) = w.n.statics {
                let (zero, mark) = (self.s.m.i32(0), self.s.m.load(c, var));
                let marked = self.s.m.cmp(c, pred::NE, mark, zero);
                let tested_static = self.nat_and(c, handed, marked);
                let off_static = self.nat_and(c, t_off, marked);
                counts.push((rt_count::LEAF_TESTED_STATIC, tested_static));
                counts.push((rt_count::T_OFF_STATIC, off_static));
            }
            // (the distance off with the title's test a miss, or the rays alike; the
            // face off alone; the ray off)
            let t_miss = self.nat_and(c, t_off, t_miss);
            let same_ray = self.nat_not(c, ray_off);
            let same_ray = self.nat_and(c, t_off, same_ray);
            // (a framed bottom level's rays were never compared: not "alike" either)
            let same_ray = match w.n.offer {
                Some(var) => {
                    let (flags, four, zero) = (self.s.m.load(c, var), self.s.m.i32(4), self.s.m.i32(0));
                    let framed = self.s.m.bin(c, Bin::And, flags, four);
                    let framed = self.s.m.cmp(c, pred::NE, framed, zero);
                    let plain = self.nat_not(c, framed);
                    self.nat_and(c, same_ray, plain)
                }
                None => same_ray,
            };
            let on_time = self.nat_not(c, t_off);
            let facing_only = self.nat_and(c, facing_off, on_time);
            counts.push((rt_count::T_MISS, t_miss));
            counts.push((rt_count::RAY_OFF, ray_off));
            counts.push((rt_count::T_OFF_RAY_SAME, same_ray));
            counts.push((rt_count::FACING_ONLY, facing_only));
            self.hw_count(check, &counts);
        }
        let test_end = self.cur;
        self.s.m.terminate(test_end, Term::Br(join));
        // Any other test of a driven walk: a miss, but at the leaf the card
        // presented in `native-card`, which answers from the card.
        let miss = bvh::MISS.map(|f| self.s.m.i32(f.to_bits()));
        let i32t = self.s.t.i32;
        let mut results = Vec::with_capacity(4);
        let mut ways: Vec<(Vec<V>, usize)> = vec![(own_test.to_vec(), test_end)];
        if w.card {
            let (carded, missed) = (self.s.m.new_block(), self.s.m.new_block());
            self.s
                .m
                .terminate(other, Term::CondBr(handed, carded, missed));
            self.s.m.terminate(missed, Term::Br(join));
            ways.push((miss.to_vec(), missed));
            // The card's distance, barycentrics and face of the candidate
            // presented: (s*t, s, s*u, s*v) with s plus or minus 1.0.
            self.cur = carded;
            let q = w.n.query;
            let t = self.s.query(carded, q, Query::CandidateTriangleRayT);
            let u = self
                .s
                .query_vector(carded, q, QueryVector::CandidateTriangleBarycentrics, 0);
            let v = self
                .s
                .query_vector(carded, q, QueryVector::CandidateTriangleBarycentrics, 1);
            let front = self.s.query(carded, q, Query::CandidateTriangleFrontFace);
            let (plus, minus) = (
                self.s.m.f32(1.0f32.to_bits()),
                self.s.m.f32((-1.0f32).to_bits()),
            );
            let s = self.s.m.select(carded, front, plus, minus);
            let st = self.s.m.bin(carded, Bin::Mul, s, t);
            let su = self.s.m.bin(carded, Bin::Mul, s, u);
            let sv = self.s.m.bin(carded, Bin::Mul, s, v);
            let answer = [st, s, su, sv].map(|f| self.as_int(f));
            self.s.m.terminate(carded, Term::Br(join));
            ways.push((answer.to_vec(), carded));
        } else {
            self.s.m.terminate(other, Term::Br(join));
            ways.push((miss.to_vec(), other));
        }
        self.cur = join;
        for k in 0..4 {
            let phi = self.s.m.phi(join, i32t);
            self.s.m.set_phi(
                phi,
                ways.iter().map(|(words, from)| (words[k], *from)).collect(),
            );
            results.push(phi);
        }
        [results[0], results[1], results[2], results[3]]
    }
}
