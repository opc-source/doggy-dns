//! Access-control policy: TOML form, parsed CIDRs and the immutable matcher.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// The JsonSchema derive generates internal unwrap calls that the workspace
// lint bans; a definitions-only module keeps the allow off hand-written code.
mod wire {
    #![cfg_attr(feature = "schema", allow(clippy::disallowed_methods))]

    use serde::{Deserialize, Serialize};

    /// The `[acl]` table.
    ///
    /// Unknown keys are rejected: a misspelled `denny` would otherwise leave the
    /// deny list empty and silently weaken the policy the operator meant to write.
    /// Every field defaults, so a partial table (`[acl]` with only `enabled`) still
    /// parses.
    #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
    #[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct AclConfig {
        pub enabled: bool,
        pub default: AclDefault,
        pub allow: Vec<String>,
        pub deny: Vec<String>,
        pub action: AclAction,
    }

    #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum AclDefault {
        Allow,
        #[default]
        Deny,
    }

    #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum AclAction {
        #[default]
        Refuse,
        Drop,
    }
}

pub use wire::{AclAction, AclConfig, AclDefault};

impl Default for AclConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default: AclDefault::Deny,
            allow: Vec::new(),
            deny: Vec::new(),
            action: AclAction::Refuse,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclDecision {
    Allow,
    Refuse,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        let (address, prefix) = match value.split_once('/') {
            Some((address, prefix)) => (address.trim(), Some(prefix.trim())),
            None => (value, None),
        };
        let ip: IpAddr = address
            .parse()
            .map_err(|_| format!("invalid address: {value}"))?;
        if matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some()) {
            // Query sources are normalized to IPv4 before matching, so an
            // IPv4-mapped block would silently match nothing. Rejecting it turns
            // that fail-open into a startup error.
            return Err(format!(
                "invalid address: {value} is an IPv4-mapped IPv6 block, which can never \
                 match a query source; write the plain IPv4 form instead"
            ));
        }
        let max = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix {
            Some(prefix) => prefix
                .parse::<u8>()
                .map_err(|_| format!("invalid prefix: {value}"))?,
            None => max,
        };
        if prefix > max {
            return Err(format!("prefix out of range: {value}"));
        }
        Ok(Self {
            network: mask_ip(ip, prefix),
            prefix,
        })
    }

    pub fn network(&self) -> IpAddr {
        self.network
    }

    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    /// Whether `ip` falls inside the block. The source address is normalized
    /// first, so an IPv4-mapped IPv6 client matches an IPv4 rule.
    pub fn contains(&self, ip: IpAddr) -> bool {
        self.matches(normalize_ip(ip))
    }

    /// The same test on an already-normalized address, so a caller matching one
    /// client against a whole list normalizes once instead of once per rule.
    pub(crate) fn matches(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => prefix_eq_v4(network, ip, self.prefix),
            (IpAddr::V4(_), IpAddr::V6(_)) => false,
            (IpAddr::V6(network), IpAddr::V6(ip)) => prefix_eq_v6(network, ip, self.prefix),
            (IpAddr::V6(_), IpAddr::V4(_)) => false,
        }
    }
}

/// An IPv4-mapped IPv6 address as its plain IPv4 form; everything else as is.
///
/// Every query source is normalized before it is matched or keyed, so a client
/// that arrives over an IPv4-mapped IPv6 socket is charged to the same prefix as
/// the same client on an IPv4 socket. Logs print the original source address.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// `ip` with every bit below `prefix` cleared, after normalizing an IPv4-mapped
/// IPv6 address. `prefix` must not exceed 32 for IPv4 or 128 for IPv6.
pub fn mask_ip(ip: IpAddr, prefix: u8) -> IpAddr {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(mask_v4(u32::from(v4), prefix))),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(mask_v6(u128::from(v6), prefix))),
    }
}

fn mask_v4(bits: u32, prefix: u8) -> u32 {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    bits & mask
}

fn mask_v6(bits: u128, prefix: u8) -> u128 {
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    bits & mask
}

fn prefix_eq_v4(network: Ipv4Addr, ip: Ipv4Addr, prefix: u8) -> bool {
    mask_v4(u32::from(network), prefix) == mask_v4(u32::from(ip), prefix)
}

