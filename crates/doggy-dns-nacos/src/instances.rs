use crate::authority::CatalogAnswer;
use nacos_sdk::api::naming::ServiceInstance;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

/// Simplified service instance for DNS resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedInstance {
    pub ip: IpAddr,
    /// Nacos instance weight in fixed 0.001 units, preserving fractional ratios.
    pub weight: u32,
    /// Whether this instance's metadata opts its service RRset into weighting.
    pub weighted: bool,
}

impl CachedInstance {
    /// Build a record source, rejecting an instance whose address is not an IP.
    ///
    /// Parsed once per query read instead of once per record, so an unparsable
    /// address is dropped before the family filter walks the list.
    pub fn from_service_instance(instance: &ServiceInstance) -> Option<Self> {
        match IpAddr::from_str(instance.ip()) {
            Ok(ip) => Some(Self {
                ip,
                weight: scaled_weight(instance.weight()),
                weighted: instance
                    .metadata()
                    .get("dns.weighted")
                    .is_some_and(|value| value == "true"),
            }),
            Err(e) => {
                tracing::warn!("skipping invalid IP '{}': {}", instance.ip(), e);
                None
            }
        }
    }
}

/// Convert Nacos's `f64` weight to fixed-point integer units. Positive weights
/// always keep at least one unit so fractional values cannot vanish; invalid
/// and non-positive weights become zero and never win selection.
fn scaled_weight(weight: f64) -> u32 {
    if !weight.is_finite() || weight <= 0.0 {
        return 0;
    }
    let scaled = (weight * 1000.0).round();
    if scaled <= 0.0 {
        1
    } else if scaled >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        scaled as u32
    }
}

/// The instances worth answering with: healthy and enabled addresses that
/// parse. When the snapshot has none, fall back to every parseable instance so
/// a transient all-unhealthy or all-disabled state keeps the service
/// resolvable instead of turning it into an empty answer. Unparsable addresses
/// are always dropped.
pub fn usable_instances(instances: &[ServiceInstance]) -> Arc<[CachedInstance]> {
    let mut healthy = Vec::with_capacity(instances.len());
    healthy.extend(
        instances
            .iter()
            .filter(|instance| instance.healthy() && instance.enabled())
            .filter_map(CachedInstance::from_service_instance),
    );
    if !healthy.is_empty() {
        return healthy.into();
    }
    // No healthy enabled address exists, so every parseable healthy enabled
    // entry was already tried and rejected above; parse only the rest to keep
    // the common path to one allocation and each invalid address logged once.
    let mut all = Vec::with_capacity(instances.len());
    all.extend(
        instances
            .iter()
            .filter(|instance| !(instance.healthy() && instance.enabled()))
            .filter_map(CachedInstance::from_service_instance),
    );
    if !all.is_empty() {
        tracing::debug!(
            count = all.len(),
            "nacos has no healthy enabled instance; falling back to all parseable instances"
        );
    }
    all.into()
}

/// What a list of instances can answer for `service`, if anything.
///
/// Some when the list holds at least one parseable address: healthy enabled
/// instances are preferred, and an all-unhealthy or all-disabled list falls
/// back to every parseable instance. The list carries no presence flag, so an
/// empty result cannot distinguish an unknown name from a known service with
/// no parseable address: both read as authoritative NXDOMAIN rather than
/// NODATA. A cache miss therefore stays a miss; the caller asks the server or
/// refuses, instead of turning absence into a negative answer.
pub fn cache_hit_of(service: &str, instances: &[ServiceInstance]) -> Option<CatalogAnswer> {
    let usable = usable_instances(instances);
    if usable.is_empty() {
        tracing::debug!("nacos has no usable instance of '{}'", service);
        return None;
    }
    Some(CatalogAnswer::Instances(usable))
}
