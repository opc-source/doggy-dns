//! XDP program loader and lifecycle manager.
//!
//! Linux-only: the module is gated once at `lib.rs` because it depends on the
//! `aya` crate for loading and attaching eBPF programs, so no item inside
//! needs its own `cfg` attribute.

use anyhow::{Context as _, Result};
use aya::EbpfLoader;
use aya::maps::{Array, MapData, MapInfo, ProgramArray};
use aya::programs::{Xdp, XdpMode};
use aya_log::EbpfLogger;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::acl::XdpAcl;
use crate::cache::DnsCacheMap;
use crate::interface::resolve_interface;
use crate::kernel_log::{TracingLog, XdpKernelLogger, kernel_log_level};
use crate::pin::{cache_shape_mismatch, declared_cache_shape, versioned_pin_path};
use crate::rrl::XdpRrl;
use crate::stats::XdpStatsReader;
use crate::types::{REFRESH_MODE_OFF, REFRESH_MODE_STALE, XdpRuntimeConfig};
use crate::views::XdpViews;
use doggy_dns_basic::acl::CompiledAcl;
use doggy_dns_basic::rrl::CompiledRrl;
use doggy_dns_basic::{ViewCatalog, XdpAttachMode, XdpConfig, XdpHookMode, XdpRefreshMode};
use doggy_dns_xdp_abi::{PROG_INDEX_CACHE, PROG_INDEX_CACHE_V6, PROG_INDEX_CACHE_V6_FINISH};

/// Manages the XDP eBPF program lifecycle: loading, map setup, and attach.
///
/// The [`XdpManager`] holds ownership of the loaded eBPF object and the
/// optional link ID (if attached). It also exposes the [`DnsCacheMap`] for
/// the middleware to write cache entries.
pub struct XdpManager {
    _ebpf: aya::Ebpf,
    _link: Option<aya::programs::xdp::XdpLinkId>,
    cache: Option<DnsCacheMap>,
    stats: Option<XdpStatsReader>,
    acl: Option<XdpAcl>,
    rrl: Option<XdpRrl>,
    views: Option<XdpViews>,
    runtime_config: Option<XdpRuntimeConfigMap>,
    /// Kept open on purpose: dropping the PROGS fd while the program runs makes
    /// the tail call fail in practice (verified: three cache-hit ACL tests).
    _progs: ProgramArray<MapData>,
    logger: Option<XdpKernelLogger>,
    pub interface: String,
}

