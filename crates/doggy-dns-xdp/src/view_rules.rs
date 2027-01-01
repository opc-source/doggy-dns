//! Ordering for replacing the kernel view tries.
//!
//! The map writes are Linux-only, but the insert-before-delete order that keeps
//! a reload from exposing a partial table is pure logic. It lives here so the
//! aya adapter only forwards map operations and the ordering can be tested
//! against an in-memory trie.

use doggy_dns_basic::acl::Cidr;
use doggy_dns_basic::view::ViewCatalog;
use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;

/// The LPM key identity in either view trie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ViewKey {
    V4 { prefix: u8, address: [u8; 4] },
    V6 { prefix: u8, address: [u8; 16] },
}

impl ViewKey {
    fn from_cidr(cidr: &Cidr) -> Self {
        let prefix = cidr.prefix();
        match cidr.network() {
            IpAddr::V4(address) => Self::V4 {
                prefix,
                address: address.octets(),
            },
            IpAddr::V6(address) => Self::V6 {
                prefix,
                address: address.octets(),
            },
        }
    }
}

impl fmt::Display for ViewKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4 { prefix, address } => write!(f, "{}/{}", IpAddr::from(*address), prefix),
            Self::V6 { prefix, address } => write!(f, "{}/{}", IpAddr::from(*address), prefix),
        }
    }
}

/// One configured rule ready for insertion.
pub(crate) struct PlannedRule {
    pub(crate) key: ViewKey,
    pub(crate) value: u32,
    address: IpAddr,
    prefix: u8,
}

impl PlannedRule {
    fn error_prefix(&self, nth: usize, total: usize) -> String {
        format!(
            "insert view rule {nth}/{total} {}/{} (view {})",
            self.address, self.prefix, self.value
        )
    }
}

pub(crate) fn plan_catalog(catalog: &ViewCatalog) -> Vec<PlannedRule> {
    catalog
        .rules()
        .map(|(cidr, id)| PlannedRule {
            key: ViewKey::from_cidr(cidr),
            value: id,
            address: cidr.network(),
            prefix: cidr.prefix(),
        })
        .collect()
}

/// The kernel map operations [`apply_replacement`] orders.
pub(crate) trait ViewMap {
    fn insert(&mut self, key: ViewKey, value: u32) -> Result<(), String>;
    fn remove(&mut self, key: ViewKey) -> Result<(), String>;
}

