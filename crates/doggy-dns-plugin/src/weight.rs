//! Weighted record selection and the process-wide random stream.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Selects one index from `weights` using `roll` as the random draw.
/// Weight 0 never wins; `None` means every weight is zero.
pub(crate) fn pick_index(weights: &[u32], roll: u64) -> Option<usize> {
    let total: u64 = weights.iter().map(|&weight| u64::from(weight)).sum();
    if total == 0 {
        return None;
    }
    let mut remaining = roll % total;
    for (index, &weight) in weights.iter().enumerate() {
        let weight = u64::from(weight);
        if remaining < weight {
            return Some(index);
        }
        remaining -= weight;
    }
    None
}

pub(crate) fn pick_weighted(weights: &[u32]) -> Option<usize> {
    pick_index(weights, next_roll())
}

/// A process-wide SplitMix64 stream seeded from the clock and process id.
fn next_roll() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = *SEED.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos() as u64);
        nanos ^ (u64::from(std::process::id()) << 32)
    });
    let step = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    splitmix64(seed.wrapping_add(step))
}

fn splitmix64(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[cfg(test)]
mod tests {
    use super::pick_index;

    #[test]
    fn boundaries_follow_cumulative_weights() {
        let weights = [2, 0, 3, 1];
        let picks: Vec<_> = (0..6).map(|roll| pick_index(&weights, roll)).collect();
        assert_eq!(
            picks,
            vec![Some(0), Some(0), Some(2), Some(2), Some(2), Some(3)]
        );
        assert_eq!(pick_index(&weights, 6), Some(0));
    }

    #[test]
    fn zero_weights_never_win_and_all_zero_is_none() {
        assert_eq!(pick_index(&[0, 5, 0, 5], 4), Some(1));
        assert_eq!(pick_index(&[0, 5, 0, 5], 5), Some(3));
        assert_eq!(pick_index(&[0, 0, 0], 7), None);
        assert_eq!(pick_index(&[], 0), None);
    }
}
