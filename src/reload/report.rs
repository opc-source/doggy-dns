//! Redacted field/cache report helpers for dry-run reload planning.

use doggy_dns_control::reload_control::{PlannedChange, ReloadOutcome};
use doggy_dns_core::config::{
    DoggyDnsConfig, ForwardPluginConfig, NacosPluginConfig, NativePluginConfig, PluginConfig,
    RecursivePluginConfig, SqlPluginConfig,
};
use std::collections::HashMap;

use super::plan::{Plan, enabled, reloadable_fields, replaceable};

pub(super) fn outcome(result: &str, generation: u64, message: Option<String>) -> ReloadOutcome {
    ReloadOutcome {
        result: result.to_string(),
        dry_run: true,
        generation,
        changes: Vec::new(),
        restart_required: Vec::new(),
        message,
    }
}

/// Every field of every plugin kind, listed without `..`: adding a field to a
/// config struct breaks this and forces the diff list below to be updated.
fn check_plugin_fields_are_tracked(config: &PluginConfig) {
    match config {
        PluginConfig::Nacos(NacosPluginConfig {
            name: _,
            enabled: _,
            authoritative: _,
            server_addr: _,
            namespace: _,
            group: _,
            service_pattern: _,
            max_subscriptions: _,
            nameservers: _,
            max_ttl: _,
            zones: _,
        }) => {}
        PluginConfig::Native(NativePluginConfig {
            name: _,
            enabled: _,
            authoritative: _,
            cache_size: _,
            min_ttl: _,
            max_ttl: _,
            zones: _,
        }) => {}
        PluginConfig::Forward(ForwardPluginConfig {
            name: _,
            enabled: _,
            authoritative: _,
            cache_size: _,
            min_ttl: _,
            max_ttl: _,
            upstream: _,
            zones: _,
        }) => {}
        PluginConfig::Sql(SqlPluginConfig {
            name: _,
            enabled: _,
            authoritative: _,
            zones: _,
            database_url: _,
            any: _,
            metadata_refresh_interval_secs: _,
            query_timeout_secs: _,
            max_connections: _,
            max_inflight_lookups: _,
            max_cache_bytes: _,
            max_stale_secs: _,
            min_cache_ttl_secs: _,
            negative_cache_ttl_secs: _,
            cache_size: _,
        }) => {}
        PluginConfig::Recursive(RecursivePluginConfig {
            name: _,
            enabled: _,
            authoritative: _,
            zones: _,
            roots: _,
            case_randomization: _,
            worker_threads: _,
            cache_size: _,
            min_ttl: _,
            max_ttl: _,
            max_inflight_lookups: _,
        }) => {}
    }
}

fn changed_plugin_fields(old: &PluginConfig, new: &PluginConfig) -> Vec<String> {
    check_plugin_fields_are_tracked(old);
    check_plugin_fields_are_tracked(new);
    macro_rules! diff {
        ($old:expr, $new:expr, $($field:ident),* $(,)?) => {{
            let mut fields = Vec::new();
            $(
                if $old.$field != $new.$field {
                    fields.push(stringify!($field).to_string());
                }
            )*
            fields
        }};
    }
    match (old, new) {
        (PluginConfig::Nacos(old), PluginConfig::Nacos(new)) => diff!(
            old,
            new,
            enabled,
            authoritative,
            server_addr,
            namespace,
            group,
            service_pattern,
            max_subscriptions,
            nameservers,
            max_ttl,
            zones,
        ),
        (PluginConfig::Native(old), PluginConfig::Native(new)) => diff!(
            old,
            new,
            enabled,
            authoritative,
            cache_size,
            min_ttl,
            max_ttl,
            zones,
        ),
        (PluginConfig::Forward(old), PluginConfig::Forward(new)) => diff!(
            old,
            new,
            enabled,
            authoritative,
            cache_size,
            min_ttl,
            max_ttl,
            upstream,
            zones,
        ),
        (PluginConfig::Sql(old), PluginConfig::Sql(new)) => diff!(
            old,
            new,
            enabled,
            authoritative,
            cache_size,
            database_url,
            any,
            zones,
            metadata_refresh_interval_secs,
            query_timeout_secs,
            max_connections,
            max_inflight_lookups,
            max_cache_bytes,
            max_stale_secs,
            min_cache_ttl_secs,
            negative_cache_ttl_secs,
        ),
        (PluginConfig::Recursive(old), PluginConfig::Recursive(new)) => diff!(
            old,
            new,
            enabled,
            authoritative,
            cache_size,
            min_ttl,
            max_ttl,
            roots,
            case_randomization,
            worker_threads,
            zones,
            max_inflight_lookups,
        ),
        _ => vec!["kind".to_string()],
    }
}