impl XdpManager {
    /// Load the XDP program from the embedded ELF, set up the BPF maps, and
    /// optionally attach to the configured network interface.
    ///
    /// `dns_port` must be the UDP port the userspace server listens on: the
    /// program only answers queries addressed to it. `views` is the client
    /// region policy the cache key's view id is selected from.
    pub fn new(
        config: &XdpConfig,
        dns_port: u16,
        acl: &CompiledAcl,
        rrl: &CompiledRrl,
        views: &ViewCatalog,
    ) -> Result<Self> {
        let iface =
            resolve_interface(&config.interface).context("failed to resolve XDP interface")?;

        let elf_bytes = include_bytes!(env!("XDP_EBPF_ELF"));
        if elf_bytes.is_empty() {
            anyhow::bail!("eBPF ELF is empty — build the eBPF program first");
        }

        let level = kernel_log_level();

        // The pin path goes to the loader rather than to a `pin()` call after
        // load, because that is what makes a restart continue on the map that is
        // already pinned there: the loader opens the path first and only creates
        // and pins a map when that open fails. The path carries the cache layout
        // version for the same reason reuse does — entries survive the restart —
        // so a build whose entry layout changed starts cold instead of reading
        // what its predecessor wrote.
        let pin_path = versioned_pin_path(&config.pin_path);
        // Whether the path is already occupied is what tells the log below which
        // of the two stories is true.
        let reused_pinned_map = Path::new(&pin_path).exists();
        if let Some(parent) = Path::new(&pin_path).parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create the XDP pin directory {}",
                    parent.display()
                )
            })?;
            for stale in crate::pin::stale_pin_paths(parent, &config.pin_path, Path::new(&pin_path))
            {
                tracing::warn!(
                    path = %stale.display(),
                    "an older pinned XDP map remains from a previous layout; remove it when no process uses it"
                );
            }
        }

        // The capacity to declare for DNS_CACHE. The eBPF program only declares
        // the default size, so a new map takes the configured value. A pinned
        // map keeps the capacity it was created with and wins on reuse, so a
        // restart declares the pinned capacity; a difference from the
        // configuration is reported by `log_cache_provenance`.
        let declared_cache_size = if reused_pinned_map {
            match MapInfo::from_pin(&pin_path) {
                Ok(info) => info.max_entries(),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        %pin_path,
                        "cannot read the pinned DNS_CACHE map, falling back to the configured capacity"
                    );
                    config.cache_size
                }
            }
        } else {
            config.cache_size
        };

        let rrl_bucket_entries = crate::rrl_bucket_entries(
            rrl.config().max_table_size,
            usize::try_from(crate::rrl::cpu_count()).unwrap_or(1),
        );
        let mut ebpf = EbpfLoader::new()
            .map_max_entries("DNS_CACHE", declared_cache_size)
            .map_max_entries("RRL_BUCKETS", rrl_bucket_entries)
            // The loader stores an owned `Cow<Path>`; `&str` and `String` are not
            // convertible, so this passes a `PathBuf` and leaves `pin_path`
            // available for the provenance log below.
            .map_pin_path("DNS_CACHE", PathBuf::from(&pin_path))
            // Bakes the verbosity into the program before the verifier runs.
            // `must_exist = false`: a build without log statements has no
            // symbol, and the override is then a no-op.
            .override_global(aya_log::LEVEL, &level, false)
            .load(elf_bytes)
            .context("failed to load eBPF ELF")?;

        // Take the AYA_LOGS ring buffer before the program loads: dropping the
        // logger closes the map FD and makes loading the program fail. A
        // missing map only means this build carries no log statements, which
        // must not disable the fast path.
        let logger = match EbpfLogger::init_with_logger(&mut ebpf, TracingLog) {
            Ok(logger) => Some(logger),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "XDP kernel-side logging unavailable, continuing without kernel logs"
                );
                None
            }
        };
        tracing::debug!(level, "XDP kernel-side log level set");

        // Take the DNS_CACHE map the loader created or reused: pinning already
        // happened, in whichever of those two ways.
        let map = ebpf
            .take_map("DNS_CACHE")
            .context("DNS_CACHE map not found in ELF")?;
        let cache = DnsCacheMap::from_map(map)?;
        log_cache_provenance(&cache, config.cache_size, &pin_path, reused_pinned_map);

        // Take the stats map and wrap it before attach so the reader is ready
        // as soon as the program starts counting.
        let stats = ebpf
            .take_map("XDP_STATS")
            .context("XDP_STATS map not found in ELF")?;
        let stats = XdpStatsReader::from_map(stats).context("failed to read XDP_STATS map")?;

        // Fill in the runtime configuration before attach so the program never
        // observes a half-initialised entry.
        let mut config_map: Array<MapData, XdpRuntimeConfig> = Array::try_from(
            ebpf.take_map("XDP_CONFIG")
                .context("XDP_CONFIG map not found in ELF")?,
        )
        .context("XDP_CONFIG has an unexpected value type")?;
        let (refresh_mode, refresh_lease_secs) = match config.refresh_mode {
            XdpRefreshMode::Stale => (
                REFRESH_MODE_STALE,
                u32::try_from(config.refresh_lease_secs)
                    .context("xdp.refresh_lease_secs does not fit the kernel's u32 field")?,
            ),
            XdpRefreshMode::Off => (REFRESH_MODE_OFF, 0),
        };
        config_map
            .set(
                0,
                &XdpRuntimeConfig {
                    dns_port,
                    refresh_mode,
                    views_enabled: u8::from(!views.is_empty()),
                    refresh_lease_secs,
                },
                0,
            )
            .context("failed to write XDP runtime configuration")?;
        let runtime_config = XdpRuntimeConfigMap { inner: config_map };

        // Fill the ACL maps before anything can run: the userspace policy is
        // the source of truth, and a half-installed kernel copy must not filter.
        let mut acl_maps = XdpAcl::from_ebpf(&mut ebpf)?;
        acl_maps
            .apply(acl)
            .map_err(|error| anyhow::anyhow!("failed to seed kernel ACL: {error}"))?;

        // Seed the kernel RRL policy before attach. The separate core limiter
        // is attached to the same maps later and replaces this copy on the
        // first `set_rrl`; seeding here means the fast path is covered even
        // before that hand-off.
        let mut rrl_maps = XdpRrl::from_ebpf(&mut ebpf)?;
        rrl_maps
            .apply(rrl)
            .map_err(|error| anyhow::anyhow!("failed to seed kernel RRL: {error}"))?;

        // Seed the kernel view tables before attach. The cache key carries the
        // view id, so a half-installed table would key one query under the wrong
        // view and cache a reply another view must not see. The handle stays
        // owned by the manager so a reload can replace the rules behind a bypass.
        let mut view_maps = XdpViews::from_ebpf(&mut ebpf)?;
        view_maps
            .apply(views)
            .map_err(|error| anyhow::anyhow!("failed to seed kernel view rules: {error}"))?;

        let mut progs: ProgramArray<MapData> = ProgramArray::try_from(
            ebpf.take_map("PROGS")
                .context("PROGS map not found in ELF")?,
        )
        .context("PROGS has an unexpected value type")?;

        // The cache and checksum programs are the tail-call targets; load them
        // first so PROGS can point at them before the ACL stage is attached.
        let cache_program = load_program(&mut ebpf, "dns_xdp")?;
        cache_program
            .load()
            .context("failed to load dns_xdp cache program")?;
        {
            let fd = cache_program
                .fd()
                .context("dns_xdp has no program file descriptor")?;
            progs
                .set(PROG_INDEX_CACHE, fd, 0)
                .context("failed to fill PROGS with the IPv4 cache program")?;
        }

        // IPv6 caching is an addition: a kernel or verifier that rejects it
        // must not also take the IPv4 fast path down. Leaving both slots empty
        // makes the ACL stage's failed tail call pass IPv6 to userspace.
        if let Err(error) = load_v6_programs(&mut ebpf, &mut progs) {
            tracing::warn!(
                error = ?error,
                "IPv6 XDP cache unavailable, serving IPv6 through userspace"
            );
        }

        // Load the ACL stage; attach only in auto mode (manual mode leaves it
        // loaded but unattached for an external binder).
        let program = load_program(&mut ebpf, "dns_xdp_acl")?;
        program
            .load()
            .context("failed to load dns_xdp_acl program")?;
        let link_id = if config.attach_mode == XdpAttachMode::Auto {
            // `attach` takes a `NetworkInterface`, which borrows a C string.
            let iface_c =
                CString::new(iface.as_str()).context("interface name contains a NUL byte")?;
            let hook_mode = attach_hook_mode(config.hook_mode);
            Some(
                program
                    .attach(iface_c.as_c_str(), hook_mode)
                    .with_context(|| {
                        format!(
                            "failed to attach XDP to interface {iface} (hook_mode={})",
                            config.hook_mode
                        )
                    })?,
            )
        } else {
            None
        };

        Ok(Self {
            _ebpf: ebpf,
            _link: link_id,
            cache: Some(cache),
            stats: Some(stats),
            acl: Some(acl_maps),
            rrl: Some(rrl_maps),
            views: Some(view_maps),
            runtime_config: Some(runtime_config),
            _progs: progs,
            logger,
            interface: iface,
        })
    }
    /// Take ownership of the [`DnsCacheMap`] so it can be moved into the
    /// middleware. Panics (via `expect`) if called more than once.
    pub fn take_cache(&mut self) -> DnsCacheMap {
        self.cache
            .take()
            .expect("XDP cache already taken or was never initialized")
    }

    /// Take ownership of the [`XdpStatsReader`]. Panics (via `expect`) if called
    /// more than once, matching [`Self::take_cache`].
    pub fn take_stats(&mut self) -> XdpStatsReader {
        self.stats
            .take()
            .expect("XDP stats reader already taken or was never initialized")
    }

    /// Take ownership of the kernel ACL maps so `set_acl` can push policy.
    /// Panics (via `expect`) if called more than once.
    pub fn take_acl(&mut self) -> XdpAcl {
        self.acl
            .take()
            .expect("XDP ACL maps already taken or were never initialized")
    }

    /// Take ownership of the kernel RRL maps so `set_rrl` can push policy.
    /// Panics (via `expect`) if called more than once.
    pub fn take_rrl(&mut self) -> XdpRrl {
        self.rrl
            .take()
            .expect("XDP RRL maps already taken or were never initialized")
    }

    /// Take ownership of the kernel view maps so reload can replace them.
    /// Panics (via `expect`) if called more than once.
    pub fn take_views(&mut self) -> XdpViews {
        self.views
            .take()
            .expect("XDP view maps already taken or were never initialized")
    }

    /// Take the runtime configuration map handle so reload can toggle view
    /// selection. Panics (via `expect`) if called more than once.
    pub fn take_runtime_config(&mut self) -> XdpRuntimeConfigMap {
        self.runtime_config
            .take()
            .expect("XDP runtime config already taken or was never initialized")
    }

    /// Take the kernel log consumer, if the loaded program exposes the
    /// `AYA_LOGS` map. Returns `None` at most once, and immediately when the
    /// build carries no log statements.
    pub fn take_log(&mut self) -> Option<XdpKernelLogger> {
        self.logger.take()
    }
}

