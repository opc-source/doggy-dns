//! Zone scopes: the label-suffix filter used by zone-owning and scoped
//! resolver authorities.
//!
//! The owner still decides what it answers; the scope only keeps a query for
//! another zone from reaching it. An empty set is the every-name spelling.

use hickory_proto::rr::LowerName;
use std::collections::HashMap;

#[derive(Debug, Clone)]
struct ZoneNode<T> {
    children: HashMap<Vec<u8>, ZoneNode<T>>,
    entry: Option<(LowerName, T)>,
}

impl<T> Default for ZoneNode<T> {
    fn default() -> Self {
        Self {
            children: HashMap::new(),
            entry: None,
        }
    }
}

/// A reversed-label trie over zone origins.
///
/// A lookup walks the query's labels from the root and keeps the deepest
/// configured node, so matching costs one hash probe per label and allocates
/// nothing. Root (`.`) is the trie's root entry and matches every name.
#[derive(Debug, Clone)]
pub struct ZoneIndex<T> {
    root: ZoneNode<T>,
}

impl<T> Default for ZoneIndex<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> ZoneIndex<T> {
    pub fn new() -> Self {
        Self {
            root: ZoneNode::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.root.entry.is_none() && self.root.children.is_empty()
    }

    /// Insert `origin`, returning the previous value for the same origin.
    pub fn insert(&mut self, origin: &LowerName, value: T) -> Option<T> {
        let mut node = &mut self.root;
        for label in origin.iter().rev() {
            node = node.children.entry(label.to_vec()).or_default();
        }
        node.entry
            .replace((origin.clone(), value))
            .map(|(_, previous)| previous)
    }

    /// Remove `origin`, returning its value when it was present.
    pub fn remove(&mut self, origin: &LowerName) -> Option<T> {
        let labels: Vec<&[u8]> = origin.iter().rev().collect();
        remove_node(&mut self.root, &labels)
    }

    /// The most specific configured origin that owns `name`, with its value.
    pub fn longest_match(&self, name: &LowerName) -> Option<(&LowerName, &T)> {
        let mut node = &self.root;
        let mut best = node.entry.as_ref();
        for label in name.iter().rev() {
            let Some(child) = node.children.get(label) else {
                break;
            };
            node = child;
            if let Some(entry) = &node.entry {
                best = Some(entry);
            }
        }
        best.map(|(origin, value)| (origin, value))
    }
}

fn remove_node<T>(node: &mut ZoneNode<T>, labels: &[&[u8]]) -> Option<T> {
    let Some((label, rest)) = labels.split_first() else {
        return node.entry.take().map(|(_, value)| value);
    };
    let child = node.children.get_mut(*label)?;
    let removed = remove_node(child, rest);
    if removed.is_some() && child.entry.is_none() && child.children.is_empty() {
        node.children.remove(*label);
    }
    removed
}

/// A configured set of zone origins.
///
/// Matching is a label suffix (`zone_of`), never a string suffix, so
/// `evil-example.com.` does not match `example.com.`. An empty set matches every
/// name; `longest_match` on it returns `None`.
#[derive(Debug, Clone, Default)]
pub struct ZoneSet {
    zones: ZoneIndex<()>,
}

impl ZoneSet {
    pub fn new(zones: Vec<LowerName>) -> Self {
        let mut index = ZoneIndex::new();
        for zone in zones {
            index.insert(&zone, ());
        }
        Self { zones: index }
    }

    /// Whether this entry claims `name`. An empty set claims every name.
    pub fn contains(&self, name: &LowerName) -> bool {
        self.zones.is_empty() || self.zones.longest_match(name).is_some()
    }

    /// The most specific configured zone that owns `name`.
    pub fn longest_match(&self, name: &LowerName) -> Option<&LowerName> {
        self.zones.longest_match(name).map(|(origin, _)| origin)
    }
}
