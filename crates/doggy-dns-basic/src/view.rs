//! Client-region views: TOML form, the compiled catalog and longest-prefix
//! selection.
//!
//! `default` is implicit: it is never declared, never has rules, and answers
//! every source that matches nothing. Every other view gets an id from the
//! FNV-1a hash of its name, so adding or reordering views does not renumber the
//! ones already pinned in an XDP map across a restart.

use crate::acl::{Cidr, CidrIndex};
use anyhow::{Result, bail};
use arc_swap::ArcSwap;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The implicit baseline view, used when no rule matches.
pub const DEFAULT_VIEW_NAME: &str = "default";

/// The id of [`DEFAULT_VIEW_NAME`].
///
/// `doggy-dns-plugin` defines its own copy because the two crates do not depend
/// on each other; the two must stay in sync.
pub const DEFAULT_VIEW_ID: u32 = 0;

const MAX_VIEWS: usize = 4096;

/// A cap on the total `match_clients` rules, across every view. Each request
/// scans this list once, and the kernel view tries are seeded from it at
/// startup, so an unbounded list is both a per-request cost and an easy way to
/// lose the XDP fast path; a config-time error is the cheaper failure.
const MAX_VIEW_RULES: usize = 4096;

/// One `[[views]]` entry.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ViewConfig {
    pub name: String,
    #[serde(default)]
    pub match_clients: Vec<String>,
}

#[derive(Debug, Clone)]
struct ViewRule {
    cidr: Cidr,
    id: u32,
}

/// The compiled view policy: one catalog per process, shared behind an `Arc`.
#[derive(Debug, Clone)]
pub struct ViewCatalog {
    rules: Vec<ViewRule>,
    index: CidrIndex<u32>,
    by_id: HashMap<u32, String>,
    by_name: HashMap<String, u32>,
}

impl ViewCatalog {
    /// A catalog with no rules, so every source selects `default`.
    pub fn empty() -> Self {
        Self {
            rules: Vec::new(),
            index: CidrIndex::default(),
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
        let index = CidrIndex::from_rules(rules.iter().map(|rule| (rule.cidr, rule.id)));
        Ok(Self {
            rules,
            index,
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
        self.index.lookup_normalized(ip).unwrap_or(DEFAULT_VIEW_ID)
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

    /// The view name SQL rows are keyed by for `id`.
    ///
    /// Historical ids stay resolvable through [`Self::name`] for logs and
    /// in-flight diagnostics, but rows of a view the current configuration no
    /// longer declares are invisible to lazy reads and skipped by snapshots;
    /// both therefore read `default` for such an id.
    pub fn data_view_name(&self, id: u32) -> &str {
        self.by_id
            .get(&id)
            .filter(|name| self.by_name.get(name.as_str()) == Some(&id))
            .map_or(DEFAULT_VIEW_NAME, String::as_str)
    }

    pub fn rules(&self) -> impl Iterator<Item = (&Cidr, u32)> {
        self.rules.iter().map(|rule| (&rule.cidr, rule.id))
    }

    /// Declared view ids from this catalog that `next` no longer declares.
    pub fn removed_view_ids(&self, next: &ViewCatalog) -> Vec<u32> {
        let next_ids: std::collections::HashSet<u32> = next.by_name.values().copied().collect();
        self.by_name
            .values()
            .copied()
            .filter(|id| !next_ids.contains(id))
            .collect()
    }

    /// Whether both catalogs declare the same view names with the same ids.
    /// A `match_clients`-only change keeps this true, so SQL data and cached
    /// rows stay valid.
    pub fn same_declarations(&self, other: &ViewCatalog) -> bool {
        self.by_name == other.by_name
    }

    /// Keep every historical id-to-name mapping, rejecting a name whose id
    /// would be reinterpreted as a different one already present in a pinned
    /// kernel map or an in-flight lookup.
    pub fn extend_history(&mut self, previous: &ViewCatalog) -> Result<()> {
        for (id, old_name) in &previous.by_id {
            match self.by_id.get(id) {
                Some(current) if current != old_name => bail!(
                    "view `{}` reuses id {id} previously assigned to `{old_name}`; rename it",
                    current
                ),
                Some(_) => {}
                None => {
                    self.by_id.insert(*id, old_name.clone());
                }
            }
        }
        Ok(())
    }
}

/// Shared swappable view policy. Every query path reads one whole catalog
/// snapshot, and a reload publishes the new catalog atomically.
#[derive(Clone, Debug)]
pub struct ViewPolicy {
    catalog: Arc<ArcSwap<ViewCatalog>>,
    /// Bumped only when a replacement changes the set of declared views, so a
    /// long SQL snapshot build can detect that its view rows became stale while
    /// a `match_clients`-only reload leaves compatible snapshots in place.
    data_generation: Arc<AtomicU64>,
}

impl From<Arc<ViewCatalog>> for ViewPolicy {
    fn from(catalog: Arc<ViewCatalog>) -> Self {
        Self::new(catalog)
    }
}

impl ViewPolicy {
    pub fn new(catalog: Arc<ViewCatalog>) -> Self {
        Self {
            catalog: Arc::new(ArcSwap::from(catalog)),
            data_generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn empty() -> Self {
        Self::new(Arc::new(ViewCatalog::empty()))
    }

    pub fn load(&self) -> Arc<ViewCatalog> {
        self.catalog.load_full()
    }

    /// A view catalog paired with the data generation it belongs to. A writer
    /// stores the catalog before bumping the generation, so a reader that sees
    /// the newer generation also sees the newer catalog.
    pub fn load_versioned(&self) -> (Arc<ViewCatalog>, u64) {
        let generation = self.data_generation();
        (self.load(), generation)
    }

    pub fn data_generation(&self) -> u64 {
        self.data_generation.load(Ordering::Acquire)
    }

    fn publish(&self, catalog: Arc<ViewCatalog>, previous: &ViewCatalog) {
        let declarations_changed = !previous.same_declarations(&catalog);
        self.catalog.store(catalog);
        if declarations_changed {
            self.data_generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn replace(&self, mut catalog: ViewCatalog) -> Result<()> {
        let previous = self.load();
        catalog.extend_history(&previous)?;
        self.publish(Arc::new(catalog), &previous);
        Ok(())
    }

    /// Store a catalog whose history was already merged and validated during
    /// prepare. This cannot fail and completes the reload commit.
    pub fn replace_validated(&self, catalog: Arc<ViewCatalog>) {
        let previous = self.load();
        self.publish(catalog, &previous);
    }

    pub fn is_empty(&self) -> bool {
        self.load().is_empty()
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
