//! The lane walk the card drives (`native.rs`, `VICTORY_RT_HW=native`): the program the
//! lowering makes in the three native modes, and on the card, in the manner of
//! `hw_walks_tests.rs` (programs assembled from instruction dwords, lowered with the host's walks
//! in a mode, validated by `dxil.dll` when it is there).
//!
//! What is pinned: a lane walk lowered native keeps the driven walk's state, reads the card's
//! candidates and never a committed hit; `native-card` alone reads the candidate's face, check
//! native alone counts; a wave walk keeps the miss end and the bound as the guided modes' do; the
//! older modes declare nothing of it. On the card: a lane through a square the title's tree holds
//! is handed its instance and leaf in the rounds the title's own loop would ask in, and answered
//! for the leaf's two halves as the reference's walk is; a slot the seal does not call whole is
//! the title's own walk, answer for answer.

use super::hw_walks_tests::{
    CARD_BASE, CARD_RECORD, THREADS, asks, card_shader, declares, guided_walk_masked,
    guided_walk_program, lane_program, lowered, lowered_reading, validate, wave_program,
};
use super::shader::{Query, SLOT_RT_COUNTS};
use super::walks_tests::{
    Asm, LANE, S6_IS_58, SHIFT_S6_TO_S5, and_literal, and_scalar, lane_walk_masked,
};
use super::{
    RAY_QUERY_BOUND, RAY_QUERY_CHECK, RAY_QUERY_CHECK_GUIDED, RAY_QUERY_CHECK_NATIVE,
    RAY_QUERY_FLOOR_MISS, RAY_QUERY_FLOOR_TRACE, RAY_QUERY_MASKED, RAY_QUERY_NATIVE,
    RAY_QUERY_NATIVE_CARD, RAY_QUERY_ON, RAY_QUERY_OWN_DONE, RayTracing,
};

/// The names of the driven walk's variables, as the module declares them.
const STATE: [&str; 8] = [
    "walk_nat_state",
    "walk_nat_cur",
    "walk_nat_skip",
    "walk_nat_index",
    "walk_nat_bottom",
    "walk_nat_head_lo",
    "walk_nat_head_hi",
    "walk_nat_tri_lo",
];

/// A lane walk in the three native modes keeps the driven walk's state, reads each candidate's
/// type, instance and distance, reads no committed hit, and says it runs whole (guided); the face
/// of a candidate only in `native-card`, and the counts' buffer only in `check-native`.
#[test]
fn a_lane_walk_in_the_native_modes_is_driven_by_the_candidates() {
    let lane = lane_program(LANE);
    for mode in [
        RAY_QUERY_NATIVE,
        RAY_QUERY_NATIVE_CARD,
        RAY_QUERY_CHECK_NATIVE,
    ] {
        let (l, read) = lowered_reading(&lane, mode);
        assert_eq!(
            l.ray_tracing,
            RayTracing::Hardware { walks: 1, whole: 1 },
            "mode {mode}"
        );
        asks(&l, "a driven lane walk");
        for name in STATE {
            assert!(declares(&l.dxil, name), "mode {mode}: {name}");
        }
        for q in [
            Query::CandidateType,
            Query::CandidateInstanceIndex,
            Query::CandidateTriangleRayT,
        ] {
            assert!(read.contains(&q), "mode {mode}: reads {q:?}, {read:?}");
        }
        assert!(
            !read.contains(&Query::CommittedRayT),
            "mode {mode}: reads no committed hit, {read:?}"
        );
        assert_eq!(
            read.contains(&Query::CandidateTriangleFrontFace),
            mode != RAY_QUERY_NATIVE,
            "mode {mode}: the face is read for the card's answer in native-card and for the comparison in check native"
        );
        assert_eq!(
            l.root_uavs.contains(&SLOT_RT_COUNTS),
            mode == RAY_QUERY_CHECK_NATIVE,
            "mode {mode}: only check native counts"
        );
        // (the guide's own counts are not made: the walk is not guided)
        assert!(
            !declares(&l.dxil, "walk_visits"),
            "mode {mode}: no check guided state"
        );
        // (whether a step found a candidate is kept only to count, so only check native has it)
        assert_eq!(
            declares(&l.dxil, "walk_nat_had"),
            mode == RAY_QUERY_CHECK_NATIVE,
            "mode {mode}: the candidate kept for the lost count"
        );
        // (and the same for what the lost counts per walk, the nearer commits after the end and the
        // statics' mark keep)
        for name in ["walk_nat_after", "walk_nat_lost", "walk_nat_static", "walk_nat_offer"] {
            assert_eq!(
                declares(&l.dxil, name),
                mode == RAY_QUERY_CHECK_NATIVE,
                "mode {mode}: {name}"
            );
        }
        validate(&l.dxil, "a driven lane walk");
    }
    // The three are three programs.
    let bytes: Vec<Vec<u8>> = [
        RAY_QUERY_NATIVE,
        RAY_QUERY_NATIVE_CARD,
        RAY_QUERY_CHECK_NATIVE,
    ]
    .iter()
    .map(|&m| lowered(&lane, m, false).dxil)
    .collect();
    assert!(bytes[0] != bytes[1] && bytes[0] != bytes[2] && bytes[1] != bytes[2]);
}

/// The floors (`VICTORY_RT_HW_OWN_DONE`, `_FLOOR_TRACE`, `_FLOOR_MISS`) change the driven lane
/// walk and nothing else. Miss traces nothing in the lane walk; Trace traces the opaque query where
/// plain native traces the driven one, and reads the committed status; own done makes the same calls
/// as plain native; none allocates another ray query. Each validates, with the mask and the places
/// too, and each is a program of its own.
#[test]
fn a_floor_changes_the_driven_lane_walk_and_nothing_else() {
    use super::RAY_QUERY_PLACES;
    let lane = lane_program(LANE);
    let (plain, plain_read) = lowered_reading(&lane, RAY_QUERY_NATIVE);
    assert!(plain.ray_traces > 0, "plain native traces in its lane walk");
    assert!(!plain_read.contains(&Query::CommittedStatus), "plain native reads no committed status");
    let mut seen = vec![plain.dxil.clone()];
    for (floor, name) in [
        (RAY_QUERY_OWN_DONE, "own done"),
        (RAY_QUERY_FLOOR_TRACE, "floor trace"),
        (RAY_QUERY_FLOOR_MISS, "floor miss"),
    ] {
        let (l, read) = lowered_reading(&lane, RAY_QUERY_NATIVE | floor);
        assert_eq!(l.ray_tracing, RayTracing::Hardware { walks: 1, whole: 1 }, "{name}");
        asks(&l, name);
        assert_eq!(l.ray_queries, plain.ray_queries, "{name}: no further ray query");
        let (traces, status) = match floor {
            RAY_QUERY_FLOOR_MISS => (0, false),
            RAY_QUERY_FLOOR_TRACE => (plain.ray_traces, true),
            _ => (plain.ray_traces, false),
        };
        assert_eq!(l.ray_traces, traces, "{name}: the lane walk's traces");
        assert_eq!(read.contains(&Query::CommittedStatus), status, "{name}: the committed status");
        assert!(!read.contains(&Query::CommittedRayT), "{name}: no committed hit read");
        validate(&l.dxil, name);
        // (each is a program of its own, with the mask and the places too)
        assert!(!seen.contains(&l.dxil), "{name}: differs from the others");
        seen.push(l.dxil);
        let with = lowered(&lane, RAY_QUERY_NATIVE | floor | RAY_QUERY_MASKED | RAY_QUERY_PLACES, false);
        validate(&with.dxil, name);
    }
    // (a floor on any other mode is no floor: the walk is that mode's own)
    for mode in [RAY_QUERY_NATIVE_CARD, RAY_QUERY_CHECK_NATIVE] {
        for floor in [RAY_QUERY_OWN_DONE, RAY_QUERY_FLOOR_TRACE, RAY_QUERY_FLOOR_MISS] {
            assert_eq!(lowered(&lane, mode | floor, false).dxil, lowered(&lane, mode, false).dxil, "mode {mode}, floor {floor:#x}");
        }
    }
}

