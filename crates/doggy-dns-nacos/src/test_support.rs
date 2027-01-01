//! Test and benchmark conveniences.
//!
//! These cannot be gated behind `#[cfg(test)]`: this crate's integration tests
//! (`authority_test`, `mapping_test`) and `benches/nacos_bench.rs` compile the
//! library without `cfg(test)`. The module is `#[doc(hidden)] pub` so those
//! targets can import `qname`/`instances`/`TestCatalog` through the library
//! path; `doc(hidden)` keeps them out of the documented API.

use crate::authority::{CatalogAnswer, CatalogPeek, ServiceCatalog};
use crate::watcher::{CachedInstance, SubscriptionLedger};
use hickory_proto::rr::{LowerName, Name};
use std::collections::HashMap;
use std::future::Future;
use std::str::FromStr;
use std::sync::{Arc, RwLock};

/// An in-memory catalog for authority tests and benchmarks that fill instances
/// directly instead of standing up a Nacos client. Production always hands in
/// the watcher. A query looks the name up without building anything; keeping
/// this type inside the crate avoids a production dependency on a concurrent
/// map for test-only support.
#[derive(Default)]
pub struct TestCatalog {
    entries: RwLock<HashMap<String, Vec<CachedInstance>>>,
}

impl TestCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, service: impl Into<String>, instances: Vec<CachedInstance>) {
        self.entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(service.into(), instances);
    }
}

impl ServiceCatalog for TestCatalog {
    async fn instances(&self, service: &str) -> CatalogAnswer {
        match self
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(service)
        {
            Some(instances) => CatalogAnswer::Instances(Arc::from(instances.as_slice())),
            None => CatalogAnswer::Unknown,
        }
    }

    async fn peek(&self, service: &str) -> CatalogPeek {
        CatalogPeek::Cached(self.instances(service).await)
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
