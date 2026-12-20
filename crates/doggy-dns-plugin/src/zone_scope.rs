//! Zone scopes: the label-suffix filter used by zone-owning and scoped
//! resolver authorities.
//!
//! The owner still decides what it answers; the scope only keeps a query for
//! another zone from reaching it. An empty set is the every-name spelling.

use hickory_proto::rr::LowerName;

/// A configured set of zone origins.
///
/// Matching is a label suffix (`zone_of`), never a string suffix, so
/// `evil-example.com.` does not match `example.com.`. An empty set matches every
/// name; `longest_match` on it returns `None`.
#[derive(Debug, Clone, Default)]
pub struct ZoneSet {
    zones: Vec<LowerName>,
}

impl ZoneSet {
    pub fn new(zones: Vec<LowerName>) -> Self {
        Self { zones }
    }

    pub fn is_empty(&self) -> bool {
        self.zones.is_empty()
    }

    /// Whether this entry claims `name`. An empty set claims every name.
    pub fn contains(&self, name: &LowerName) -> bool {
        self.zones.is_empty() || self.zones.iter().any(|zone| zone.zone_of(name))
    }

    /// The most specific configured zone that owns `name`.
    pub fn longest_match(&self, name: &LowerName) -> Option<&LowerName> {
        self.zones
            .iter()
            .filter(|zone| zone.zone_of(name))
            .max_by_key(|zone| zone.num_labels())
    }
}