fn global_change_fields(old: &DoggyDnsConfig, next: &DoggyDnsConfig) -> Vec<String> {
    let mut fields = Vec::new();
    if old.response.rotate_answers != next.response.rotate_answers {
        fields.push("response.rotate_answers".to_string());
    }
    if old.middleware.logging != next.middleware.logging {
        fields.push("middleware.logging".to_string());
    }
    if old.acl != next.acl {
        fields.push("acl".to_string());
    }
    if old.rrl != next.rrl {
        fields.push("rrl".to_string());
    }
    if old.views != next.views {
        fields.push("views".to_string());
    }
    fields
}

pub(super) fn restart_reasons(old: &DoggyDnsConfig, next: &DoggyDnsConfig) -> Vec<String> {
    let mut reasons = Vec::new();
    let mut server = Vec::new();
    if old.server.listen_addr != next.server.listen_addr {
        server.push("server.listen_addr");
    }
    if old.server.port != next.server.port {
        server.push("server.port");
    }
    if old.server.tcp_timeout != next.server.tcp_timeout {
        server.push("server.tcp_timeout");
    }
    if old.server.shutdown_timeout != next.server.shutdown_timeout {
        server.push("server.shutdown_timeout");
    }
    if old.server.worker_threads != next.server.worker_threads {
        server.push("server.worker_threads");
    }
    if old.server.reuseport_listen_num != next.server.reuseport_listen_num {
        server.push("server.reuseport_listen_num");
    }
    if old.server.cpu_affinity != next.server.cpu_affinity {
        server.push("server.cpu_affinity");
    }
    if old.server.tls != next.server.tls {
        server.push("server.tls");
    }
    if old.server.https != next.server.https {
        server.push("server.https");
    }
    reasons.extend(server.into_iter().map(str::to_string));
    if old.delivery != next.delivery {
        reasons.push("config".to_string());
    }
    if old.observability != next.observability {
        let log_format_changed = old.observability.log_format != next.observability.log_format;
        if log_format_changed {
            reasons.push("observability.log_format".to_string());
        }
        let mut comparable = next.observability.clone();
        comparable.log_format = old.observability.log_format.clone();
        if old.observability != comparable {
            reasons.push("observability".to_string());
        }
    }
    if old.xdp != next.xdp {
        reasons.push("xdp".to_string());
    }
    if old.control != next.control {
        reasons.push("control".to_string());
    }
    let old_enabled: HashMap<_, _> = enabled(old).map(|p| (p.name(), p)).collect();
    let new_enabled: HashMap<_, _> = enabled(next).map(|p| (p.name(), p)).collect();
    let mut names: Vec<&str> = old_enabled
        .keys()
        .chain(new_enabled.keys())
        .copied()
        .collect();
    names.sort();
    names.dedup();
    for name in names {
        match (old_enabled.get(name), new_enabled.get(name)) {
            (Some(old_plugin), Some(new_plugin)) => {
                if old_plugin.kind() != new_plugin.kind() {
                    if !(replaceable(old_plugin) && replaceable(new_plugin)) {
                        reasons.push(format!("plugins.{name}.kind"));
                    }
                    continue;
                }
                let Some(allowed) = reloadable_fields(&new_plugin.kind()) else {
                    continue;
                };
                let fields = changed_plugin_fields(old_plugin, new_plugin);
                for field in fields {
                    if !allowed.contains(&field.as_str()) {
                        reasons.push(format!("plugins.{name}.{field}"));
                    }
                }
            }
            (Some(old_plugin), None) => {
                if !replaceable(old_plugin) {
                    reasons.push(format!("plugins.{name}"));
                }
            }
            (None, Some(new_plugin)) => {
                if !replaceable(new_plugin) {
                    reasons.push(format!("plugins.{name}"));
                }
            }
            (None, None) => {}
        }
    }
    reasons
}

