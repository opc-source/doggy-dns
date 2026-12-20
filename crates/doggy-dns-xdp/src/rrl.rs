//! Kernel RRL maps: the userspace policy compiled into a config entry and two
//! exempt-prefix tries.

use crate::kernel_maps::{clear_lpm, take};
use anyhow::{Context as _, Result};
use aya::maps::lpm_trie::{Key, LpmTrie};
use aya::maps::{Array, MapData, PerCpuHashMap};
use doggy_dns_basic::acl::Cidr;
use doggy_dns_basic::rrl::CompiledRrl;
use doggy_dns_xdp_abi::{RRL_ROW_LEN, RrlKey, RrlRuntimeConfig};
use std::net::IpAddr;

/// Handles to the kernel RRL maps. [`Self::apply`] replaces the whole policy.
pub struct XdpRrl {
    config: Array<MapData, RrlRuntimeConfig>,
    exempt_v4: LpmTrie<MapData, [u8; 4], u8>,
    exempt_v6: LpmTrie<MapData, [u8; 16], u8>,
    /// The non-evicting bucket table. Holding a handle lets a budget reset
    /// drop its rows, so a table filled at capacity returns to service.
    buckets: PerCpuHashMap<MapData, RrlKey, [u8; RRL_ROW_LEN]>,
    /// Per-CPU bucket tables split each configured rate. The aggregate rate is
    /// approximate but bounded; the loader sizes the map from
    /// `rrl.max_table_size`, capped per CPU and by a total-row budget.
    cpus: u64,
    installed: RrlRuntimeConfig,
}

impl XdpRrl {
    pub fn from_ebpf(ebpf: &mut aya::Ebpf) -> Result<Self> {
        let cpus = cpu_count();
        Ok(Self {
            config: Array::try_from(take(ebpf, "RRL_CONFIG")?)
                .context("RRL_CONFIG has an unexpected value type")?,
            exempt_v4: LpmTrie::try_from(take(ebpf, "RRL_EXEMPT_V4")?)
                .context("RRL_EXEMPT_V4 has an unexpected key or value type")?,
            exempt_v6: LpmTrie::try_from(take(ebpf, "RRL_EXEMPT_V6")?)
                .context("RRL_EXEMPT_V6 has an unexpected key or value type")?,
            buckets: PerCpuHashMap::try_from(take(ebpf, "RRL_BUCKETS")?)
                .context("RRL_BUCKETS has an unexpected key or value type")?,
            cpus,
            installed: Self::disabled(),
        })
    }

    /// Route to userspace until both exemption tries and all rates are installed.
    pub fn apply(&mut self, compiled: &CompiledRrl) -> Result<(), String> {
        self.write_config(&RrlRuntimeConfig {
            enabled: doggy_dns_xdp_abi::RRL_BYPASS,
            ..Self::disabled()
        })?;

        clear_lpm(&mut self.exempt_v4, "RRL exempt v4")?;
        clear_lpm(&mut self.exempt_v6, "RRL exempt v6")?;
        for rule in compiled.exempt() {
            self.insert_exempt(rule)?;
        }

        let config = compiled.config();
        let mut next = RrlRuntimeConfig {
            positive_milli_per_second: milli_per_second(config.positive_per_second, self.cpus),
            nodata_milli_per_second: milli_per_second(config.nodata_per_second, self.cpus),
            nxdomain_milli_per_second: milli_per_second(config.nxdomain_per_second, self.cpus),
            referral_milli_per_second: milli_per_second(config.referral_per_second, self.cpus),
            errors_milli_per_second: milli_per_second(config.errors_per_second, self.cpus),
            response_interval_ns: match milli_per_second(config.all_per_second, self.cpus) {
                0 => 0,
                rate => 1_000_000_000_000u64.div_ceil(rate),
            },
            bytes_per_second: u64::from(config.bytes_per_second).div_ceil(self.cpus),
            window_secs: config.window_secs,
            slip: config.slip,
            enabled: u8::from(config.enabled),
            log_only: u8::from(config.log_only),
            ipv4_prefix_len: config.ipv4_prefix_len,
            ipv6_prefix_len: config.ipv6_prefix_len,
            has_exemptions: u16::from(!compiled.exempt().is_empty()),
            unlimited_categories: 0,
            response_epoch: self.installed.response_epoch,
            byte_epoch: self.installed.byte_epoch,
        };
        next.unlimited_categories = next.unlimited_category_mask();
        // Compare with the last successful install, never the temporary bypass.
        let reset = next.enabled != self.installed.enabled
            || next.window_secs != self.installed.window_secs;
        if reset || next.response_interval_ns != self.installed.response_interval_ns {
            next.response_epoch = next.response_epoch.wrapping_add(1);
        }
        if reset || next.bytes_per_second != self.installed.bytes_per_second {
            next.byte_epoch = next.byte_epoch.wrapping_add(1);
        }
        // A re-enable or window change already resets both budgets, so drop
        // the rows too: a table that filled at capacity reclaims its space.
        // Other policy changes keep the rows, preserving active balances.
        if reset {
            self.clear_buckets()?;
        }
        self.write_config(&next)?;
        self.installed = next;
        Ok(())
    }

