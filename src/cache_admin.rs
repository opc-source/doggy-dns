//! The cache admin the `flush_cache` tool calls: XDP purge seam, the plugins'
//! own cache layers (forward/native resolvers, a `sql` plugin's per-zone
//! caches, and a `recursive` plugin's response cache), and the in-process
//! refresh that overwrites XDP entries.

use async_trait::async_trait;
use doggy_dns_control::cache_control::{
    AnswerRecord, CacheAdmin, CacheAdminError, CacheFlushOutcome, RefreshedName,
};
use doggy_dns_control::server::FlushStrategy;
use doggy_dns_core::config::{DEFAULT_VIEW_ID, DEFAULT_VIEW_NAME};
use doggy_dns_core::handler::{DoggyDnsHandler, resolve_in_process};
use doggy_dns_plugin::CachePurge;
use hickory_server::proto::rr::{Name, RecordType};
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use tokio::task::JoinSet;

/// Upper bound on the names and `(name, type)` pairs one `flush_cache` call
/// may touch. Bound total work even on a control plane without a bearer
/// token. The refresh window separately limits concurrent resolutions.
const FLUSH_LIMIT: usize = 1024;

/// Purge seam over the XDP cache handle, implemented by `src/xdp/linux.rs`.
///
/// Defined here rather than in the XDP crate because only this binary knows
/// both the control plane's contract and the XDP map; the stub platform
/// implements nothing, so the admin simply has no XDP layer.
pub(crate) trait XdpCachePurge: Send + Sync {
    fn purge_names(&self, names: &[Name], record_types: &[RecordType]) -> Result<u64, String>;
    fn purge_all(&self) -> Result<u64, String>;
}

/// What the MCP `flush_cache` tool calls into.
struct Caches {
    /// `None` when the fast path is off or its map handle could not be
    /// duplicated; the other layers still flush.
    xdp: Option<Arc<dyn XdpCachePurge>>,
    /// Every plugin that keeps a response cache of its own, by label: the
    /// `native`/`forward` resolvers' hickory cache, the per-zone caches of a
    /// `sql` plugin and a `recursive` plugin's recursion cache are all just
    /// layers here. The recursion cache rebuilds on a whole-cache `clear` and
    /// declines the name-scoped one (`flushes_by_name` is `false`).
    layers: Vec<(String, Arc<dyn CachePurge>)>,
    /// Shared with the DNS runtime, so a refresh resolves through the same
    /// chain — and the same cache — queries use.
    handler: Arc<DoggyDnsHandler>,
    /// Resolutions and their XDP writes run on the DNS runtime, never on the
    /// single-threaded management runtime that serves the control plane.
    dns_handle: tokio::runtime::Handle,
}

pub(crate) fn build_cache_admin(
    xdp: Option<Arc<dyn XdpCachePurge>>,
    layers: Vec<(String, Arc<dyn CachePurge>)>,
    handler: Arc<DoggyDnsHandler>,
    dns_handle: tokio::runtime::Handle,
) -> Arc<dyn CacheAdmin> {
    Arc::new(Caches {
        xdp,
        layers,
        handler,
        dns_handle,
    })
}

/// Parse and de-duplicate the tool's string inputs, keeping the caller's order.
fn parse_inputs(
    names: &[String],
    record_types: &[String],
) -> Result<(Vec<Name>, Vec<RecordType>), CacheAdminError> {
    let mut parsed_names = Vec::with_capacity(names.len());
    let mut seen_names = HashSet::with_capacity(names.len());
    for raw in names {
        // `Name::from_str("")` parses as the root, which would silently turn an
        // empty string into a purge of `.`.
        if raw.is_empty() {
            return Err(CacheAdminError::Invalid(
                "name must not be empty".to_string(),
            ));
        }
        // The map key is a hash of the lowercased wire form and hickory
        // lowercases there, so the case a caller writes does not matter.
        let mut name = Name::from_str(raw)
            .map_err(|error| CacheAdminError::Invalid(format!("invalid name `{raw}`: {error}")))?;
        name.set_fqdn(true);
        if seen_names.insert(name.clone()) {
            parsed_names.push(name);
        }
    }
    let mut parsed_types = Vec::with_capacity(record_types.len());
    let mut seen_types = HashSet::with_capacity(record_types.len());
    for raw in record_types {
        let rtype = RecordType::from_str(raw).map_err(|error| {
            CacheAdminError::Invalid(format!("invalid record type `{raw}`: {error}"))
        })?;
        if seen_types.insert(rtype) {
            parsed_types.push(rtype);
        }
    }
    Ok((parsed_names, parsed_types))
}

