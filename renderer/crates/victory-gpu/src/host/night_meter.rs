//! Submission-thread diagnostic for title buffer refreshes. Only interval metadata is
//! read on the CPU. No title data is staged, no extra bytes cross PCIe and nobody
//! consumes a new resource. Texture inputs and actual shader memory accesses are outside this count.
use super::{HostList, sets};
use std::sync::{Mutex, OnceLock};

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_NIGHT_METER").as_deref() == Ok("1"))
}

// Merge overlapping intervals in place, retaining their union for the cross-batch count.
fn merge(ranges: &mut Vec<(usize, usize)>) -> u64 {
    ranges.sort_unstable();
    let mut n = 0;
    for i in 0..ranges.len() {
        let (lo, hi) = ranges[i];
        if hi <= lo { continue; }
        if n > 0 && lo <= ranges[n-1].1 {
            ranges[n-1].1 = ranges[n-1].1.max(hi);
        } else {
            ranges[n] = (lo, hi);
            n += 1;
        }
    }
    ranges.truncate(n);
    ranges.iter().map(|&(lo, hi)| (hi-lo) as u64).sum()
}

#[derive(Default)]
struct Sample {
    frame: Option<u64>,
    batches: usize,
    batch_bytes: u64,
    all: Vec<(usize, usize)>,
    card_backed: Vec<(usize, usize)>,
}

pub(super) fn submission(runs: &[&HostList]) {
    if !enabled() { return; }
    let frame = crate::queue::presented();
    if !frame.is_multiple_of(32) { return; }
    static SAMPLE: OnceLock<Mutex<Sample>> = OnceLock::new();
    let mut sample = SAMPLE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if sample.frame != Some(frame) {
        if let Some(previous) = sample.frame {
            let unique = merge(&mut sample.all);
            let card = merge(&mut sample.card_backed);
            tracing::info!(frame=previous, batches=sample.batches, batch_bytes=sample.batch_bytes,
                unique_bytes=unique, card_backed_bytes=card, "sampled buffer refresh footprint");
        }
        sample.all.clear();
        sample.card_backed.clear();
        sample.batches = 0;
        sample.batch_bytes = 0;
        sample.frame = Some(frame);
    }
    let mut ranges = Vec::new();
    let mut backed = Vec::new();
    let mut once = sets::Once::default();
    for list in runs {
        for step in &list.deferred().copies {
            for (shadow, at, len) in sets::refreshes(step, &mut once) {
                let range = (at, at.saturating_add(len));
                ranges.push(range);
                if shadow.carded() { backed.push(range); }
            }
        }
    }
    sample.batches += 1;
    sample.batch_bytes += merge(&mut ranges);
    merge(&mut backed);
    sample.all.extend(ranges);
    sample.card_backed.extend(backed);
}

#[cfg(test)]
mod tests {
    #[test]
    fn counts_overlap_across_batches_and_preserves_gaps() {
        let mut ranges = vec![(20,30),(2,7),(5,10),(10,11),(20,30),(0,0)];
        assert_eq!(super::merge(&mut ranges),19);
        assert_eq!(ranges, [(2,11),(20,30)]);
    }
}