/// A wave walk in a native mode keeps the miss end and the bound: no driven state, the committed
/// hit read as the guided modes read it, and the seal read before its trace (a `FORCE_OPAQUE`
/// query still).
#[test]
fn a_wave_walk_in_a_native_mode_keeps_the_bound_and_the_miss_end() {
    let wave = wave_program();
    for mode in [
        RAY_QUERY_NATIVE,
        RAY_QUERY_NATIVE_CARD,
        RAY_QUERY_CHECK_NATIVE,
    ] {
        let (l, read) = lowered_reading(&wave, mode);
        assert_eq!(
            l.ray_tracing,
            RayTracing::Hardware { walks: 1, whole: 0 },
            "mode {mode}"
        );
        asks(&l, "a wave walk");
        assert!(
            !declares(&l.dxil, "walk_nat_state"),
            "mode {mode}: no driven state"
        );
        assert!(
            declares(&l.dxil, "walk_guide"),
            "mode {mode}: it ends on the card's miss"
        );
        let (_, on) = lowered_reading(&wave, RAY_QUERY_ON);
        assert!(
            read.contains(&Query::CommittedRayT) && on.contains(&Query::CommittedRayT),
            "mode {mode}: reads CommittedRayT as on does"
        );
        assert!(
            !read.contains(&Query::CandidateInstanceIndex),
            "mode {mode}: no candidate of a driven walk"
        );
        validate(&l.dxil, "a wave walk in a native mode");
    }
    // (the seal read is the one addition: the program is not mode 1's)
    assert_ne!(
        lowered(&wave, RAY_QUERY_NATIVE, false).dxil,
        lowered(&wave, RAY_QUERY_ON, false).dxil
    );
}

/// The older modes keep nothing of the driven walk and read no candidate but the veto's type.
#[test]
fn the_older_modes_declare_no_driven_walk() {
    for (what, program) in [("lane", lane_program(LANE)), ("wave", wave_program())] {
        for mode in [
            RAY_QUERY_ON,
            RAY_QUERY_CHECK,
            RAY_QUERY_BOUND,
            RAY_QUERY_CHECK_GUIDED,
        ] {
            let (l, read) = lowered_reading(&program, mode);
            for name in STATE {
                assert!(!declares(&l.dxil, name), "{what}, mode {mode}: no {name}");
            }
            for q in &read {
                let candidate = matches!(
                    q,
                    Query::CandidateType
                        | Query::CandidateInstanceIndex
                        | Query::CandidateTriangleRayT
                        | Query::CandidateTriangleFrontFace
                        | Query::CandidateGeometryIndex
                        | Query::CandidatePrimitiveIndex
                        | Query::CandidateInstanceContribution
                );
                assert!(
                    !candidate || *q == Query::CandidateType,
                    "{what}, mode {mode}: reads {q:?}"
                );
            }
        }
    }
}

/// FNV-1a over 64 bits: a program's bytes, pinned in a test as one number.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// With no native mode asked for, nothing of the driven walk is in the program: the lane and wave
/// test programs lowered in on and check guided (the two modes `hw_walks_tests.rs` pins no bytes
/// of; the bound's and check mode's are pinned there) are, byte for byte, what the same lowering
/// made before the native modes were written (length and FNV-1a taken from the tree at the commit
/// before them, with the extractions of the rows, the finite test and the resolve in place). A
/// change to the lowering of everything, not of the walks, moves these numbers too: pin them
/// again from a build where the walks are untouched.
#[test]
fn the_older_modes_lower_to_the_bytes_they_always_did() {
    for (what, program, mode, pinned) in [
        (
            "lane",
            lane_program(LANE),
            RAY_QUERY_ON,
            (9704, 0x09c7_fa9f_d58a_d963),
        ),
        (
            "lane",
            lane_program(LANE),
            RAY_QUERY_CHECK_GUIDED,
            (12776, 0xdb44_ea51_ab82_3a73),
        ),
        (
            "wave",
            wave_program(),
            RAY_QUERY_ON,
            (13048, 0x0adb_d26e_4e8c_9f97),
        ),
        (
            "wave",
            wave_program(),
            RAY_QUERY_CHECK_GUIDED,
            (14360, 0x2006_fc2f_d44d_58ad),
        ),
    ] {
        let l = lowered(&program, mode, false);
        assert_eq!((l.dxil.len(), fnv(&l.dxil)), pinned, "{what}, mode {mode}");
    }
}

/// The mask flag changes nothing in a walk with no recognised mask test: the trace takes every
/// instance and the program is the plain native one, byte for byte.
#[test]
fn the_mask_flag_leaves_the_driven_program_as_it_was() {
    let lane = lane_program(LANE);
    let plain = lowered(&lane, RAY_QUERY_NATIVE, false);
    let masked = lowered(&lane, RAY_QUERY_NATIVE | RAY_QUERY_MASKED, false);
    assert_eq!(plain.dxil, masked.dxil);
    assert_eq!(
        masked.ray_tracing,
        RayTracing::Hardware { walks: 1, whole: 1 }
    );
    // (a mode that is not native, the flag or'ed in, is refused before it gets here)
    assert_eq!(
        super::lower::ray_query_mode(RAY_QUERY_ON | RAY_QUERY_MASKED),
        0
    );
}

/// The native program of a lane walk with the mask tests `tests` (and `pre` before its loop).
fn masked_lane(pre: &[u32], tests: &[&[u32]]) -> crate::native::NativeProgram {
    let mut a = Asm::default();
    lane_walk_masked(&mut a, pre, tests);
    super::hw_walks_tests::native(a.code())
}

/// The masks the trace took in a lowering of `program` in `mode`, then those the hidden count
/// tested against (`TEST_MASKS`: a constant, or `None` for one made from a scalar), with the
/// lowering.
fn lowered_masks(
    program: &crate::native::NativeProgram,
    mode: u32,
) -> (super::lower::Lowered, Vec<Option<u32>>) {
    super::lower::intersect::TEST_MASKS.with_borrow_mut(Vec::clear);
    let l = lowered(program, mode, false);
    let masks = super::lower::intersect::TEST_MASKS.with_borrow_mut(std::mem::take);
    (l, masks)
}