/// Handle to the kernel runtime configuration entry. Reload updates
/// `views_enabled` through it when the shared catalog gains or loses views.
pub struct XdpRuntimeConfigMap {
    inner: Array<MapData, XdpRuntimeConfig>,
}

impl XdpRuntimeConfigMap {
    pub fn set_views_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let mut config = self
            .inner
            .get(&0, 0)
            .map_err(|error| format!("read XDP_CONFIG: {error}"))?;
        let wanted = u8::from(enabled);
        if config.views_enabled == wanted {
            return Ok(());
        }
        config.views_enabled = wanted;
        self.inner
            .set(0, &config, 0)
            .map_err(|error| format!("write XDP_CONFIG views_enabled={wanted}: {error}"))
    }
}

/// Translate the configured hook mode into aya's attach mode.
///
/// `Auto` keeps the historical kernel-chosen default; `Native` asks the driver
/// explicitly, so an interface without native XDP support fails the attach
/// with the error naming the requested mode instead of silently using generic.
fn attach_hook_mode(mode: XdpHookMode) -> XdpMode {
    match mode {
        XdpHookMode::Auto => XdpMode::Default,
        XdpHookMode::Native => XdpMode::Driver,
    }
}

/// Load the IPv6 cache and checksum programs and point PROGS at them.
///
/// The checksum slot is filled first: if the cache slot cannot be set after
/// that, the ACL stage's tail call finds no cache program and passes IPv6 to
/// userspace. The reverse order would leave a cache program whose own tail
/// call lands on an empty checksum slot and drops the reply.
fn load_v6_programs(ebpf: &mut aya::Ebpf, progs: &mut ProgramArray<MapData>) -> Result<()> {
    load_program(ebpf, "dns_xdp_v6")?
        .load()
        .context("failed to load dns_xdp_v6 cache program")?;
    load_program(ebpf, "dns_xdp_v6_finish")?
        .load()
        .context("failed to load dns_xdp_v6_finish checksum program")?;

    // Both fds are taken only after both loads succeed: `ProgramArray::set`
    // needs a `&ProgramFd`, so the references come from immutable lookups.
    let cache_fd = ebpf
        .program("dns_xdp_v6")
        .context("dns_xdp_v6 program missing after load")?
        .fd()
        .context("dns_xdp_v6 has no program file descriptor")?;
    let finish_fd = ebpf
        .program("dns_xdp_v6_finish")
        .context("dns_xdp_v6_finish program missing after load")?
        .fd()
        .context("dns_xdp_v6_finish has no program file descriptor")?;

    progs
        .set(PROG_INDEX_CACHE_V6_FINISH, finish_fd, 0)
        .context("failed to fill PROGS with the IPv6 checksum program")?;
    progs
        .set(PROG_INDEX_CACHE_V6, cache_fd, 0)
        .context("failed to fill PROGS with the IPv6 cache program")?;
    Ok(())
}

