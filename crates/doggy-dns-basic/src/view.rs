//! Client-region views: TOML form, the compiled catalog and longest-prefix
//! selection.
//!
//! `default` is implicit: it is never declared, never has rules, and answers
//! every source that matches nothing. Every other view gets an id from the
//! FNV-1a hash of its name, so adding or reordering views does not renumber the
//! ones already pinned in an XDP map across a restart.

use crate::acl::Cidr;
use anyhow::{Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;

/// The implicit baseline view, used when no rule matches.
pub const DEFAULT_VIEW_NAME: &str = "default";

/// The id of [`DEFAULT_VIEW_NAME`].
///
/// `doggy-dns-plugin` defines its own copy because the two crates do not depend
/// on each other; the two must stay in sync.
pub const DEFAULT_VIEW_ID: u32 = 0;

const MAX_VIEWS: usize = 4096;

/// A cap on the total `match_clients` rules, across every view. Each request
/// scans this list once and the kernel tables hold one entry per rule, so an
/// unbounded list is both a per-request cost and a silent way to lose the XDP
/// fast path; a config-time error is the cheaper failure.
const MAX_VIEW_RULES: usize = 4096;

/// One `[[views]]` entry.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ViewConfig {
    pub name: String,
    #[serde(default)]
    pub match_clients: Vec<String>,
}

#[derive(Debug)]
struct ViewRule {
    cidr: Cidr,
    id: u32,
}

/// The compiled view policy: one catalog per process, shared behind an `Arc`.
#[derive(Debug)]
pub struct ViewCatalog {
    rules: Vec<ViewRule>,
    by_id: HashMap<u32, String>,
    by_name: HashMap<String, u32>,
}

impl ViewCatalog {
    /// A catalog with no rules, so every source selects `default`.
    pub fn empty() -> Self {
        Self {
            rules: Vec::new(),
            by_id: HashMap::new(),
            by_name: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn compile(views: &[ViewConfig]) -> Result<Self> {
        if views.len() > MAX_VIEWS {
            bail!("at most {MAX_VIEWS} views are supported");
        }
        let mut by_id = HashMap::with_capacity(views.len());
        let mut by_name = HashMap::with_capacity(views.len());
        let mut rules = Vec::with_capacity(views.len() * 4);
        for view in views {
            let name = view.name.as_str();
            let valid_name = (1..=63).contains(&name.len())
                && name != DEFAULT_VIEW_NAME
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
            if !valid_name {
                bail!("view name `{name}` must match [a-z0-9_-]{{1,63}} and must not be `default`");
            }
            if view.match_clients.is_empty() {
                bail!("view `{name}` needs at least one match_clients entry");
            }
            if by_name.contains_key(name) {
                bail!("view `{name}` is declared more than once");
            }
            let id = fnv1a_32(name.as_bytes());
            if id == DEFAULT_VIEW_ID {
                bail!("view `{name}` hashes to the reserved default id; rename it");
            }
            if let Some(other) = by_id.insert(id, name.to_string()) {
                bail!("view `{name}` hashes to the same id as `{other}`; rename one");
            }
            by_name.insert(name.to_string(), id);
            for (index, raw) in view.match_clients.iter().enumerate() {
                let cidr = Cidr::parse(raw).map_err(|error| {
                    anyhow::anyhow!(
                        "view `{name}` match_clients[{index}]: {}",
                        view_cidr_error(&error)
                    )
                })?;
                rules.push(ViewRule { cidr, id });
                if rules.len() > MAX_VIEW_RULES {
                    bail!("at most {MAX_VIEW_RULES} match_clients rules are supported");
                }
            }
        }
        // Two views claiming the same block would be ambiguous, and the winner
        // would depend on rule order rather than on the client address.
        let mut seen: HashMap<(IpAddr, u8), u32> = HashMap::with_capacity(rules.len());
        for rule in &rules {
            let key = (rule.cidr.network(), rule.cidr.prefix());
            if let Some(existing) = seen.insert(key, rule.id)
                && existing != rule.id
            {
                bail!(
                    "CIDR {}/{} is claimed by more than one view",
                    rule.cidr.network(),
                    rule.cidr.prefix()
                );
            }
        }
        rules.sort_by_key(|rule| std::cmp::Reverse(rule.cidr.prefix()));
        Ok(Self {
            rules,
            by_id,
            by_name,
        })
    }

    /// The id of the view whose rule matches `ip` longest, or `default`.
    ///
    /// The source is normalized once, then matched against every rule, the same
    /// way [`crate::acl::CompiledAcl::decide`] scans its table: a client that
    /// arrives over an IPv4-mapped IPv6 socket selects the same view as its
    /// plain IPv4 form.
    pub fn select(&self, ip: IpAddr) -> u32 {
        let ip = crate::acl::normalize_ip(ip);
        self.rules
            .iter()
            .find(|rule| rule.cidr.matches(ip))
            .map_or(DEFAULT_VIEW_ID, |rule| rule.id)
    }

    /// The name of `id`; both the default id and an unknown id answer `default`.
    pub fn name(&self, id: u32) -> &str {
        self.by_id
            .get(&id)
            .map_or(DEFAULT_VIEW_NAME, String::as_str)
    }

    pub fn id(&self, name: &str) -> Option<u32> {
        self.by_name.get(name).copied()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }

    pub fn rules(&self) -> impl Iterator<Item = (&Cidr, u32)> {
        self.rules.iter().map(|rule| (&rule.cidr, rule.id))
    }
}

/// `Cidr::parse` reports in the words of the `[acl]` table; a `[[views]]` entry
/// must not, or the operator edits the wrong section. Only the lead-in differs:
/// the rest of the message is the shared CIDR diagnosis.
fn view_cidr_error(error: &str) -> String {
    const LEAD_INS: [(&str, &str); 3] = [
        ("invalid ACL address: ", "invalid address: "),
        ("invalid ACL prefix: ", "invalid prefix: "),
        ("ACL prefix out of range: ", "prefix out of range: "),
    ];
    for (from, to) in LEAD_INS {
        if let Some(rest) = error.strip_prefix(from) {
            return format!("{to}{rest}");
        }
    }
    error.to_owned()
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}