/// With the mask asked for, a lane walk with a literal mask test traces with that byte; in plain
/// native and in `check-native` the trace takes every instance (0xFF), and `check-native` alone
/// keeps what the recognised mask would have hidden (`walk_nat_hidden`, counted `MASK_WRONG`)
/// and tests it against the recognised byte. A shifted scalar traces with that scalar's low
/// byte, a different program from the literal's. All validate.
#[test]
fn a_recognised_mask_is_the_traces_only_when_asked_for_and_never_in_check_native() {
    let literal = masked_lane(&[], &[&and_literal(0x3C00_0000, 13)]);
    let masked = RAY_QUERY_NATIVE | RAY_QUERY_MASKED;
    let checking = RAY_QUERY_CHECK_NATIVE | RAY_QUERY_MASKED;
    // (what each way of asking does to the trace's mask and to the variable)
    for (mode, trace, hidden) in [
        (RAY_QUERY_NATIVE, vec![Some(0xFF)], false),
        (RAY_QUERY_NATIVE_CARD, vec![Some(0xFF)], false),
        (RAY_QUERY_CHECK_NATIVE, vec![Some(0xFF)], false),
        (masked, vec![Some(0x3C)], false),
        (
            RAY_QUERY_NATIVE_CARD | RAY_QUERY_MASKED,
            vec![Some(0x3C)],
            false,
        ),
        // (the trace's constant, then the byte the hidden test is made against)
        (checking, vec![Some(0xFF), Some(0x3C)], true),
    ] {
        let (l, got) = lowered_masks(&literal, mode);
        assert_eq!(
            l.ray_tracing,
            RayTracing::Hardware { walks: 1, whole: 1 },
            "mode {mode:#x}"
        );
        assert_eq!(got, trace, "mode {mode:#x}: the masks lowered");
        assert_eq!(
            declares(&l.dxil, "walk_nat_hidden"),
            hidden,
            "mode {mode:#x}: walk_nat_hidden"
        );
        validate(&l.dxil, "a driven walk with a recognised mask");
    }
    // (the mask is in the bytes: other than plain native's, and other than another mask's)
    let plain = lowered(&literal, RAY_QUERY_NATIVE, false);
    let four = lowered(&literal, masked, false);
    assert_ne!(plain.dxil, four.dxil);
    let eight = lowered(
        &masked_lane(&[], &[&and_literal(0x5A00_0000, 13)]),
        masked,
        false,
    );
    assert_ne!(four.dxil, eight.dxil);
    // (asked for or not, a walk with no mask test is the plain program)
    let bare = lane_program(LANE);
    assert_eq!(
        lowered(&bare, masked, false).dxil,
        lowered(&bare, RAY_QUERY_NATIVE, false).dxil
    );
    // A scalar of the walk's own: not a constant of ours.
    let scalar = masked_lane(&[S6_IS_58, SHIFT_S6_TO_S5], &[&and_scalar(5, 13)]);
    let (l, got) = lowered_masks(&scalar, masked);
    assert_eq!(
        got,
        vec![None],
        "a scalar's mask is made from its value, not a constant"
    );
    validate(&l.dxil, "a driven walk with a scalar mask");
    assert_ne!(l.dxil, four.dxil);
}

/// Plain `check-native` (the mask not asked for) declares no `walk_nat_hidden` for a walk with a
/// literal mask test, and its program is the one it was before `MASK_WRONG`: that count is made
/// only when the mask is asked for, so plain check-native has no extra wave reduction. The bare
/// lane walk's program is pinned (length and FNV-1a), as the older modes' are above; check native's was
/// pinned again when it began to tell the causes of a walk left to the title's own apart, and again when it told apart what an instance node that does not name itself holds, and again when it counted the empty and conflicting places, the later causes and the triangle's disagreements apart, and again when it kept the flags of an offered instance for its counts, and again when it counted the ray off apart for a framed bottom level, and again when it left the framed ones out of the t off with the rays alike.
#[test]
fn plain_check_native_makes_no_mask_count() {
    let literal = masked_lane(&[], &[&and_literal(0x3C00_0000, 13)]);
    let plain = lowered(&literal, RAY_QUERY_CHECK_NATIVE, false);
    assert!(!declares(&plain.dxil, "walk_nat_hidden"));
    let bare = lowered(&lane_program(LANE), RAY_QUERY_CHECK_NATIVE, false);
    assert_eq!(
        (bare.dxil.len(), fnv(&bare.dxil)),
        (21692, 0x12ce_df27_4cd3_75fc)
    );
}

/// Rounds of the driven card test's walk: the top level's root, the bottom level's root, the
/// leaf's first half, its second half, the bottom level's root again, the top level's root again.
const ROUNDS: u32 = 6;

/// Where the seal's slot words begin in the test's leaves view: past its one table.
const SEAL_AT: u32 = 256;

/// Where slot 0's table of places begins in the test's leaves view: past the seal's slot word.
const PLACES_AT: u32 = SEAL_AT + 64;

/// A driven lane walk on the card: the scene of `a_guided_walk_is_handed_its_instance_and_leaf_
/// and_ends_on_the_card` (a top level of the title's holding one instance, a bottom level with a
/// box root and a leaf, the card's structure a square across the rays' way) with a real pair node
/// for the leaf, the seal's slot word in the leaves' view, and the six rounds the title's own loop
/// would ask in. Mode 5 answers the instance, then the leaf, then for the leaf's two halves the
/// reference's own answer for the one the ray crosses and a miss for the other, then nothing twice;
/// a lane beside the square gets nothing at once and then misses; a lane whose records never
/// shorten the extent gets the same answers (a decline costs no walk of ours). With the slot's
/// word 0 every round is the reference's own answer. Mode 6 answers the crossed half from the
/// card, within the guided walk's own slack of the reference. Skipped without a card that traces
/// inline.
#[test]
fn a_driven_walk_is_handed_its_instance_and_leaf_and_answers_the_leaf_s_halves_on_the_card() {
    driven_card_scene(Fault::None);
}

/// Check native's counts say which link failed. The scene above run with one thing wrong each
/// time: every lane the card's trace crosses leaves the driven walk at its first step, counted
/// under its cause and no other (the causes add up to the lanes left), or, for the card's
/// structure moved off the title's, no lane has a candidate and the title's hits are lost on a
/// miss; the card's square at another distance is a walk handed its leaf whose triangle the
/// title's test finds off by distance (and by nothing else). Skipped without a card that traces
/// inline.
#[test]
fn a_walk_the_card_cannot_resolve_is_counted_by_its_cause() {
    for fault in [
        Fault::NoEntry,
        Fault::Header,
        Fault::Primitive,
        Fault::OtherBottom,
        Fault::Outside,
        Fault::Moved,
        Fault::Shifted,
        Fault::Order,
        Fault::HighHalf,
        Fault::Transform,
        Fault::TransformFramed,
        Fault::Id,
        Fault::Static,
        Fault::StaticNoEntry,
        Fault::PlaceEmpty,
        Fault::PlaceConflict,
        Fault::SecondNoEntry,
        Fault::Offered,
        Fault::Missed,
        Fault::Flipped,
        Fault::StaticShifted,
        Fault::PlaceEmptyPast,
        Fault::MovedWide,
        Fault::Declined,
        Fault::DeclinedHidden,
    ] {
        driven_card_scene(fault);
    }
}

