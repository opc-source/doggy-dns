//! Kernel ACL maps: the userspace policy compiled into four LPM tries.

use crate::kernel_maps::{clear_lpm, take};
use anyhow::{Context as _, Result};
use aya::maps::lpm_trie::{Key, LpmTrie};
use aya::maps::{Array, MapData};
use doggy_dns_basic::acl::{AclAction, AclDefault, Cidr, CompiledAcl};
use doggy_dns_xdp_abi::{ACL_DENY_ACTION_DROP, ACL_DENY_ACTION_REFUSE, AclRuntimeConfig};
use std::net::IpAddr;

/// Handles to the kernel ACL maps. [`Self::apply`] replaces the whole policy.
pub struct XdpAcl {
    config: Array<MapData, AclRuntimeConfig>,
    allow_v4: LpmTrie<MapData, [u8; 4], u32>,
    deny_v4: LpmTrie<MapData, [u8; 4], u32>,
    allow_v6: LpmTrie<MapData, [u8; 16], u32>,
    deny_v6: LpmTrie<MapData, [u8; 16], u32>,
}

impl XdpAcl {
    pub fn from_ebpf(ebpf: &mut aya::Ebpf) -> Result<Self> {
        Ok(Self {
            config: Array::try_from(take(ebpf, "ACL_CONFIG")?)
                .context("ACL_CONFIG has an unexpected value type")?,
            allow_v4: LpmTrie::try_from(take(ebpf, "ACL_ALLOW_V4")?)
                .context("ACL_ALLOW_V4 has an unexpected key or value type")?,
            deny_v4: LpmTrie::try_from(take(ebpf, "ACL_DENY_V4")?)
                .context("ACL_DENY_V4 has an unexpected key or value type")?,
            allow_v6: LpmTrie::try_from(take(ebpf, "ACL_ALLOW_V6")?)
                .context("ACL_ALLOW_V6 has an unexpected key or value type")?,
            deny_v6: LpmTrie::try_from(take(ebpf, "ACL_DENY_V6")?)
                .context("ACL_DENY_V6 has an unexpected key or value type")?,
        })
    }

    /// Rebuild the kernel policy: disable, replace every rule, then enable.
    ///
    /// The kernel filter is off while the tries are rewritten, so a query that
    /// arrives mid-update is judged by userspace (which already holds the new
    /// policy) rather than by a half-installed table.
    pub fn apply(&mut self, policy: &CompiledAcl) -> Result<(), String> {
        self.begin_bypass()?;
        self.install_rules(policy)?;
        self.finish_policy(policy)
    }

    /// Send every DNS packet to userspace while a coordinated reload rewrites
    /// kernel tables. Failure leaves the previous kernel switch active.
    pub fn begin_bypass(&mut self) -> Result<(), String> {
        self.write_switch(AclRuntimeConfig {
            enabled: 0,
            default_deny: 0,
            deny_action: 0,
            bypass_cache: 1,
        })
    }

    /// Replace the ACL tries without changing the switch. Callers hold the
    /// bypass until every affected map is installed.
    pub fn install_rules(&mut self, policy: &CompiledAcl) -> Result<(), String> {
        clear_lpm(&mut self.allow_v4, "ACL allow v4")?;
        clear_lpm(&mut self.deny_v4, "ACL deny v4")?;
        clear_lpm(&mut self.allow_v6, "ACL allow v6")?;
        clear_lpm(&mut self.deny_v6, "ACL deny v6")?;
        for rule in policy.allow() {
            self.insert(rule, true)?;
        }
        for rule in policy.deny() {
            self.insert(rule, false)?;
        }
        Ok(())
    }

    /// Release the bypass with the final ACL header.
    pub fn finish_policy(&mut self, policy: &CompiledAcl) -> Result<(), String> {
        self.write_switch(AclRuntimeConfig {
            enabled: u8::from(policy.enabled()),
            default_deny: u8::from(policy.default() == AclDefault::Deny),
            deny_action: match policy.action() {
                AclAction::Refuse => ACL_DENY_ACTION_REFUSE,
                AclAction::Drop => ACL_DENY_ACTION_DROP,
            },
            bypass_cache: 0,
        })
    }

    /// Write the kernel switch directly.
    ///
    /// `apply` composes the policy through this; it is also how the rebuild /
    /// failed-sync state is stated (and tested): `enabled = 0, bypass_cache = 1`
    /// takes the filter down and sends allowed traffic to userspace.
    pub fn write_switch(&mut self, config: AclRuntimeConfig) -> Result<(), String> {
        self.config.set(0, &config, 0).map_err(|error| {
            format!(
                "write ACL_CONFIG (enabled={}, bypass_cache={}): {error}",
                config.enabled, config.bypass_cache
            )
        })
    }

    fn insert(&mut self, rule: &Cidr, allow: bool) -> Result<(), String> {
        let prefix = u32::from(rule.prefix());
        match rule.network() {
            IpAddr::V4(address) => {
                let trie = if allow {
                    &mut self.allow_v4
                } else {
                    &mut self.deny_v4
                };
                trie.insert(&Key::new(prefix, address.octets()), &1u32, 0)
                    .map_err(|error| format!("insert ACL rule {address}/{prefix}: {error}"))
            }
            IpAddr::V6(address) => {
                let trie = if allow {
                    &mut self.allow_v6
                } else {
                    &mut self.deny_v6
                };
                trie.insert(&Key::new(prefix, address.octets()), &1u32, 0)
                    .map_err(|error| format!("insert ACL rule {address}/{prefix}: {error}"))
            }
        }
    }
}
