//! View catalog preparation over the loaded SQL zones.

use super::{Inner, METADATA_READ_TIMEOUT, SNAPSHOT_BUILD_TIMEOUT, ZoneHandler};
use crate::ZoneMetadata;
use crate::backend::sql_read_impl;
use crate::lazy::{LazyZoneHandler, SerialOrder};
use crate::snapshot::SnapshotZoneHandler;
use crate::source::ZoneSnapshot;
use doggy_dns_basic::view::ViewCatalog;
use hickory_proto::rr::LowerName;
use std::sync::Arc;
use tracing::warn;

sql_read_impl!(
    impl<DB> Inner<DB> {
        pub(crate) async fn prepare_views(
            &self,
            views: &ViewCatalog,
        ) -> anyhow::Result<PreparedViews> {
            let handlers: Vec<(LowerName, Arc<ZoneHandler>)> = self
                .routing
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .zones
                .iter()
                .map(|(origin, handler)| (origin.clone(), Arc::clone(handler)))
                .collect();
            enum PreparedOne {
                Lazy(Arc<LazyZoneHandler>, Option<ZoneMetadata>),
                Snapshot(Arc<SnapshotZoneHandler>, Option<ZoneSnapshot>),
            }
            // Bound the fan-out to the pool size so more zones than pooled
            // connections cannot queue on sqlx's acquire timeout before the
            // per-zone budget applies. Zones beyond one pool connection run in
            // waves; the caller's reload deadline bounds the whole call.
            let permits = Arc::new(tokio::sync::Semaphore::new(self.source.max_connections()));
            let prepared = handlers.into_iter().map(|(origin, handler)| {
                let permits = Arc::clone(&permits);
                async move {
                    let _permit = permits
                        .acquire()
                        .await
                        .map_err(|_| anyhow::anyhow!("view preparation cancelled"))?;
                    match handler.as_ref() {
                        ZoneHandler::Lazy(handler) => {
                            let metadata = tokio::time::timeout(
                                METADATA_READ_TIMEOUT,
                                self.source.metadata_for_views(&origin, views),
                            )
                            .await
                            .map_err(|_| {
                                anyhow::anyhow!("metadata read for a view change timed out")
                            })??;
                            Ok::<_, anyhow::Error>(PreparedOne::Lazy(Arc::clone(handler), metadata))
                        }
                        ZoneHandler::Snapshot(handler) => {
                            let snapshot = tokio::time::timeout(
                                SNAPSHOT_BUILD_TIMEOUT,
                                self.source.snapshot_for_views(&origin, views),
                            )
                            .await
                            .map_err(|_| {
                                anyhow::anyhow!("snapshot build for a view change timed out")
                            })??;
                            Ok::<_, anyhow::Error>(PreparedOne::Snapshot(
                                Arc::clone(handler),
                                snapshot,
                            ))
                        }
                    }
                }
            });
            let mut lazy = Vec::new();
            let mut lazy_handlers = Vec::new();
            let mut snapshots = Vec::new();
            for result in futures_util::future::join_all(prepared).await {
                match result? {
                    PreparedOne::Lazy(handler, metadata) => {
                        lazy_handlers.push(Arc::clone(&handler));
                        if let Some(metadata) = metadata {
                            lazy.push((handler, metadata));
                        }
                    }
                    PreparedOne::Snapshot(handler, Some(snapshot)) => {
                        snapshots.push((handler, snapshot));
                    }
                    PreparedOne::Snapshot(_, None) => {}
                }
            }
            let removed_views = self.views.load().removed_view_ids(views);
            Ok(PreparedViews {
                lazy,
                lazy_handlers,
                snapshots,
                removed_views,
            })
        }

        /// Clear backoff state for snapshot zones whose replacement installed a
        /// snapshot at the same served serial; a stale entry would schedule an
        /// unnecessary full rebuild once its backoff expires.
        pub(crate) fn clear_build_retries(&self, origins: &[LowerName]) {
            for origin in origins {
                self.build_retries.clear_build_retry(origin);
            }
        }
    }
);

/// Database data read against a candidate view catalog. Building it performs
/// the affected SQL reads without changing the live handlers; `commit` publishes
/// the data beside the new policy.
pub struct PreparedViews {
    lazy: Vec<(Arc<LazyZoneHandler>, ZoneMetadata)>,
    lazy_handlers: Vec<Arc<LazyZoneHandler>>,
    snapshots: Vec<(Arc<SnapshotZoneHandler>, ZoneSnapshot)>,
    removed_views: Vec<u32>,
}

impl PreparedViews {
    /// Publish the prepared data and return the snapshot origins it installed.
    pub fn commit(self) -> Vec<LowerName> {
        for handler in &self.lazy_handlers {
            handler.purge_views(&self.removed_views);
        }
        for (handler, metadata) in self.lazy {
            handler.apply_view_metadata(metadata);
        }
        let mut installed = Vec::new();
        for (handler, snapshot) in self.snapshots {
            let old = handler.serial();
            let new = snapshot.serial();
            match SerialOrder::compare(old, new) {
                SerialOrder::Older => warn!(
                    zone = %snapshot.origin(),
                    old,
                    new,
                    "zone serial went backwards; keeping the snapshot"
                ),
                SerialOrder::Incomparable => warn!(
                    zone = %snapshot.origin(),
                    old,
                    new,
                    "zone serial differs by 2^31; keeping the snapshot"
                ),
                SerialOrder::Same | SerialOrder::Newer => {
                    installed.push(snapshot.origin().clone());
                    handler.replace(snapshot);
                }
            }
        }
        installed
    }
}