/// Insert or update every new rule, then delete the old keys absent from it.
///
/// A packet that is already past the bypass read can still look up the tries
/// during the write: because no old key is removed until every new rule is in
/// place, it observes either the old rule or the new one, never a missing key
/// that falls back to `default`. `applied` tracks the keys known to be in the
/// maps so a failed replacement can be retried without losing track of which
/// removals still owe a delete.
pub(crate) fn apply_replacement(
    maps: &mut impl ViewMap,
    applied: &mut HashSet<ViewKey>,
    rules: &[PlannedRule],
) -> Result<(), String> {
    let total = rules.len();
    let mut desired = HashSet::with_capacity(total);
    for (index, rule) in rules.iter().enumerate() {
        let nth = index + 1;
        maps.insert(rule.key, rule.value)
            .map_err(|error| format!("{}: {error}", rule.error_prefix(nth, total)))?;
        applied.insert(rule.key);
        desired.insert(rule.key);
    }

    let stale: Vec<ViewKey> = applied.difference(&desired).copied().collect();
    for key in stale {
        maps.remove(key)
            .map_err(|error| format!("remove stale view rule {key}: {error}"))?;
        applied.remove(&key);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use doggy_dns_basic::view::ViewConfig;
    use std::collections::HashMap;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Op {
        Insert(ViewKey),
        Remove(ViewKey),
    }

    struct FakeTries {
        entries: HashMap<ViewKey, u32>,
        ops: Vec<Op>,
        fail_next_insert: bool,
        fail_next_remove: Option<ViewKey>,
    }

    impl FakeTries {
        fn new() -> Self {
            Self {
                entries: HashMap::new(),
                ops: Vec::new(),
                fail_next_insert: false,
                fail_next_remove: None,
            }
        }
    }

    impl ViewMap for FakeTries {
        fn insert(&mut self, key: ViewKey, value: u32) -> Result<(), String> {
            if core::mem::take(&mut self.fail_next_insert) {
                return Err("injected insert failure".to_string());
            }
            self.ops.push(Op::Insert(key));
            self.entries.insert(key, value);
            Ok(())
        }

        fn remove(&mut self, key: ViewKey) -> Result<(), String> {
            if self.fail_next_remove.take() == Some(key) {
                return Err("injected remove failure".to_string());
            }
            if self.entries.remove(&key).is_none() {
                return Err("key not present".to_string());
            }
            self.ops.push(Op::Remove(key));
            Ok(())
        }
    }

    fn catalog(rules: &[(&str, &[&str])]) -> ViewCatalog {
        let views: Vec<ViewConfig> = rules
            .iter()
            .map(|(name, clients)| ViewConfig {
                name: (*name).to_string(),
                match_clients: clients.iter().map(|c| (*c).to_string()).collect(),
            })
            .collect();
        ViewCatalog::compile(&views).expect("compile catalog")
    }

    fn apply(
        tries: &mut FakeTries,
        applied: &mut HashSet<ViewKey>,
        catalog: &ViewCatalog,
    ) -> Result<(), String> {
        apply_replacement(tries, applied, &plan_catalog(catalog))
    }

    #[test]
    fn replacement_inserts_every_new_rule_before_deleting_stale_keys() {
        let mut tries = FakeTries::new();
        let mut applied = HashSet::new();
        let old = catalog(&[("metro", &["10.0.0.0/8", "192.168.0.0/16"])]);
        apply(&mut tries, &mut applied, &old).expect("seed");
        let old_keys: HashSet<ViewKey> = applied.clone();
        tries.ops.clear();

        let new = catalog(&[
            ("city", &["10.0.0.0/8"]),
            ("branch", &["172.16.0.0/12", "2001:db8::/32"]),
        ]);
        apply(&mut tries, &mut applied, &new).expect("replace");

        // Every insert (including the rule whose view id changed in place)
        // precedes the stale deletions.
        let first_remove = tries
            .ops
            .iter()
            .position(|op| matches!(op, Op::Remove(_)))
            .unwrap_or(tries.ops.len());
        assert!(
            tries.ops[..first_remove]
                .iter()
                .all(|op| matches!(op, Op::Insert(_))),
            "inserts and removals must not interleave: {:?}",
            tries.ops
        );
        let inserted: Vec<ViewKey> = tries.ops[..first_remove]
            .iter()
            .filter_map(|op| match op {
                Op::Insert(key) => Some(*key),
                Op::Remove(_) => None,
            })
            .collect();
        assert_eq!(
            inserted.len(),
            new.rules().count(),
            "every new rule is inserted before any removal: {:?}",
            tries.ops
        );

        let new_keys: HashMap<ViewKey, u32> = plan_catalog(&new)
            .into_iter()
            .map(|rule| (rule.key, rule.value))
            .collect();
        assert_eq!(
            tries.entries, new_keys,
            "final table is exactly the catalog"
        );
        assert_eq!(applied, new_keys.keys().copied().collect::<HashSet<_>>());

        // The overlapping /8 key is updated in place; the old /16 is gone.
        assert!(
            old_keys.iter().any(|key| !new_keys.contains_key(key)),
            "the fixture must drop at least one old key"
        );
        assert!(tries.entries.values().all(|id| *id != 0));
    }

    #[test]
    fn empty_catalog_removes_every_applied_key() {
        let mut tries = FakeTries::new();
        let mut applied = HashSet::new();
        let old = catalog(&[("metro", &["10.0.0.0/8", "fd00::/8"])]);
        apply(&mut tries, &mut applied, &old).expect("seed");
        apply(&mut tries, &mut applied, &ViewCatalog::empty()).expect("clear");
        assert!(tries.entries.is_empty());
        assert!(applied.is_empty());
    }

    #[test]
    fn failed_insert_leaves_no_removal_and_retries_cleanly() {
        let mut tries = FakeTries::new();
        let mut applied = HashSet::new();
        let old = catalog(&[("metro", &["10.0.0.0/8", "192.168.0.0/16"])]);
        apply(&mut tries, &mut applied, &old).expect("seed");
        tries.ops.clear();

        let new = catalog(&[("city", &["192.168.0.0/16", "172.16.0.0/12"])]);
        tries.fail_next_insert = true;
        let err = apply(&mut tries, &mut applied, &new).expect_err("injected failure");
        assert!(err.contains("insert view rule 1/2"), "{err}");
        assert!(
            !tries.ops.iter().any(|op| matches!(op, Op::Remove(_))),
            "a failed insert must not delete any old rule: {:?}",
            tries.ops
        );

        apply(&mut tries, &mut applied, &new).expect("retry");
        let expected: HashMap<ViewKey, u32> = plan_catalog(&new)
            .into_iter()
            .map(|rule| (rule.key, rule.value))
            .collect();
        assert_eq!(tries.entries, expected);
        assert_eq!(applied, expected.keys().copied().collect());
    }

    #[test]
    fn failed_remove_is_retried_until_it_succeeds() {
        let mut tries = FakeTries::new();
        let mut applied = HashSet::new();
        let old = catalog(&[("metro", &["10.0.0.0/8", "192.168.0.0/16"])]);
        apply(&mut tries, &mut applied, &old).expect("seed");
        let stale_key = plan_catalog(&old)
            .into_iter()
            .find(|rule| {
                rule.key
                    == ViewKey::V4 {
                        prefix: 16,
                        address: [192, 168, 0, 0],
                    }
            })
            .expect("stale rule")
            .key;
        tries.fail_next_remove = Some(stale_key);

        let new = catalog(&[("city", &["10.0.0.0/8"])]);
        let err = apply(&mut tries, &mut applied, &new).expect_err("injected failure");
        assert!(
            err.contains("remove stale view rule 192.168.0.0/16"),
            "{err}"
        );
        assert!(applied.contains(&stale_key), "failed removal stays applied");

        // A retry must succeed: a failed removal stays in `applied` so the
        // retry attempts it again, while a successful removal drops it from
        // `applied` so later replacements do not remove it twice.
        apply(&mut tries, &mut applied, &new).expect("retry");
        let expected: HashMap<ViewKey, u32> = plan_catalog(&new)
            .into_iter()
            .map(|rule| (rule.key, rule.value))
            .collect();
        assert_eq!(tries.entries, expected);
        assert_eq!(applied, expected.keys().copied().collect());
    }
}