/// What is wrong in the scene of `driven_card_scene`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    /// Nothing: the card's square is the title's.
    None,
    /// The table's entries for the leaf are `NO_LEAF`.
    NoEntry,
    /// The entries name the bottom level's header, which is no element.
    Header,
    /// The leaf node holds other primitives than the table's entry says.
    Primitive,
    /// The instance's base points at another bottom level, with no elements.
    OtherBottom,
    /// The table's prefix holds no primitive of the leaf's geometry (an empty range).
    Outside,
    /// The card's square is far from the title's: no ray crosses it.
    Moved,
    /// The card's square is a unit further along the rays.
    Shifted,
    /// The title's instance nodes are not in the order of its records: two instances, place 0 holds
    /// instance 1 and place 1 holds instance 0 (dword 28 names it). Without the places the node at
    /// the candidate's index names another instance; with the table of places it is found.
    Order,
    /// The title's instance node names the instance in its low 16 bits only (dword 28 holds
    /// 0x0001_0000 for instance 0). Without the places it counts as such; with them it resolves.
    HighHalf,
    /// The title's ray at the leaf is a unit behind the card's object-space ray (the instance
    /// node's inverse moved): the title's test finds the triangle a unit further, and the rays
    /// differ.
    Transform,
    /// `Transform` in a bottom level whose header's dword 15 is negative (the title's instance encoder
    /// folds a frame into the ray there): the distance is off and the rays are not counted as off.
    TransformFramed,
    /// The title's instance node holds another id (dword 12) than the card's instance.
    Id,
    /// The bottom level's header carries the rehydrated mark (bit 17 of dword 0).
    Static,
    /// The mark, and the table's entries `NO_LEAF`: a lane with no entry in a static.
    StaticNoEntry,
    /// The table of places holds `NO_LEAF` for the instance (with the places asked for).
    PlaceEmpty,
    /// The table of places holds the conflict value for the instance.
    PlaceConflict,
    /// A second instance behind the first on the rays, whose triangle's entry in the table is
    /// `NO_LEAF`: the first resolves and is driven, the second is an anomaly at a later step.
    SecondNoEntry,
    /// The places swapped as in `Order`, and a second instance behind the first on the rays, whose
    /// node (at place 0) holds another id than the card's: the first is offered at the step that
    /// found it, the second, found at the bottom level's root where the title declined the first
    /// leaf, at the top level's root a round later (the quiet path). Both nodes are off their own
    /// index; only the second's id is wrong.
    Offered,
    /// The title's leaf is far from the rays while the card's square is across them: the title's
    /// test of the presented triangle is a miss.
    Missed,
    /// The card's square winds the other way than the title's leaf: the same distance, the face
    /// off.
    Flipped,
    /// `Static` and `Shifted` together: the distance off in a rehydrated static's leaves.
    StaticShifted,
    /// `PlaceEmpty` with the header's instance count 0: the empty place is past the count.
    PlaceEmptyPast,
    /// `Moved`, with a title's leaf of two big triangles that every ray crosses: the title's walk
    /// after the card's end commits two hits a lane.
    MovedWide,
    /// The title is handed the instance and goes back to the top level's root without entering it,
    /// in a program with a recognised mask the instance's mask byte (0xFF) does not hide: the decline
    /// is counted, not as one the mask would have hidden.
    Declined,
    /// `Declined` with the instance node's mask byte (0x03) one the recognised mask (0x3C) hides:
    /// the decline counts as hidden too.
    DeclinedHidden,
}

