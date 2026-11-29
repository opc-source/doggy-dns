use crate::authority::CatalogAnswer;
use nacos_sdk::api::naming::ServiceInstance;
use std::net::IpAddr;
use std::str::FromStr;

/// Simplified service instance for DNS resolution.
#[derive(Debug, Clone)]
pub struct CachedInstance {
    pub ip: IpAddr,
    pub port: i32,
    pub healthy: bool,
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
                port: instance.port(),
                healthy: instance.healthy(),
            }),
            Err(e) => {
                tracing::warn!("skipping invalid IP '{}': {}", instance.ip(), e);
                None
            }
        }
    }
}

/// The instances worth answering with: healthy, enabled, and carrying an address
/// that parses. The client keeps instances this resolver cannot use; they are
/// dropped when a query reads the list.
pub fn usable_instances(instances: &[ServiceInstance]) -> Vec<CachedInstance> {
    // The filter drops entries, so the hint over-allocates for a list with
    // unhealthy ones — still one allocation instead of the 0→4→8→16 regrowth
    // a bare `collect` pays on a ten-instance service.
    let mut usable = Vec::with_capacity(instances.len());
    usable.extend(
        instances
            .iter()
            .filter(|instance| instance.healthy() && instance.enabled())
            .filter_map(CachedInstance::from_service_instance),
    );
    usable
}

/// What a list of instances can answer for `service`, if anything.
///
/// Some only when the list holds an instance worth serving. The list carries no
/// presence flag, so an empty result cannot distinguish an unknown name from a
/// known service with nothing healthy: both would read as authoritative NXDOMAIN
/// rather than NODATA. A cache miss therefore stays a miss; the caller asks the
/// server or refuses, instead of turning absence into a negative answer.
pub fn cache_hit_of(service: &str, instances: &[ServiceInstance]) -> Option<CatalogAnswer> {
    let usable = usable_instances(instances);
    if usable.is_empty() {
        tracing::debug!("nacos has no usable instance of '{}'", service);
        return None;
    }
    Some(CatalogAnswer::Instances(usable))
}
