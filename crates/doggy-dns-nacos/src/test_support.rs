//! Test and benchmark conveniences.
//!
//! These cannot be gated behind `#[cfg(test)]`: this crate's integration tests
//! (`authority_test`, `mapping_test`) and `benches/nacos_bench.rs` compile the
//! library without `cfg(test)`. The module is `#[doc(hidden)] pub` so those
//! targets can import `qname`/`instances` through the library path; a private
//! module's trait impls were already visible crate-wide, so exposing the module
//! adds only those functions, and `doc(hidden)` keeps them out of the documented
//! API.

use crate::authority::{CatalogAnswer, ServiceCatalog};
use crate::watcher::{CachedInstance, SubscriptionLedger};
use dashmap::DashMap;
use hickory_proto::rr::{LowerName, Name};
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;

/// A plain map is a catalog as well: the authority tests and benchmarks fill one
/// directly instead of standing up a Nacos client. Production always hands in
/// the watcher. The borrowed `&str` a query yields looks the name up without
/// building anything.
impl ServiceCatalog for DashMap<String, Vec<CachedInstance>> {
    async fn instances(&self, service: &str) -> CatalogAnswer {
        match self.get(service) {
            Some(entry) => CatalogAnswer::Instances(Arc::from(entry.value().as_slice())),
            None => CatalogAnswer::Unknown,
        }
    }
}

/// A query name as the authority receives it: case-folded by `LowerName`.
pub fn qname(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid test name"))
}

/// `ips` as cache instances.
pub fn instances(ips: &[&str]) -> Arc<[CachedInstance]> {
    ips.iter()
        .map(|ip| CachedInstance {
            ip: ip.parse().expect("test address"),
            weight: 1000,
            weighted: false,
        })
        .collect::<Vec<_>>()
        .into()
}

/// The watcher's subscription ledger without a Nacos client behind it.
///
/// The production query path arms a subscription by handing the ledger a
/// future to spawn; this probe drives that same code with a test future, so the
/// non-blocking and de-duplication rules can be checked without a registry.
pub struct SubscriptionProbe {
    ledger: SubscriptionLedger,
}

impl SubscriptionProbe {
    pub fn new() -> Self {
        Self {
            ledger: SubscriptionLedger::default(),
        }
    }

    /// Arm `service` exactly as the watcher does. Returns whether a new
    /// attempt was spawned.
    pub fn arm<F, E>(&self, service: &str, call: F) -> bool
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: std::fmt::Display + Send + 'static,
    {
        self.ledger.arm(service, || call)
    }

    pub fn is_subscribed(&self, service: &str) -> bool {
        self.ledger.contains(service)
    }

    pub fn is_in_flight(&self, service: &str) -> bool {
        self.ledger.is_in_flight(service)
    }

    pub fn subscribed_count(&self) -> usize {
        self.ledger.count()
    }
}

impl Default for SubscriptionProbe {
    fn default() -> Self {
        Self::new()
    }
}