/// The driven card test's scene, with `fault` in it (`Fault::None`: the whole test above).
fn driven_card_scene(fault: Fault) {
    use super::host::{Dispatch, Geometry, Host, Instance, Root, Stride, View};
    use super::lower::intersect::{TEST_PLACES_AT, TEST_SEAL_AT};
    use super::{RAY_QUERY_PLACES, RT_LEAF_VIEW, RT_ROW_BYTES, RT_SLOTS, USER_RT_VIEWS};
    use crate::bvh::{self, NONE, Ray, tests as nodes};
    use crate::native::RootType;
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 card; skipped");
        return;
    };
    if !host.inline_ray_tracing() {
        eprintln!("the card has no raytracing tier 1.1; skipped");
        return;
    }
    // Title memory: the rounds' records, then the top level and the bottom level, each on 256 bytes.
    let records = ROUNDS * THREADS * CARD_RECORD;
    let top = CARD_BASE + u64::from(records);
    let bottom = top + 512;
    // (a second bottom level after the first, for `Fault::OtherBottom`)
    let other_bottom = bottom + 512;
    let mut memory = vec![0u32; (records as usize + 1536) / 4];
    let mut put = |at: u64, words: &[u32]| {
        let w = ((at - CARD_BASE) / 4) as usize;
        memory[w..w + words.len()].copy_from_slice(words);
    };
    // The top level: the header (dword 12 the root pointer, kind 5 at byte 64; dword 13 the
    // instances' offset, 192), the root (its one child the instance), instance 0 naming itself.
    const ROOT_POINTER: u32 = (64 >> 6 << 3) | 5;
    const ELEMENTS: u32 = 192;
    let instance = bvh::instance_child(ELEMENTS, 0).expect("a pointer");
    put(top + 48, &[ROOT_POINTER, ELEMENTS]);
    // (the header's instance count, dword 3)
    let instance_count = match fault {
        Fault::Order | Fault::SecondNoEntry | Fault::Offered => 2,
        Fault::PlaceEmptyPast => 0,
        _ => 1,
    };
    put(top + 12, &[instance_count]);
    // (`Fault::Id`, `Fault::Offered`: the node's dword 12, whose low 24 bits are its instance id;
    // in `Offered` the node at place 0 is instance 1's, which the card calls 1)
    if fault == Fault::Id {
        put(top + u64::from(ELEMENTS) + 48, &[5]);
    }
    if fault == Fault::Offered {
        put(top + u64::from(ELEMENTS) + 48, &[7]);
    }
    // (the mask byte, bits 31:24 of the same dword)
    match fault {
        Fault::Declined => put(top + u64::from(ELEMENTS) + 48, &[0xFF00_0000]),
        Fault::DeclinedHidden => put(top + u64::from(ELEMENTS) + 48, &[0x0300_0000]),
        _ => {}
    }
    let declined = matches!(fault, Fault::Declined | Fault::DeclinedHidden);
    // (`Fault::Static`: the rehydrated mark in the bottom level's header)
    let static_mark = matches!(fault, Fault::Static | Fault::StaticNoEntry | Fault::StaticShifted);
    if static_mark {
        put(bottom, &[1 << 17]);
    }
    if fault == Fault::TransformFramed {
        put(bottom + 60, &[1 << 31]);
    }
    let scene = [-1.0f32, -1.0, -1.0, 10.0, 6.0, 1.0];
    let root = nodes::box32(
        [instance, NONE, NONE, NONE],
        [scene, [f32::NAN; 6], [f32::NAN; 6], [f32::NAN; 6]],
    );
    put(top + 64, &root);
    let based = if fault == Fault::OtherBottom {
        other_bottom
    } else {
        bottom
    };
    put(
        top + u64::from(ELEMENTS) + 56,
        &[ROOT_POINTER, (based >> 8) as u32],
    );
    // (the node's dword 28: the instance it is)
    let named = match fault {
        Fault::Order | Fault::Offered => 1,
        Fault::HighHalf => 0x0001_0000,
        _ => 0,
    };
    put(top + u64::from(ELEMENTS) + 112, &[named]);
    if matches!(fault, Fault::Order | Fault::Offered) {
        // The node at place 1: the same bottom level, naming instance 0.
        put(
            top + u64::from(ELEMENTS) + 128 + 56,
            &[ROOT_POINTER, (based >> 8) as u32],
        );
        put(top + u64::from(ELEMENTS) + 128 + 112, &[0]);
    }
    if fault == Fault::SecondNoEntry {
        // The node at place 1 names itself, over the same bottom level.
        put(
            top + u64::from(ELEMENTS) + 128 + 56,
            &[ROOT_POINTER, (based >> 8) as u32],
        );
        put(top + u64::from(ELEMENTS) + 128 + 112, &[1]);
    }
    // The bottom level: its root's one child the leaf (in a box behind the rays: the title's own
    // test of it enters nothing), and the leaf, the square's two triangles A B C and A C D as the
    // title's builder keeps a pair (vertices B A C D; dword 15 naming each triangle's I and J;
    // dword 12 geometry 0 and the pair bit, 13 and 14 the primitives 0 and 1).
    put(bottom + 12, &[1]);
    put(bottom + 52, &[192]);
    let leaf: u32 = 192 >> 6 << 3;
    let leaf_at = bottom + 192;
    let behind = [-20.0f32, -1.0, -1.0, -10.0, 1.0, 1.0];
    let bottom_root = nodes::box32(
        [leaf, NONE, NONE, NONE],
        [behind, [f32::NAN; 6], [f32::NAN; 6], [f32::NAN; 6]],
    );
    put(bottom + 64, &bottom_root);
    let (a, b, c, d) = (
        [5.0f32, -2.0, -2.0],
        [5.0, 2.0, -2.0],
        [5.0, 2.0, 2.0],
        [5.0, -2.0, 2.0],
    );
    // The title's leaf holds the square as the card's does, but for `Missed` (far from the rays)
    // and `MovedWide` (two big triangles, each across every ray).
    let (ta, tb, tc, td) = match fault {
        Fault::Missed => {
            let far = |v: [f32; 3]| [v[0], v[1] + 100.0, v[2]];
            (far(a), far(b), far(c), far(d))
        }
        Fault::MovedWide => ([5.0f32, -20.0, -20.0], [5.0, 20.0, -20.0], [5.0, 0.0, 40.0], [5.0, 20.0, -20.0]),
        _ => (a, b, c, d),
    };
    let mut pair = nodes::triangles(&[tb, ta, tc, td], 0b1000 | 0b0110 << 8);
    pair[12..15].copy_from_slice(&[bvh::TRIANGLE_PAIR | 1, 0, 1]);
    assert_eq!(
        bvh::triangle_vertices(&pair, 0),
        [ta, tb, tc],
        "triangle 0 as the input's"
    );
    assert_eq!(
        bvh::triangle_vertices(&pair, 1),
        [ta, tc, td],
        "triangle 1 as the input's"
    );
    if fault == Fault::Primitive {
        pair[13..15].copy_from_slice(&[5, 6]);
    }
    put(leaf_at, &pair[..16]);
    // The card's structure: the same two triangles, geometry 0, primitives 0 and 1.
    let square = [a, b, c, a, c, d];
    let square = match fault {
        Fault::Moved | Fault::MovedWide => square.map(|v| [v[0], v[1] + 100.0, v[2]]),
        Fault::Shifted | Fault::StaticShifted => square.map(|v| [v[0] + 1.0, v[1], v[2]]),
        // (the same triangles wound the other way: A C B and A D C)
        Fault::Flipped => [a, c, b, a, d, c],
        _ => square,
    };
    // (`Fault::Offered`: a second instance's square a unit behind the first's)
    let next = square.map(|v| [v[0] + 1.0, v[1], v[2]]);
    // (`Fault::Order`: a second instance, its square far from the rays)
    let far = square.map(|v| [v[0], v[1] + 100.0, v[2]]);
    // (`Fault::SecondNoEntry`: a second geometry of three triangles, the first two far off and the
    // third across the rays way a unit behind the square, which the table has no entry for)
    let behind_square = [
        far[0], far[1], far[2], far[3], far[4], far[5],
        [6.0f32, -6.0, -6.0], [6.0, 6.0, -6.0], [6.0, 0.0, 6.0],
    ];
    let mut instances = vec![Instance {
        transform: Instance::IDENTITY,
        id: 0,
        mask: 0xFF,
        flags: 0,
        geometry: Geometry::Triangles {
            vertices: &square,
            opaque: true,
        },
    }];
    if fault == Fault::Order {
        instances.push(Instance {
            transform: Instance::IDENTITY,
            id: 1,
            mask: 0xFF,
            flags: 0,
            geometry: Geometry::Triangles {
                vertices: &far,
                opaque: true,
            },
        });
    }
    if fault == Fault::Offered {
        instances.push(Instance {
            transform: Instance::IDENTITY,
            id: 1,
            mask: 0xFF,
            flags: 0,
            geometry: Geometry::Triangles {
                vertices: &next,
                opaque: true,
            },
        });
    }
    if fault == Fault::SecondNoEntry {
        instances.push(Instance {
            transform: Instance::IDENTITY,
            id: 0,
            mask: 0xFF,
            flags: 0,
            geometry: Geometry::Triangles {
                vertices: &behind_square,
                opaque: true,
            },
        });
    }
    // How each lane's title code goes on: its hit taken (the extent the hit's distance at the
    // bottom level's root again), declined (the whole ray still), or a ray beside the square;
    // and which half of the pair the ray crosses.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Lane {
        Takes,
        Declines,
        Beside,
    }
    let kinds = [
        (Lane::Takes, 0u32),
        (Lane::Takes, 1),
        (Lane::Declines, 0),
        (Lane::Beside, 0),
        (Lane::Takes, 0),
        (Lane::Declines, 1),
        (Lane::Beside, 0),
        (Lane::Takes, 1),
    ];
    let lanes: Vec<(Ray, Lane, u32)> = (0..THREADS)
        .map(|t| {
            let (lane, half) = kinds[(t % 8) as usize];
            let z = (t / 8) as f32 / 4.0 - 0.375;
            let y = match lane {
                Lane::Beside => 5.0,
                _ if half == 0 => z + 0.5,
                _ => z - 0.5,
            };
            (Ray::new([0.0, y, z], [1.0, 0.0, 0.0], 1000.0), lane, half)
        })
        .collect();
    // Each round's records: the node and the ray with the round's extent.
    let pointer = |at: u64, kind: u64| (at >> 3) | kind;
    for (t, (ray, lane, _)) in lanes.iter().enumerate() {
        for r in 0..ROUNDS {
            let node = match r {
                // (`Declined`: the title goes back to the top level's root, not into the instance)
                1 if declined => pointer(top + 64, 5),
                0 | 5 => pointer(top + 64, 5),
                1 | 4 => pointer(bottom + 64, 5),
                2 => pointer(leaf_at, 0),
                _ => pointer(leaf_at, 1),
            };
            // (a lane whose title took its hit has the extent the hit's distance from the
            // bottom level's root on)
            let extent = if r >= 4 && *lane == Lane::Takes {
                5.0
            } else {
                ray.extent
            };
            let at = ((r * THREADS + t as u32) * CARD_RECORD / 4) as usize;
            let w = &mut memory[at..at + 12];
            (w[0], w[1]) = (node as u32, (node >> 32) as u32);
            w[2] = f32::to_bits(extent);
            // (`Fault::Transform`: at the leaf's tests the title's ray starts a unit behind)
            let behind = if matches!(fault, Fault::Transform | Fault::TransformFramed) && (r == 2 || r == 3) { 1.0 } else { 0.0 };
            for k in 0..3 {
                w[3 + k] = (ray.origin[k] - if k == 0 { behind } else { 0.0 }).to_bits();
                w[6 + k] = ray.direction[k].to_bits();
                w[9 + k] = ray.inverse[k].to_bits();
            }
        }
    }
    // The slot table: row 0 holds the top level (its header, root and instance) and may be traced.
    let mut table = vec![0u32; (RT_SLOTS * RT_ROW_BYTES / 4) as usize];
    table[..4].copy_from_slice(&[top as u32, (top >> 32) as u32, 320, 1]);
    // The title's own answers, the reference's.
    let title_root: Vec<[u32; 4]> = lanes
        .iter()
        .map(|(ray, _, _)| bvh::intersect(&root, 5, ray, true))
        .collect();
    assert!(
        title_root
            .iter()
            .all(|r| *r == [instance, NONE, NONE, NONE]),
        "every ray enters the root's box"
    );
    for (ray, _, _) in &lanes {
        assert_eq!(
            bvh::intersect(&bottom_root, 5, ray, true),
            [NONE; 4],
            "the bottom level's box is behind the rays"
        );
    }
    let miss = bvh::MISS.map(f32::to_bits);
    // (the declined scenes are of a program that tests the instance's mask byte, which the
    // translator recognises: `v_and_b32 v30, 0x3C000000, v13` after each node test)
    let program = if declined {
        guided_walk_masked(ROUNDS, &[&and_literal(0x3C00_0000, 13)])
    } else {
        guided_walk_program(ROUNDS)
    };
    // (mode, the slot's seal whole, the places asked for)
    let modes: &[(u32, bool, bool)] = match fault {
        Fault::None => &[
            (RAY_QUERY_NATIVE, true, false),
            (RAY_QUERY_NATIVE, false, false),
            (RAY_QUERY_NATIVE_CARD, true, false),
            (RAY_QUERY_NATIVE_CARD, false, false),
            (RAY_QUERY_CHECK_NATIVE, true, false),
            // (the table of places with every node at its own place: nothing moves)
            (RAY_QUERY_CHECK_NATIVE, true, true),
            // (own done answers as plain native where every walk resolves; the two floors answer
            // a miss in every lane)
            (RAY_QUERY_NATIVE | RAY_QUERY_OWN_DONE, true, false),
            (RAY_QUERY_NATIVE | RAY_QUERY_FLOOR_TRACE, true, false),
            (RAY_QUERY_NATIVE | RAY_QUERY_FLOOR_MISS, true, false),
            // (and where the seal says no, the title's own walk, floor or not)
            (RAY_QUERY_NATIVE | RAY_QUERY_FLOOR_TRACE, false, false),
            (RAY_QUERY_NATIVE | RAY_QUERY_FLOOR_MISS, false, false),
        ],
        // (plain native and native-card with the places: the card hands node 1's pointer and
        // answers as the scene without a fault does)
        Fault::Order | Fault::HighHalf => &[
            (RAY_QUERY_CHECK_NATIVE, true, false),
            (RAY_QUERY_CHECK_NATIVE, true, true),
            (RAY_QUERY_NATIVE, true, true),
            (RAY_QUERY_NATIVE_CARD, true, true),
        ],
        // (the table of places made, and holding nothing useful for the instance)
        // (plain native hands the walk to the title's own test where the resolve fails, and own
        // done ends it)
        Fault::PlaceEmpty => &[
            (RAY_QUERY_CHECK_NATIVE, true, true),
            (RAY_QUERY_NATIVE, true, true),
            (RAY_QUERY_NATIVE | RAY_QUERY_OWN_DONE, true, true),
        ],
        Fault::PlaceEmptyPast | Fault::PlaceConflict | Fault::Offered => &[(RAY_QUERY_CHECK_NATIVE, true, true)],
        _ => &[(RAY_QUERY_CHECK_NATIVE, true, false)],
    };
    for &(mode, whole, places) in modes {
        // (check native: the title's own walk runs on once the card has no more candidates, and
        // the walks count into the one root UAV)
        let checking = mode == RAY_QUERY_CHECK_NATIVE;
        // (with the places, the faults of the instance nodes' order and naming are healed: the
        // walk is driven and answered as the scene without a fault is)
        let healed = places && matches!(fault, Fault::Order | Fault::HighHalf | Fault::Offered);
        let clean = matches!(
            fault,
            Fault::None | Fault::Id | Fault::Static | Fault::SecondNoEntry | Fault::Missed | Fault::Flipped
        ) || healed;
        // (the title's instance node the card hands over: place 1 for `Fault::Order`'s table)
        let given = if healed && matches!(fault, Fault::Order | Fault::Offered) {
            bvh::instance_child(ELEMENTS, 1).expect("a pointer")
        } else {
            instance
        };
        TEST_SEAL_AT.set(Some(SEAL_AT));
        TEST_PLACES_AT.set(Some(PLACES_AT));
        let shader = card_shader(
            &program,
            mode | if places { RAY_QUERY_PLACES } else { 0 } | if declined { RAY_QUERY_MASKED } else { 0 },
        );
        TEST_SEAL_AT.set(None);
        TEST_PLACES_AT.set(None);
        assert_eq!(shader.root_srvs, vec![super::SLOT_RT_TABLE], "mode {mode}");
        assert_eq!(
            shader.root_uavs == vec![super::SLOT_RT_COUNTS],
            checking,
            "mode {mode}"
        );
        // Heap: title memory, the answers, slot 0's structure (where the slots' views begin), the
        // other slots' views (never traced: their rows are zeros), the leaves' view holding the
        // table of leaves and, at `SEAL_AT`, the seal's slot word: whole, the row's start, a frame.
        const STRUCTURE: u32 = 2;
        let filler = [0u32; 4];
        let mut leaves = vec![0u32; (PLACES_AT / 4) as usize + 2];
        let entry = match fault {
            Fault::NoEntry | Fault::StaticNoEntry => NONE,
            Fault::Header => 0,
            _ => leaf,
        };
        // (the table's header: one geometry, its primitives' range from 0 to 2, or to 0)
        let prefix_end = if fault == Fault::Outside { 0 } else { 2 };
        leaves[..5].copy_from_slice(&[1, 0, prefix_end, entry, entry]);
        // (`Fault::SecondNoEntry`: the table holds a third primitive, which has no entry)
        if fault == Fault::SecondNoEntry {
            leaves[..6].copy_from_slice(&[1, 0, 3, entry, entry, NONE]);
        }
        if whole {
            let at = (SEAL_AT / 4) as usize;
            leaves[at..at + 4].copy_from_slice(&[1, top as u32, (top >> 32) as u32, 7]);
        }
        // (slot 0's table of places: where the node of each instance is, by the instance)
        let table_of_places: &[u32] = match fault {
            Fault::Order | Fault::Offered => &[1, 0],
            Fault::PlaceEmpty | Fault::PlaceEmptyPast => &[NONE],
            Fault::PlaceConflict => &[u32::MAX - 1],
            _ => &[0],
        };
        let at = (PLACES_AT / 4) as usize;
        leaves[at..at + table_of_places.len()].copy_from_slice(table_of_places);
        let mut views = vec![
            View::Buffer {
                data: &memory,
                stride: Stride::Raw,
            },
            View::RawUav(4 * THREADS * ROUNDS),
            View::Structure(&instances),
        ];
        views.extend((1..RT_LEAF_VIEW).map(|_| View::Buffer {
            data: &filler,
            stride: Stride::Raw,
        }));
        views.push(View::TypedUav {
            data: &leaves,
            format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
            elem_bytes: 4,
        });
        assert_eq!(views.len() as u32, STRUCTURE + RT_LEAF_VIEW + 1);
        let mut constants = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            if u.root == RootType::Other(USER_RT_VIEWS) {
                constants[u.index as usize] = STRUCTURE;
            }
        }
        let (root_signature, pso) = host
            .compute_pipeline(&shader)
            .unwrap_or_else(|e| panic!("mode {mode}: {e}"));
        let out = host
            .dispatch(
                &root_signature,
                &pso,
                &Dispatch {
                    roots: {
                        // (root parameters by slot, then kind: the table's SRV, then the counts' UAV)
                        let mut roots = vec![
                            (0, Root::Constants(constants)),
                            (
                                1,
                                Root::View {
                                    srv: true,
                                    data: table.clone(),
                                },
                            ),
                        ];
                        if checking {
                            roots.push((2, Root::Uav(vec![0; (super::RT_COUNTS * 2) as usize])));
                        }
                        roots
                    },
                    views: &views,
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("mode {mode}: dispatch failed: {e}"));
        // (a scene with a fault the card cannot resolve is the title's own walk in every lane,
        // every round; the shifted square's answers differ by the distance moved: only its
        // counts are read)
        for (t, (ray, lane, half)) in lanes.iter().enumerate() {
            if matches!(fault, Fault::Shifted | Fault::Transform | Fault::TransformFramed | Fault::StaticShifted) || declined {
                break;
            }
            let own_walk = !clean;
            let own = |kind| bvh::intersect(&pair, kind, ray, true);
            // (a floor, or own done where the resolve fails, ends the walk of a whole slot: four NONE
            // at each box test and a miss at each triangle test, as a lane beside the square gets)
            let floor = mode & (RAY_QUERY_OWN_DONE | RAY_QUERY_FLOOR_TRACE | RAY_QUERY_FLOOR_MISS);
            let floored = whole && (floor & (RAY_QUERY_FLOOR_TRACE | RAY_QUERY_FLOOR_MISS) != 0 || (floor == RAY_QUERY_OWN_DONE && own_walk));
            let want: [[u32; 4]; ROUNDS as usize] = if floored {
                [[NONE; 4], [NONE; 4], miss, miss, [NONE; 4], [NONE; 4]]
            } else if !whole || (own_walk && (checking || *lane != Lane::Beside)) {
                // The seal says no, or the card could not resolve the walk: every round is the
                // title's own box or triangle test.
                [
                    title_root[t],
                    [NONE; 4],
                    own(0),
                    own(1),
                    [NONE; 4],
                    title_root[t],
                ]
            } else if *lane == Lane::Beside && checking {
                // The card's trace found nothing, so the title's own walk is what runs: its own
                // box and triangle tests, from the first.
                [
                    title_root[t],
                    [NONE; 4],
                    own(0),
                    own(1),
                    [NONE; 4],
                    title_root[t],
                ]
            } else if *lane == Lane::Beside {
                // The card's trace found nothing: no child at once, then nothing and misses.
                [[NONE; 4], [NONE; 4], miss, miss, [NONE; 4], [NONE; 4]]
            } else {
                // The instance and the root pointer, the leaf and the bottom level's root pointer,
                // the half the card presented (the title's test of it, or the card's), the other
                // half a miss, then nothing twice: the card has no more candidates.
                let handed = |kind: u32| if kind == *half { own(kind) } else { miss };
                // (`Offered`: a lane that declined its leaf is offered the second instance at the
                // top level's root, instead of going on with its own walk)
                let last = if fault == Fault::Offered && *lane == Lane::Declines {
                    [instance, ROOT_POINTER, NONE, NONE]
                } else if checking {
                    title_root[t]
                } else {
                    [NONE; 4]
                };
                [
                    [given, ROOT_POINTER, NONE, NONE],
                    [leaf, (bottom_pointer(ROOT_POINTER)), NONE, NONE],
                    handed(0),
                    handed(1),
                    [NONE; 4],
                    // (check native: back at the top level's root with the card done, the
                    // title's own walk goes on)
                    last,
                ]
            };
            for (r, want) in want.iter().enumerate() {
                let at = (r * THREADS as usize + t) * 4;
                let got = &out[0][at..at + 4];
                // `native-card` answers the handed half from the card: (s*t, s, s*u, s*v), s plus
                // or minus 1.0 as the face is (the title's denominator is positive for a front
                // face), so its distance and barycentrics over s are the title's, within the
                // guided walk's slack.
                if mode == RAY_QUERY_NATIVE_CARD
                    && whole
                    && (r == 2 || r == 3)
                    && *lane != Lane::Beside
                    && (r - 2) as u32 == *half
                {
                    let [num, den, i, j] = want.map(f32::from_bits);
                    let card = [got[0], got[1], got[2], got[3]].map(f32::from_bits);
                    let face = if den > 0.0 { 1.0f32 } else { -1.0 };
                    assert_eq!(
                        card[1], face,
                        "lane {t}, round {r}: the face as the title's winding says ({den})"
                    );
                    assert!(
                        !bvh::hit_t_off(num / den, card[0] / card[1]),
                        "lane {t}: the distance {} against {}",
                        card[0] / card[1],
                        num / den
                    );
                    assert!(
                        !bvh::uv_off(i / den, j / den, card[2] / card[1], card[3] / card[1]),
                        "lane {t}: the barycentrics"
                    );
                    continue;
                }
                assert_eq!(
                    got, want,
                    "mode {mode}, whole {whole}, lane {t} ({lane:?}, half {half}), round {r}: {ray:?}"
                );
            }
        }
        // Check native's counts, each two dwords, the low first: every lane traced once; the
        // lanes whose title took their hit told the card at the bottom level's root the second
        // time; the crossing lanes entered and were handed their leaf, and tested five times
        // after the first (the bottom level's root, the leaf's two halves, the bottom level's
        // root, the top level's), the leaf's triangle once, the same as the card's; none left
        // the driven walk, none lost a hit, none was unsealed. With a fault: the crossing lanes
        // leave at their first step under the one cause (and cost no round), or have no
        // candidate and lose the title's hit on a miss, or find the card's triangle off by
        // distance.
        if checking {
            use super::rt_count;
            let count = |n: u32| {
                u64::from(out[2][2 * n as usize]) | u64::from(out[2][2 * n as usize + 1]) << 32
            };
            let lanes_of = |k: Lane| lanes.iter().filter(|(_, lane, _)| *lane == k).count() as u64;
            let crossing = lanes_of(Lane::Takes) + lanes_of(Lane::Declines);
            // (the lanes the card hands their leaf, and the lanes that left at the first step)
            let handed = if matches!(
                fault,
                Fault::None
                    | Fault::Shifted
                    | Fault::Transform
                    | Fault::TransformFramed
                    | Fault::Id
                    | Fault::Static
                    | Fault::SecondNoEntry
                    | Fault::Missed
                    | Fault::Flipped
                    | Fault::StaticShifted
            ) || healed
            {
                crossing
            } else {
                0
            };
            // (the title's test of the presented triangle is off by distance; the rays alike or not)
            let t_off = matches!(fault, Fault::Shifted | Fault::Transform | Fault::TransformFramed | Fault::StaticShifted | Fault::Missed);
            // (a second instance that does not resolve, after the first was driven)
            // (only the lanes that decline their hit: a lane that commits shortens the card's ray to
            // the first instance's distance, which culls the one behind it)
            let later = fault == Fault::SecondNoEntry;
            let cause = match fault {
                Fault::Order if !places => Some(rt_count::OWN_NAMED_OTHER),
                Fault::HighHalf if !places => Some(rt_count::OWN_NAMED_LOW),
                Fault::NoEntry | Fault::StaticNoEntry => Some(rt_count::OWN_NO_ENTRY),
                Fault::PlaceEmpty | Fault::PlaceEmptyPast => Some(rt_count::OWN_PLACE_EMPTY),
                Fault::PlaceConflict => Some(rt_count::OWN_PLACE_CONFLICT),
                Fault::Header | Fault::OtherBottom => Some(rt_count::OWN_NOT_ELEMENT),
                Fault::Primitive => Some(rt_count::OWN_OTHER_LEAF),
                Fault::Outside => Some(rt_count::OWN_ENTRY_OUT),
                _ => None,
            };
            let later_lanes = if later { lanes_of(Lane::Declines) } else { 0 };
            let left = if cause.is_some() { crossing } else { later_lanes };
            // (the walks that lose a hit; in `MovedWide` every lane does, and each loses two tests)
            let on_miss = match fault {
                Fault::Moved => crossing,
                Fault::MovedWide => u64::from(THREADS),
                _ => 0,
            };
            let on_miss_tests = if fault == Fault::MovedWide { 2 * on_miss } else { on_miss };
            // (a declined instance is met again by the title's own walk after the card's end: the
            // one hit each crossing lane has is lost, in a walk that had a candidate)
            let declined_lanes = if declined { crossing } else { 0 };
            let (lost, lost_tests) = (on_miss + declined_lanes, on_miss_tests + declined_lanes);
            let mut want = vec![
                (rt_count::NATIVE, u64::from(THREADS)),
                (rt_count::COMMITS, if handed > 0 { lanes_of(Lane::Takes) } else { 0 }),
                (rt_count::NAT_OWN, left),
                (rt_count::MASK_WRONG, 0),
                // (a declined instance costs the one round it was declined in)
                (rt_count::ROUNDS, 5 * handed - later_lanes + declined_lanes),
                (rt_count::NOT_WHOLE, 0),
                (rt_count::NATIVE_LOST, lost_tests),
                (rt_count::LOST_ON_MISS, on_miss_tests),
                (rt_count::UNASSISTED, 0),
                (rt_count::ENTERED, handed),
                (rt_count::LEAF_GIVEN, handed),
                (rt_count::DECLINED_INSTANCE, declined_lanes),
                (rt_count::LEAF_TESTED, handed),
                (rt_count::T_OFF, if t_off { handed } else { 0 }),
                // (the lanes whose title commits at the bottom level's root after the card's end: the
                // records' extent shortens on the own walk the card's miss left)
                (rt_count::LATE_COMMIT, if matches!(fault, Fault::Moved | Fault::MovedWide) || declined { lanes_of(Lane::Takes) } else { 0 }),
                (rt_count::NATIVE_LOST_WALKS, lost),
                (rt_count::LOST_ON_MISS_WALKS, on_miss),
                // (the empty place of an instance past the header's count of none)
                (rt_count::PLACE_EMPTY_PAST, if fault == Fault::PlaceEmptyPast { crossing } else { 0 }),
                (rt_count::LEAF_TESTED_STATIC, if static_mark { handed } else { 0 }),
                (rt_count::T_OFF_STATIC, if fault == Fault::StaticShifted { handed } else { 0 }),
                // (the title's test of the presented triangle a miss)
                (rt_count::T_MISS, if fault == Fault::Missed { handed } else { 0 }),
                (rt_count::RAY_OFF, if fault == Fault::Transform { handed } else { 0 }),
                // (a framed bottom level's rays are never compared: its t off is not counted as with the rays alike)
                (rt_count::T_OFF_RAY_SAME, if matches!(fault, Fault::Shifted | Fault::StaticShifted | Fault::Missed) { handed } else { 0 }),
                (rt_count::FACING_ONLY, if fault == Fault::Flipped { handed } else { 0 }),
                // (`Offered`: the second instance's node alone holds another id, and it is offered
                // where a lane declined its leaf, at the top level's root a round after the step
                // that found it)
                (
                    rt_count::ID_OFF,
                    match fault {
                        Fault::Id => crossing,
                        Fault::Offered => lanes_of(Lane::Declines),
                        _ => 0,
                    },
                ),
                (rt_count::OWN_NO_ENTRY_STATIC, if fault == Fault::StaticNoEntry { crossing } else { 0 }),
                // (only with the mask recognised, and only the instance whose byte the mask hides)
                (rt_count::DECLINED_HIDDEN, if fault == Fault::DeclinedHidden { crossing } else { 0 }),
                // (the instances found at a place other than their own index)
                (
                    rt_count::PLACE_MOVED,
                    match fault {
                        Fault::Order if healed => handed,
                        // (the first instance at its step, the second at the quiet root)
                        Fault::Offered => handed + lanes_of(Lane::Declines),
                        _ => 0,
                    },
                ),
                // (a title's test that missed has no barycentrics and no face to agree with the card's; a square wound
                // the other way names its vertices in another order, which swaps its barycentrics)
                (rt_count::UV_OFF, if matches!(fault, Fault::Missed | Fault::Flipped) { handed } else { 0 }),
                (rt_count::FACING_OFF, if matches!(fault, Fault::Flipped | Fault::Missed) { handed } else { 0 }),
            ];
            // (every cause, each in the one fault that has it)
            for n in (rt_count::OWN_STRAY..=rt_count::OWN_OTHER_LEAF)
                .chain(rt_count::OWN_NAMED_LOW..=rt_count::OWN_NAMED_NONE)
                .chain(rt_count::OWN_PLACE_EMPTY..=rt_count::OWN_PLACE_CONFLICT)
            {
                let this = if n == rt_count::OWN_LATER { later } else { cause == Some(n) };
                want.push((n, if this { if later { later_lanes } else { crossing } } else { 0 }));
            }
            // (the later steps' causes: the second instance's entry is none, the eleventh)
            for k in 0..13 {
                want.push((rt_count::OWN_LATER_BY + k, if later && k == 10 { later_lanes } else { 0 }));
            }
            let got: Vec<(u32, u64)> = want.iter().map(|&(n, _)| (n, count(n))).collect();
            assert_eq!(got, want, "fault {fault:?}: check native's counts by rt_count");
        }
    }

    /// The bottom level's root pointer as the title pushes it: the instance node's dword 14
    /// (kind 5 at byte 64), masked to the pointer's bits.
    fn bottom_pointer(word: u32) -> u32 {
        word & crate::bvh::INSTANCE_ROOT_BITS
    }
}
