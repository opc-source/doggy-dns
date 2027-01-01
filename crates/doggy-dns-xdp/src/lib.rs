#[cfg(target_os = "linux")]
pub mod acl;
pub mod cache;
pub mod interface;
pub mod kernel_log;
#[cfg(target_os = "linux")]
mod kernel_maps;
pub mod middleware;
pub mod pin;
#[cfg(target_os = "linux")]
pub mod program;
#[cfg(target_os = "linux")]
pub mod rrl;
pub mod stats;
pub mod types;
#[cfg(any(target_os = "linux", test))]
mod view_rules;
#[cfg(target_os = "linux")]
mod views;

/// Total rows the kernel RRL bucket table may hold across all CPUs. Keeps a
/// large `max_table_size` on a many-CPU host from inflating map memory and
/// memlock (262,144 rows at 184 bytes is about 48 MB).
pub const RRL_BUCKET_TOTAL_MAX_ENTRIES: usize = 262_144;

/// Per-CPU capacity for the kernel RRL bucket table: the configured userspace
/// table size divided across the CPUs, capped by the ELF's per-CPU default and
/// by the total-row budget so map memory stays bounded regardless of CPU count.
pub fn rrl_bucket_entries(max_table_size: usize, cpus: usize) -> u32 {
    let cpus = cpus.max(1);
    let cap = doggy_dns_xdp_abi::RRL_BUCKET_MAX_ENTRIES as usize;
    let total_cap = (RRL_BUCKET_TOTAL_MAX_ENTRIES / cpus).max(1);
    max_table_size
        .div_ceil(cpus)
        .min(cap)
        .min(total_cap)
        .clamp(1, cap) as u32
}

#[cfg(target_os = "linux")]
pub use acl::XdpAcl;
#[cfg(target_os = "linux")]
pub use middleware::XdpCacheMiddleware;
#[cfg(target_os = "linux")]
pub use program::{XdpManager, XdpRuntimeConfigMap};
#[cfg(target_os = "linux")]
pub use rrl::XdpRrl;
#[cfg(target_os = "linux")]
pub use views::XdpViews;

// Component benchmarks in this crate are re-measured against main
// on every PR by the xdp-component-bench job in .github/workflows/xdp-ci.yml.

#[cfg(test)]
mod tests {
    use super::rrl_bucket_entries;

    #[test]
    fn rrl_bucket_entries_splits_the_configured_table_across_cpus() {
        assert_eq!(rrl_bucket_entries(200_000, 8), 16_384);
        assert_eq!(rrl_bucket_entries(200_000, 64), 3_125);
        assert_eq!(rrl_bucket_entries(200_000, 0), 16_384);
        assert_eq!(rrl_bucket_entries(1, 64), 1);
        assert_eq!(rrl_bucket_entries(usize::MAX, 1), 16_384);
        assert_eq!(rrl_bucket_entries(1_000_000, 64), 4_096);
        assert_eq!(rrl_bucket_entries(1_000_000, 4), 16_384);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod aya_layout_tests {
    use aya::maps::lpm_trie::Key;

    /// `cache/lookup.rs` writes the address at byte offset 4 of aya's private
    /// `Key` layout. Pin that layout so an aya upgrade fails here instead of
    /// silently looking up the wrong view address.
    #[test]
    fn lpm_key_data_starts_at_offset_four() {
        let key = Key::new(7, [1u8, 2, 3, 4]);
        let bytes = unsafe {
            core::slice::from_raw_parts(&key as *const _ as *const u8, core::mem::size_of_val(&key))
        };
        let prefix = bytes[0..4].try_into().expect("four prefix bytes");
        assert_eq!(u32::from_ne_bytes(prefix), 7);
        assert_eq!(&bytes[4..], &[1, 2, 3, 4]);
        let key6 = Key::new(128, [9u8; 16]);
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &key6 as *const _ as *const u8,
                core::mem::size_of_val(&key6),
            )
        };
        let prefix = bytes[0..4].try_into().expect("four prefix bytes");
        assert_eq!(u32::from_ne_bytes(prefix), 128);
        assert_eq!(&bytes[4..20], &[9u8; 16]);
    }
}
