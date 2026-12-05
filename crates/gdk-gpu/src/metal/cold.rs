//! `MACBOX_METAL_COLD_EVICT`: read-mark driven eviction of textures held by
//! live descriptor-heap slots.
//!
//! A bindless heap keeps `live_slots` above zero for every slot the title
//! ever bound, so the LRU pass in `metal::texture` (which reclaims only
//! `live_slots == 0`) never frees them: a title that streams a whole world
//! through one heap holds every made texture forever. This pass gives up
//! the textures of slots no shader has read for two five-second windows,
//! nulling the slots the way a dead wrap does (`forget_uses`); a later
//! read of a nulled slot marks it, the mark rebuilds the slot
//! (`MetalHeap::mirror`), remaking and re-uploading the texture.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Read marks are kept for this long before they count as cold (a slot read
/// in the window before or the current one stays warm).
const WINDOW: Duration = Duration::from_secs(30);
/// How many evicted slots a frame rebuilds at most, so a burst of reads
/// after a scene change remakes textures a few at a time.
const REBUILDS_PER_FRAME: usize = 64;

/// One evicted slot: the heap's registered pointer, the slot, and the
/// title-memory layout of the heap (start and per-slot step) so a read can
/// rebuild it without another registry lookup.
type Evicted = (usize, u32, u64, u64);

pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("MACBOX_METAL_COLD_EVICT").is_some_and(|v| v != "0"))
}

struct Cold {
    /// Slots read in the current window (sorted, deduped).
    now: Vec<u32>,
    /// Slots read in the window before (sorted, deduped).
    prev: Vec<u32>,
    /// When the current window began.
    flipped: Instant,
    /// Slots whose texture we gave up, waiting for a read.
    evicted: Vec<Evicted>,
    /// Evicted slots whose read arrived: rebuilt a few per frame.
    pending: VecDeque<Evicted>,
    /// Counters for the log.
    evicted_n: u64,
    rebuilt_n: u64,
}

static COLD: Mutex<Option<Cold>> = Mutex::new(None);

/// Remembers this frame's reads; hands back evicted slots to rebuild now
/// (rate-limited). `reads` is `shadow::take_reads` between submissions.
pub(crate) fn on_reads(reads: Vec<u32>) -> Vec<Evicted> {
    let mut g = COLD.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = g.as_mut() else {
        return Vec::new();
    };
    let now = Instant::now();
    if c.flipped.elapsed() >= WINDOW {
        c.flipped = now;
        c.prev = std::mem::take(&mut c.now);
    }
    if !reads.is_empty() {
        let mut sorted = reads.clone();
        sorted.sort_unstable();
        sorted.dedup();
        c.now.extend_from_slice(&sorted);
        c.now.sort_unstable();
        c.now.dedup();
        // A read of an evicted slot asks for its rebuild.
        let mut i = 0;
        while i < c.evicted.len() {
            if sorted.binary_search(&c.evicted[i].1).is_ok() {
                let rec = c.evicted.swap_remove(i);
                c.pending.push_back(rec);
            } else {
                i += 1;
            }
        }
    }
    let out: Vec<Evicted> = c.pending.drain(..REBUILDS_PER_FRAME.min(c.pending.len())).collect();
    c.rebuilt_n += out.len() as u64;
    out
}

/// Whether slot `slot` was read in neither window: cold.
pub(crate) fn is_cold(slot: u32) -> bool {
    let g = COLD.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = g.as_ref() else {
        return false;
    };
    c.now.binary_search(&slot).is_err() && c.prev.binary_search(&slot).is_err()
}

/// Records that slot `slot` of the heap at `at` (title layout `start`,
/// `step`) had its texture given up.
pub(crate) fn note_evicted(at: usize, slot: u32, start: u64, step: u64) {
    let mut g = COLD.lock().unwrap_or_else(|e| e.into_inner());
    let c = g.get_or_insert_with(|| Cold {
        now: Vec::new(),
        prev: Vec::new(),
        flipped: Instant::now(),
        evicted: Vec::new(),
        pending: VecDeque::new(),
        evicted_n: 0,
        rebuilt_n: 0,
    });
    c.evicted.push((at, slot, start, step));
    c.evicted_n += 1;
}

/// Counters for the memory breakdown: `(gave up, rebuilt, waiting for a
/// read, pending rebuilds)`.
pub(crate) fn stats() -> (u64, u64, usize, usize) {
    let g = COLD.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = g.as_ref() else {
        return (0, 0, 0, 0);
    };
    (c.evicted_n, c.rebuilt_n, c.evicted.len(), c.pending.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cold(mut f: impl FnMut(&mut Cold)) {
        let mut g = COLD.lock().unwrap();
        *g = Some(Cold {
            now: Vec::new(),
            prev: Vec::new(),
            flipped: Instant::now(),
            evicted: Vec::new(),
            pending: VecDeque::new(),
            evicted_n: 0,
            rebuilt_n: 0,
        });
        f(g.as_mut().unwrap());
    }

    #[test]
    fn a_slot_is_cold_only_when_read_in_neither_window() {
        cold(|c| {
            c.now = vec![2, 4];
            c.prev = vec![8];
            assert!(!is_cold(2));
            assert!(!is_cold(4));
            assert!(!is_cold(8));
            assert!(is_cold(5));
            assert!(is_cold(0));
        });
    }

    #[test]
    fn a_read_of_an_evicted_slot_rebuilds_it_lazily() {
        cold(|c| {
            c.evicted = vec![(0x10, 3, 0, 32), (0x10, 9, 0, 32)];
        });
        let out = on_reads(vec![9]);
        assert_eq!(out, vec![(0x10, 9, 0, 32)]);
        let (gave, rebuilt, waiting, pending) = stats();
        assert_eq!((gave, rebuilt), (0, 1));
        assert_eq!(waiting, 1); // slot 3 still waits
        assert_eq!(pending, 0);  // it was drained into `out`
        assert!(!is_cold(9));
    }

    #[test]
    fn windows_flip_on_time_and_take_the_reads_with_them() {
        cold(|c| {
            c.flipped = Instant::now() - WINDOW; // due to flip
        });
        on_reads(vec![7]);
        // 7 was read now; the (empty) prior set moved to prev.
        assert!(!is_cold(7));
        assert!(is_cold(5));
        let g = COLD.lock().unwrap();
        let c = g.as_ref().unwrap();
        assert_eq!(c.now, vec![7]);
        assert_eq!(c.prev, Vec::<u32>::new());
    }
}