pub(super) fn describe_changes(
    old: &DoggyDnsConfig,
    next: &DoggyDnsConfig,
    plan: &Plan,
) -> Vec<PlannedChange> {
    let mut changes = Vec::new();
    let old_enabled: HashMap<_, _> = enabled(old).map(|p| (p.name(), p)).collect();
    let new_enabled: HashMap<_, _> = enabled(next).map(|p| (p.name(), p)).collect();
    let old_order: Vec<&str> = enabled(old).map(|p| p.name()).collect();
    let new_order: Vec<&str> = enabled(next).map(|p| p.name()).collect();
    if old_order != new_order
        && old_order.iter().all(|n| new_order.contains(n))
        && old_order.len() == new_order.len()
    {
        changes.push(PlannedChange {
            plugin: "chain".to_string(),
            kind: "order".to_string(),
            action: "reorder".to_string(),
            fields: vec!["order".to_string()],
            cache: "preserved".to_string(),
        });
    }
    let mut names: Vec<&str> = old_enabled
        .keys()
        .chain(new_enabled.keys())
        .copied()
        .collect();
    names.sort();
    names.dedup();
    for name in names {
        match (old_enabled.get(name), new_enabled.get(name)) {
            (Some(old_plugin), Some(new_plugin)) => {
                if old_plugin.kind() != new_plugin.kind() {
                    changes.push(PlannedChange {
                        plugin: name.to_string(),
                        kind: new_plugin.kind().as_str().to_string(),
                        action: "replace".to_string(),
                        fields: vec!["kind".to_string()],
                        cache: "cleared".to_string(),
                    });
                } else {
                    let fields = changed_plugin_fields(old_plugin, new_plugin);
                    if !fields.is_empty() {
                        let reused = plan.resources.contains_key(name);
                        changes.push(PlannedChange {
                            plugin: name.to_string(),
                            kind: new_plugin.kind().as_str().to_string(),
                            action: if reused { "update" } else { "replace" }.to_string(),
                            fields,
                            cache: if reused { "preserved" } else { "cleared" }.to_string(),
                        });
                    }
                }
            }
            (Some(old_plugin), None) => {
                let disabled = next
                    .plugins
                    .iter()
                    .any(|plugin| plugin.name() == name && !plugin.enabled());
                changes.push(PlannedChange {
                    plugin: name.to_string(),
                    kind: old_plugin.kind().as_str().to_string(),
                    action: if disabled { "disable" } else { "remove" }.to_string(),
                    fields: Vec::new(),
                    cache: "dropped".to_string(),
                });
            }
            (None, Some(new_plugin)) => changes.push(PlannedChange {
                plugin: name.to_string(),
                kind: new_plugin.kind().as_str().to_string(),
                action: "add".to_string(),
                fields: Vec::new(),
                cache: "new".to_string(),
            }),
            (None, None) => {}
        }
    }
    let fields = global_change_fields(old, next);
    if !fields.is_empty() {
        changes.push(PlannedChange {
            plugin: "global".to_string(),
            kind: "config".to_string(),
            action: "update".to_string(),
            fields,
            cache: "preserved".to_string(),
        });
    }
    changes
}