fn prefix_eq_v6(network: Ipv6Addr, ip: Ipv6Addr, prefix: u8) -> bool {
    mask_v6(u128::from(network), prefix) == mask_v6(u128::from(ip), prefix)
}

/// CIDR membership and longest-prefix lookup indexed by prefix length, so a
/// query costs one hash probe per configured prefix length instead of a scan
/// over the whole rule table.
#[derive(Debug, Clone, Default)]
pub(crate) struct CidrIndex<T> {
    v4: Vec<(u8, HashMap<u32, T>)>,
    v6: Vec<(u8, HashMap<u128, T>)>,
}

impl<T: Copy> CidrIndex<T> {
    pub(crate) fn from_rules(rules: impl IntoIterator<Item = (Cidr, T)>) -> Self {
        let mut v4: BTreeMap<u8, HashMap<u32, T>> = BTreeMap::new();
        let mut v6: BTreeMap<u8, HashMap<u128, T>> = BTreeMap::new();
        for (cidr, value) in rules {
            let prefix = cidr.prefix();
            match cidr.network() {
                IpAddr::V4(network) => {
                    v4.entry(prefix)
                        .or_default()
                        .insert(u32::from(network), value);
                }
                IpAddr::V6(network) => {
                    v6.entry(prefix)
                        .or_default()
                        .insert(u128::from(network), value);
                }
            }
        }
        Self {
            v4: v4.into_iter().rev().collect(),
            v6: v6.into_iter().rev().collect(),
        }
    }

    /// Match an already-normalized address; the most specific prefix wins.
    pub(crate) fn lookup_normalized(&self, ip: IpAddr) -> Option<T> {
        match ip {
            IpAddr::V4(v4) => {
                let bits = u32::from(v4);
                self.v4
                    .iter()
                    .find_map(|(prefix, table)| table.get(&mask_v4(bits, *prefix)).copied())
            }
            IpAddr::V6(v6) => {
                let bits = u128::from(v6);
                self.v6
                    .iter()
                    .find_map(|(prefix, table)| table.get(&mask_v6(bits, *prefix)).copied())
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledAcl {
    enabled: bool,
    default: AclDefault,
    allow: Vec<Cidr>,
    deny: Vec<Cidr>,
    allow_index: CidrIndex<()>,
    deny_index: CidrIndex<()>,
    action: AclAction,
}

impl AclConfig {
    pub fn compile(&self) -> Result<CompiledAcl, String> {
        let allow = self
            .allow
            .iter()
            .enumerate()
            .map(|(index, value)| {
                Cidr::parse(value).map_err(|error| format!("acl.allow[{index}]: {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let deny = self
            .deny
            .iter()
            .enumerate()
            .map(|(index, value)| {
                Cidr::parse(value).map_err(|error| format!("acl.deny[{index}]: {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let allow_index = CidrIndex::from_rules(allow.iter().map(|cidr| (*cidr, ())));
        let deny_index = CidrIndex::from_rules(deny.iter().map(|cidr| (*cidr, ())));
        Ok(CompiledAcl {
            enabled: self.enabled,
            default: self.default,
            allow,
            deny,
            allow_index,
            deny_index,
            action: self.action,
        })
    }
}

impl CompiledAcl {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn default(&self) -> AclDefault {
        self.default
    }

    pub fn action(&self) -> AclAction {
        self.action
    }

    pub fn allow(&self) -> &[Cidr] {
        &self.allow
    }

    pub fn deny(&self) -> &[Cidr] {
        &self.deny
    }

    pub fn decide(&self, ip: IpAddr) -> AclDecision {
        if !self.enabled {
            return AclDecision::Allow;
        }
        // One normalization for the whole table: every rule below compares
        // against the same address, so doing it per rule only repeats work.
        let ip = normalize_ip(ip);
        if self.deny_index.lookup_normalized(ip).is_some() {
            return self.deny_decision();
        }
        if self.allow_index.lookup_normalized(ip).is_some() {
            return AclDecision::Allow;
        }
        match self.default {
            AclDefault::Allow => AclDecision::Allow,
            AclDefault::Deny => self.deny_decision(),
        }
    }

    fn deny_decision(&self) -> AclDecision {
        match self.action {
            AclAction::Refuse => AclDecision::Refuse,
            AclAction::Drop => AclDecision::Drop,
        }
    }
}