    fn disabled() -> RrlRuntimeConfig {
        RrlRuntimeConfig {
            positive_milli_per_second: 0,
            nodata_milli_per_second: 0,
            nxdomain_milli_per_second: 0,
            referral_milli_per_second: 0,
            errors_milli_per_second: 0,
            response_interval_ns: 0,
            bytes_per_second: 0,
            window_secs: 1,
            slip: 0,
            enabled: 0,
            log_only: 0,
            ipv4_prefix_len: 32,
            ipv6_prefix_len: 128,
            has_exemptions: 0,
            unlimited_categories: 0,
            response_epoch: 0,
            byte_epoch: 0,
        }
    }

    fn write_config(&mut self, config: &RrlRuntimeConfig) -> Result<(), String> {
        self.config.set(0, config, 0).map_err(|error| {
            format!(
                "write RRL_CONFIG (enabled={}, log_only={}): {error}",
                config.enabled, config.log_only
            )
        })
    }

    fn insert_exempt(&mut self, rule: &Cidr) -> Result<(), String> {
        let prefix = u32::from(rule.prefix());
        match rule.network() {
            IpAddr::V4(address) => self
                .exempt_v4
                .insert(&Key::new(prefix, address.octets()), &1u8, 0)
                .map_err(|error| format!("insert rrl exempt {address}/{prefix}: {error}")),
            IpAddr::V6(address) => self
                .exempt_v6
                .insert(&Key::new(prefix, address.octets()), &1u8, 0)
                .map_err(|error| format!("insert rrl exempt {address}/{prefix}: {error}")),
        }
    }

    /// Remove every prefix row. The kernel bypass is already active, so no
    /// packet can allocate a row while this walks the table.
    fn clear_buckets(&mut self) -> Result<(), String> {
        let keys = self
            .buckets
            .keys()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("list RRL_BUCKETS keys: {error}"))?;
        for key in keys {
            match self.buckets.remove(&key) {
                Ok(()) | Err(aya::maps::MapError::KeyNotFound) => {}
                Err(error) => return Err(format!("remove RRL_BUCKETS key: {error}")),
            }
        }
        Ok(())
    }
}

/// CPUs backing the per-CPU maps. `available_parallelism` reports this
/// process's affinity/cgroup limit, which can be lower than the machine's
/// configured CPU count; the kernel allocates per-CPU map slots for the
/// configured CPUs, so Linux reads that count instead.
pub(crate) fn cpu_count() -> u64 {
    #[cfg(target_os = "linux")]
    {
        // Safety: `sysconf` has no preconditions for `_SC_NPROCESSORS_CONF`.
        let configured = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
        if configured > 0 {
            return configured as u64;
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1)
        .max(1)
}

/// Kernel rates above this are clamped: the eBPF refill multiplies the rate by
/// idle seconds, and this bound keeps every product inside `u64` with a `u32`
/// window. Configuration validation rejects rates above 1_000_000
/// responses/s, whose per-CPU milli rate is at most this value, so valid
/// configs never hit the clamp.
const MAX_MILLI_PER_SECOND: u64 = 1_000_000_000;

/// A configured rate in milli-tokens per second, split across the per-CPU
/// bucket tables. `rate * 1000 / cpus` rounds down, and a non-zero rate keeps
/// at least one milli-token so the kernel does not silently stop limiting.
fn milli_per_second(rate: u32, cpus: u64) -> u64 {
    if rate == 0 {
        return 0;
    }
    (u64::from(rate) * 1000 / cpus).clamp(1, MAX_MILLI_PER_SECOND)
}