/// Fetch the named program from a loaded ELF object, verifying it is an XDP
/// program. The program is returned unloaded; the caller decides whether to
/// attach it after [`Xdp::load`].
fn load_program<'a>(ebpf: &'a mut aya::Ebpf, name: &str) -> Result<&'a mut Xdp> {
    ebpf.program_mut(name)
        .with_context(|| format!("{name} program not found"))?
        .try_into()
        .with_context(|| format!("{name} is not an XDP program"))
}

/// Say which map the fast path ended up on, and what that means for the
/// configuration this process was given.
///
/// Reusing the pinned map is the ordinary restart, and the mismatch it can
/// report is routine rather than alarming: capacity in particular is fixed when
/// the map is first created, so editing `cache_size` on a node whose pin still
/// exists changes nothing until that file is removed. The loader warns instead
/// of refusing to start because the pinned map is working state — a node has to
/// come up after an upgrade — but a setting that did not take effect has to be
/// said out loud rather than left silent.
fn log_cache_provenance(
    cache: &DnsCacheMap,
    configured_entries: u32,
    pin_path: &str,
    reused_pinned_map: bool,
) {
    let shape = match cache.shape() {
        Ok(shape) => shape,
        Err(error) => {
            tracing::warn!(
                %error,
                %pin_path,
                "cannot read DNS_CACHE map info, so a reused map cannot be checked against this configuration"
            );
            return;
        }
    };

    if !reused_pinned_map {
        tracing::debug!(
            %pin_path,
            capacity = shape.max_entries,
            "created a cold DNS_CACHE map at the pin path"
        );
        return;
    }

    let mismatches = cache_shape_mismatch(&shape, &declared_cache_shape(configured_entries));
    if mismatches.is_empty() {
        tracing::info!(
            %pin_path,
            capacity = shape.max_entries,
            "reusing the pinned DNS_CACHE map; cached answers survive this restart"
        );
        return;
    }

    let details = mismatches
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    tracing::warn!(
        %pin_path,
        %details,
        configured_cache_size = configured_entries,
        "reusing the pinned DNS_CACHE map although it does not fit this configuration; \
         the pinned map's own values win until its file is removed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_hook_mode_maps_configured_modes() {
        assert!(matches!(
            attach_hook_mode(XdpHookMode::Auto),
            XdpMode::Default
        ));
        assert!(matches!(
            attach_hook_mode(XdpHookMode::Native),
            XdpMode::Driver
        ));
    }
}
