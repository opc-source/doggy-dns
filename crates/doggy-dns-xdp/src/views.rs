//! Kernel view tables: the compiled client-region policy as two LPM tries.
//!
//! Linux-only, like `program`: this module is gated once at `lib.rs`.
//!
//! The kernel cache key carries the view id the source selects, so a reply
//! cached for one view is never replayed for a client in another. The tables
//! are seeded before attach, and a source matching no rule finds no key and
//! therefore selects the default view (`0`).

use crate::kernel_maps::{clear_lpm, take};
use anyhow::{Context as _, Result};
use aya::maps::MapData;
use aya::maps::lpm_trie::{Key, LpmTrie};
use doggy_dns_basic::ViewCatalog;
use std::net::IpAddr;

/// Handles to the kernel view maps. [`Self::apply`] replaces every rule.
pub struct XdpViews {
    v4: LpmTrie<MapData, [u8; 4], u32>,
    v6: LpmTrie<MapData, [u8; 16], u32>,
}

impl XdpViews {
    pub fn from_ebpf(ebpf: &mut aya::Ebpf) -> Result<Self> {
        Ok(Self {
            v4: LpmTrie::try_from(take(ebpf, "VIEW_V4")?)
                .context("VIEW_V4 has an unexpected key or value type")?,
            v6: LpmTrie::try_from(take(ebpf, "VIEW_V6")?)
                .context("VIEW_V6 has an unexpected key or value type")?,
        })
    }

    /// Replace the kernel tables with `catalog`'s rules.
    ///
    /// The first call seeds the tables before the program is attached. A
    /// runtime `match_clients` reload calls it again while the ACL bypass is
    /// active (see `publish_target` in the binary), so no packet can select a
    /// view while the tries are momentarily empty. Both tries are cleared
    /// first, so the tables always state exactly the configured policy.
    pub fn apply(&mut self, catalog: &ViewCatalog) -> Result<(), String> {
        clear_lpm(&mut self.v4, "view v4")?;
        clear_lpm(&mut self.v6, "view v6")?;
        let total = catalog.rules().count();
        for (index, (cidr, id)) in catalog.rules().enumerate() {
            let prefix = u32::from(cidr.prefix());
            let nth = index + 1;
            match cidr.network() {
                IpAddr::V4(address) => self
                    .v4
                    .insert(&Key::new(prefix, address.octets()), &id, 0)
                    .map_err(|error| {
                        format!(
                            "insert view rule {nth}/{total} {address}/{prefix} (view {id}): {error}"
                        )
                    })?,
                IpAddr::V6(address) => self
                    .v6
                    .insert(&Key::new(prefix, address.octets()), &id, 0)
                    .map_err(|error| {
                        format!(
                            "insert view rule {nth}/{total} {address}/{prefix} (view {id}): {error}"
                        )
                    })?,
            }
        }
        Ok(())
    }
}