/// Run one blocking map operation off the management runtime, naming the layer
/// in whatever it returns.
///
/// A full purge walks every key and issues one syscall per delete, and the map
/// handle is a mutex over a file descriptor, so running it inline would stall
/// the single-threaded management runtime the control plane, XDP polling and
/// shutdown orchestration all share. A panicked task has no count to report, so
/// it becomes a layer error like any other failure rather than unwinding the
/// tool call.
async fn purge_off_thread(
    xdp: Arc<dyn XdpCachePurge>,
    operation: impl FnOnce(&dyn XdpCachePurge) -> Result<u64, String> + Send + 'static,
) -> Result<u64, String> {
    match tokio::task::spawn_blocking(move || operation(&*xdp)).await {
        Ok(result) => result.map_err(|error| format!("xdp: {error}")),
        Err(error) => Err(format!("xdp: purge task failed: {error}")),
    }
}

impl Caches {
    fn ensure_layers(&self) -> Result<(), CacheAdminError> {
        if self.xdp.is_none() && self.layers.is_empty() {
            return Err(CacheAdminError::Internal(
                "no cache layer is configured (XDP disabled and no plugin with a response cache: \
                 forward, native, sql or recursive)"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Apply `clear_all` to every plugin cache layer off the management
    /// runtime, returning their labels in registration order.
    ///
    /// The layers hold resolver/zone caches whose clears take locks and walk
    /// entries; an untokened caller could otherwise stall the single-threaded
    /// management runtime that also drives the control plane, XDP polling and
    /// shutdown. A panicked task becomes a layer error like any other failure.
    async fn clear_all_layers(&self) -> Result<Vec<String>, CacheAdminError> {
        let layers: Vec<(String, Arc<dyn CachePurge>)> = self
            .layers
            .iter()
            .map(|(label, layer)| (label.clone(), Arc::clone(layer)))
            .collect();
        match tokio::task::spawn_blocking(move || {
            let mut labels = Vec::with_capacity(layers.len());
            for (label, layer) in &layers {
                layer.clear_all();
                labels.push(label.clone());
            }
            labels
        })
        .await
        {
            Ok(labels) => Ok(labels),
            Err(error) => Err(CacheAdminError::Internal(format!(
                "cache layer clear task failed: {error}"
            ))),
        }
    }

    /// Return only the layers actually cleared. A refresh lets SQL keep
    /// the selected view's previous answer until a replacement succeeds.
    ///
    /// Layers first: a miss in the window must not refill XDP from a cache
    /// this purge was meant to clear.
    async fn clear_layers(
        &self,
        refresh: bool,
        names: &[Name],
        record_types: &[RecordType],
    ) -> Result<Vec<String>, CacheAdminError> {
        let layers: Vec<(String, Arc<dyn CachePurge>)> = self
            .layers
            .iter()
            .map(|(label, layer)| (label.clone(), Arc::clone(layer)))
            .collect();
        let names = names.to_vec();
        let record_types = record_types.to_vec();
        match tokio::task::spawn_blocking(move || {
            let mut labels = Vec::with_capacity(layers.len());
            for (label, layer) in &layers {
                // A recursion cache is dropped whole: a targeted flush would
                // cold-start it, so the layer only answers `clear all`.
                if !layer.flushes_by_name() || (refresh && !layer.clear_before_refresh()) {
                    continue;
                }
                for name in &names {
                    layer.clear_name(name, &record_types);
                }
                labels.push(label.clone());
            }
            labels
        })
        .await
        {
            Ok(labels) => Ok(labels),
            Err(error) => Err(CacheAdminError::Internal(format!(
                "cache layer clear task failed: {error}"
            ))),
        }
    }

    /// Resolve a bounded window of (name, type) pairs and return the
    /// outcomes in the caller's order. A task that panicked has nothing to
    /// report, so its slot stays empty and its failure joins the errors.
    ///
    /// `view` is the already-resolved view the entry belongs to: the synthetic
    /// request's source is loopback, so without it the resolution would select
    /// whatever view that address falls into rather than the one the entry was
    /// written for.
    async fn refresh(
        &self,
        names: &[Name],
        record_types: &[RecordType],
        view: u32,
        errors: &mut Vec<String>,
    ) -> Vec<RefreshedName> {
        const WINDOW: usize = 16;
        let mut jobs = JoinSet::new();
        let mut slots: Vec<Option<RefreshedName>> = vec![None; names.len() * record_types.len()];
        let mut pending =
            (0..names.len()).flat_map(|i| (0..record_types.len()).map(move |j| (i, j)));
        loop {
            for (i, j) in pending.by_ref().take(WINDOW - jobs.len()) {
                let handler = Arc::clone(&self.handler);
                let name = names[i].clone();
                let rtype = record_types[j];
                jobs.spawn_on(
                    async move {
                        let lookup = resolve_in_process(&handler, &name, rtype, Some(view));
                        ((i, j), doggy_dns_sql::refresh_lookup(lookup).await)
                    },
                    &self.dns_handle,
                );
            }
            let Some(joined) = jobs.join_next().await else {
                break;
            };
            match joined {
                Ok(((i, j), resolution)) => {
                    let status = resolution.status().into_owned();
                    let records: Vec<AnswerRecord> = resolution
                        .answers
                        .iter()
                        .map(|record| AnswerRecord {
                            name: record.name.to_string(),
                            record_type: record.record_type().to_string(),
                            ttl: record.ttl,
                            data: record.data.to_string(),
                        })
                        .collect();
                    let answers = u16::try_from(records.len()).unwrap_or(u16::MAX);
                    slots[i * record_types.len() + j] = Some(RefreshedName {
                        name: names[i].to_string(),
                        record_type: record_types[j].to_string(),
                        status,
                        answers,
                        records,
                    });
                }
                Err(error) => errors.push(format!("refresh task failed: {error}")),
            }
        }
        let mut refreshed = Vec::with_capacity(slots.len());
        refreshed.extend(slots.into_iter().flatten());
        refreshed
    }
}

/// Bound one `flush_cache` call's names and `(name, type)` pairs before any
/// layer work starts. De-duplication has already run by the time this is called.
fn check_flush_limit(
    strategy: FlushStrategy,
    name_count: usize,
    record_type_count: usize,
) -> Result<(), CacheAdminError> {
    let pairs = name_count.saturating_mul(record_type_count);
    if pairs > FLUSH_LIMIT {
        let subject = match strategy {
            FlushStrategy::Refresh => format!("refresh would schedule {pairs} resolutions"),
            FlushStrategy::Clear => format!("clear would touch {pairs} name/type pairs"),
        };
        return Err(CacheAdminError::Invalid(format!(
            "{subject} (names × record_types); at most {FLUSH_LIMIT} are allowed"
        )));
    }
    if name_count > FLUSH_LIMIT {
        let action = match strategy {
            FlushStrategy::Refresh => "refresh",
            FlushStrategy::Clear => "clear",
        };
        return Err(CacheAdminError::Invalid(format!(
            "{action} would cover {name_count} names; at most {FLUSH_LIMIT} are allowed"
        )));
    }
    Ok(())
}

#[async_trait]
impl CacheAdmin for Caches {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError> {
        self.ensure_layers()?;
        let resolvers_flushed = self.clear_all_layers().await?;
        let xdp_entries_removed = match &self.xdp {
            Some(xdp) => Some(
                purge_off_thread(Arc::clone(xdp), |xdp: &dyn XdpCachePurge| xdp.purge_all())
                    .await
                    .map_err(CacheAdminError::Internal)?,
            ),
            None => None,
        };
        Ok(CacheFlushOutcome {
            strategy: FlushStrategy::Clear,
            record_types: Vec::new(),
            // A full purge touches no view.
            view: None,
            xdp_entries_removed,
            resolvers_flushed,
            refreshed: Vec::new(),
        })
    }

    async fn flush_names(
        &self,
        names: &[String],
        record_types: &[String],
        strategy: FlushStrategy,
        view: Option<&str>,
    ) -> Result<CacheFlushOutcome, CacheAdminError> {
        let (names, record_types) = parse_inputs(names, record_types)?;
        // The catalog only holds declared views, so `default` (the reserved
        // one) is absent from it and has to be admitted explicitly; anything
        // else the catalog does not know is a caller error, not a silent
        // fallback. Checked before the layer set: a bad argument is the
        // caller's fault even on a node that has nothing to purge.
        if let Some(view) = view
            && view != DEFAULT_VIEW_NAME
            && self.handler.view_id(view).is_none()
        {
            return Err(CacheAdminError::Invalid(format!("unknown view `{view}`")));
        }
        doggy_dns_control::cache_control::validate_flush_view(strategy, view, false)
            .map_err(CacheAdminError::Invalid)?;
        self.ensure_layers()?;
        // An omitted view means the reserved `default`, not "whatever view the
        // synthetic loopback source falls into": the refresh always names one,
        // so a view whose `match_clients` covers loopback cannot capture an
        // entry the call meant for `default`. The outcome echoes this same
        // value, so the report cannot disagree with where the entries went.
        let refresh_view = view.unwrap_or(DEFAULT_VIEW_NAME);
        let refresh_view_id = if refresh_view == DEFAULT_VIEW_NAME {
            DEFAULT_VIEW_ID
        } else {
            self.handler
                .view_id(refresh_view)
                .expect("the view name was validated above")
        };
        check_flush_limit(strategy, names.len(), record_types.len())?;
        let mut errors = Vec::new();
        let resolvers_flushed = self
            .clear_layers(
                matches!(strategy, FlushStrategy::Refresh),
                &names,
                &record_types,
            )
            .await?;
        let (xdp_entries_removed, refreshed) = match strategy {
            FlushStrategy::Clear => {
                let removed = match &self.xdp {
                    Some(xdp) => {
                        let record_types = record_types.clone();
                        Some(
                            purge_off_thread(Arc::clone(xdp), move |xdp: &dyn XdpCachePurge| {
                                xdp.purge_names(&names, &record_types)
                            })
                            .await
                            .map_err(CacheAdminError::Internal)?,
                        )
                    }
                    None => None,
                };
                (removed, Vec::new())
            }
            // Refresh re-resolves through the handler pipeline, which
            // repopulates the plugin caches and overwrites the plain XDP entry;
            // an EDNS entry (whose synthetic query has no OPT) lives out its
            // own deadline.
            FlushStrategy::Refresh => {
                let refreshed = self
                    .refresh(&names, &record_types, refresh_view_id, &mut errors)
                    .await;
                (None, refreshed)
            }
        };
        if !errors.is_empty() {
            return Err(CacheAdminError::Internal(errors.join("; ")));
        }
        // A refresh reports the view it resolved through, which is the default
        // one when the call named none; clear has no view to report.
        let view = (strategy == FlushStrategy::Refresh).then(|| refresh_view.to_string());
        Ok(CacheFlushOutcome {
            strategy,
            record_types: record_types.iter().map(ToString::to_string).collect(),
            view,
            xdp_entries_removed,
            resolvers_flushed,
            refreshed,
        })
    }
}
