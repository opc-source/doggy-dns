//! Kernel view tables: the compiled client-region policy as two LPM tries.
//!
//! Linux-only, like `program`: this module is gated once at `lib.rs`.
//!
//! The kernel cache key carries the view id the source selects, so a reply
//! cached for one view is never replayed for a client in another. The tables
//! are seeded before attach, and a source matching no rule finds no key and
//! therefore selects the default view (`0`).

use crate::kernel_maps::take;
use crate::view_rules::{ViewKey, ViewMap, apply_replacement, plan_catalog};
use anyhow::{Context as _, Result};
use aya::maps::MapData;
use aya::maps::lpm_trie::{Key, LpmTrie};
use doggy_dns_basic::ViewCatalog;
use std::collections::HashSet;

/// Handles to the kernel view maps. [`Self::apply`] replaces every rule.
pub struct XdpViews {
    tries: ViewTries,
    applied: HashSet<ViewKey>,
}

struct ViewTries {
    v4: LpmTrie<MapData, [u8; 4], u32>,
    v6: LpmTrie<MapData, [u8; 16], u32>,
}

impl ViewMap for ViewTries {
    fn insert(&mut self, key: ViewKey, value: u32) -> Result<(), String> {
        let result = match key {
            ViewKey::V4 { prefix, address } => {
                self.v4
                    .insert(&Key::new(u32::from(prefix), address), &value, 0)
            }
            ViewKey::V6 { prefix, address } => {
                self.v6
                    .insert(&Key::new(u32::from(prefix), address), &value, 0)
            }
        };
        result.map_err(|error| error.to_string())
    }

    fn remove(&mut self, key: ViewKey) -> Result<(), String> {
        let result = match key {
            ViewKey::V4 { prefix, address } => {
                self.v4.remove(&Key::new(u32::from(prefix), address))
            }
            ViewKey::V6 { prefix, address } => {
                self.v6.remove(&Key::new(u32::from(prefix), address))
            }
        };
        result.map_err(|error| error.to_string())
    }
}

impl XdpViews {
    pub fn from_ebpf(ebpf: &mut aya::Ebpf) -> Result<Self> {
        Ok(Self {
            tries: ViewTries {
                v4: LpmTrie::try_from(take(ebpf, "VIEW_V4")?)
                    .context("VIEW_V4 has an unexpected key or value type")?,
                v6: LpmTrie::try_from(take(ebpf, "VIEW_V6")?)
                    .context("VIEW_V6 has an unexpected key or value type")?,
            },
            applied: HashSet::new(),
        })
    }

    /// Replace the kernel tables with `catalog`'s rules.
    ///
    /// The first call seeds the tables before the program is attached. A
    /// runtime `match_clients` reload calls it again while the ACL bypass is
    /// active (see `publish_target` in the binary). New rules are inserted or
    /// updated before stale keys are removed, so a packet already past the
    /// bypass read sees an old or new rule for its client instead of an empty
    /// spot that falls back to `default`.
    pub fn apply(&mut self, catalog: &ViewCatalog) -> Result<(), String> {
        let rules = plan_catalog(catalog);
        apply_replacement(&mut self.tries, &mut self.applied, &rules)
    }
}
