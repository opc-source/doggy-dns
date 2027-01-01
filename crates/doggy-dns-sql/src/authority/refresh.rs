//! Metadata rounds and snapshot rebuilds for [`Inner`], run by the poller.

mod plan;

use super::{Inner, ZoneHandler};
use crate::backend::sql_read_impl;
use crate::source::{is_invalid_zone, is_permanent_zone_error, is_signed_zone};
use crate::{LoadMode, ZoneMetadata};
use hickory_proto::rr::{LowerName, Name, SerialNumber};
use plan::{InstalledZone, RefreshPlan, plan_refresh};
use sqlx::Connection;
use std::cmp::Ordering as CmpOrdering;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::time::Duration;
use tracing::{info, warn};

/// A snapshot build collected by the metadata phase, run after it commits.
struct PendingBuild {
    origin: LowerName,
    previous: Option<Arc<ZoneHandler>>,
    /// The snapshot handler generation this build started against; a view
    /// reload that replaced the handler while the build ran makes it stale.
    previous_generation: Option<u64>,
    /// The metadata serial this build targets, for the retry backoff.
    serial: u32,
}

/// What one build left to do. `Settled` installed the snapshot, removed the
/// handler, or had nothing to do; `Permanent` keeps the old handler and the
/// serial's backoff applies (unrepresentable data, or a rejected same-serial
/// retry); `Retry` could not install because of a publish race and needs the
/// next poll without a failure backoff; `Failed` could not finish for this
/// zone, or for the connection the remaining builds would use.
enum BuildOutcome {
    Settled,
    Permanent,
    Retry(anyhow::Error),
    Failed {
        error: anyhow::Error,
        /// The connection cannot serve the remaining builds; the caller redials.
        connection_lost: bool,
    },
}

fn superseded_view_build_outcome(origin: &LowerName, replaced: bool) -> BuildOutcome {
    if replaced {
        warn!(zone = %origin, "discarding a snapshot build superseded by a view reload");
        return BuildOutcome::Settled;
    }
    warn!(zone = %origin, "deferring a snapshot build superseded by a view reload");
    BuildOutcome::Retry(anyhow::anyhow!(
        "snapshot build for {origin} was superseded by a view reload"
    ))
}

/// Why a round did not complete. A zone-local failure leaves the connection
/// usable, so the poll retries on it; only a lost connection is replaced.
pub(super) struct RefreshFailure {
    pub(super) error: anyhow::Error,
    /// The connection cannot serve the retry; the poll redials.
    pub(super) connection_lost: bool,
}

/// The metadata phase's result: the builds to run and the zone-local read
/// errors that make the round retry.
struct MetadataRound {
    pending: Vec<PendingBuild>,
    new_lazy: Vec<(LowerName, ZoneMetadata)>,
    failure: Option<anyhow::Error>,
    /// A pruned startup-unloaded origin no longer dilutes the lazy budgets.
    reclaim_shares: bool,
}

sql_read_impl!(
    impl<DB> Inner<DB> {
        /// Re-read every configured zone's metadata on `conn`. The metadata phase is
        /// one read transaction across every zone, so a writer committing between
        /// two zones cannot leave half the zones on the old serial. Snapshot builds
        /// then run one transaction each, so a long build does not hold that shared
        /// transaction open; each build checks the serial it actually read.
        ///
        /// A round that failed for any zone returns `Err`, even though the other
        /// zones were applied, the transaction committed and their builds ran: the
        /// caller keeps its probe baseline and retries the round, and a
        /// zone that has not been refreshed yet must not look like it has. A
        /// configured zone whose row is gone (`Ok(None)`) is a configuration
        /// problem, not a read failure, so it stays a warning.
        pub async fn refresh_metadata(&self, conn: &mut DB::Connection) -> anyhow::Result<()> {
            self.refresh(conn, None, None)
                .await
                .map_err(|failure| failure.error)
        }

        /// One refresh: a metadata transaction, then one read transaction per
        /// snapshot build. `refresh_round` bounds the phases separately; tests call
        /// `refresh_metadata` and get the same work without the budgets.
        pub(super) async fn refresh(
            &self,
            conn: &mut DB::Connection,
            metadata_timeout: Option<Duration>,
            build_timeout: Option<Duration>,
        ) -> Result<(), RefreshFailure> {
            // Only the metadata round and its lazy resharing need the barrier; a
            // snapshot build can outlast a reload's wait, and the handler
            // generation check discards a build a view reload already superseded.
            let round = {
                let _reload_guard = self.reload_barrier.lock().await;
                self.reload_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let metadata = self.apply_metadata_round(conn);
                match metadata_timeout {
                    Some(limit) => match tokio::time::timeout(limit, metadata).await {
                        Ok(round) => round,
                        Err(_) => {
                            self.mark_source_down();
                            self.reshard_pending_lazy();
                            return Err(RefreshFailure {
                                error: anyhow::anyhow!("metadata refresh timed out"),
                                connection_lost: true,
                            });
                        }
                    },
                    None => metadata.await,
                }
            };
            // A failed begin/commit left the connection unusable; the poll redials.
            let round = round.map_err(|error| RefreshFailure {
                error,
                connection_lost: true,
            })?;
            // Zone-local metadata errors still let the other zones' builds run; the
            // round reports them afterwards so the poll retries the same version.
            let mut failure = round.failure;
            let mut reclaim_shares = round.reclaim_shares;
            let mut connection_lost = false;
            let mut builds = round.pending.into_iter();
            while let Some(pending) = builds.next() {
                let origin = pending.origin.clone();
                let serial = pending.serial;
                let previous = pending.previous.clone();
                let build = self.build_snapshot(conn, pending, &mut reclaim_shares);
                let result = match build_timeout {
                    Some(limit) => match tokio::time::timeout(limit, build).await {
                        Ok(result) => result,
                        Err(_) => {
                            // The query future was dropped, but sqlx cannot interrupt
                            // the statement; the caller redials rather than reusing
                            // this connection for the remaining zones.
                            if let Some(handler) = previous.as_deref() {
                                handler.record_build_failure();
                            }
                            BuildOutcome::Failed {
                                error: anyhow::anyhow!("snapshot build for {origin} timed out"),
                                connection_lost: true,
                            }
                        }
                    },
                    None => build.await,
                };
                match result {
                    BuildOutcome::Settled => self.build_retries.clear_build_retry(&origin),
                    BuildOutcome::Permanent => {
                        // The data cannot clear by waiting, but the writer may fix it
                        // without a serial bump; the backoff keeps an unrelated write
                        // from re-reading the zone on every round.
                        self.build_retries.record_build_retry(&origin, serial);
                    }
                    BuildOutcome::Retry(error) => {
                        failure.get_or_insert(error);
                    }
                    BuildOutcome::Failed {
                        error,
                        connection_lost: lost,
                    } => {
                        // One zone's build must not starve the zones after it: the
                        // round reports the failure (so it is retried), but the
                        // zone backs off instead of rebuilding every poll.
                        self.build_retries.record_build_retry(&origin, serial);
                        warn!(
                            zone = %origin,
                            error = %error,
                            "snapshot build failed; other zones continue"
                        );
                        failure.get_or_insert(error);
                        if lost {
                            // The connection cannot serve the remaining builds; the
                            // source is not healthy until a later round succeeds.
                            self.mark_source_down();
                            // Apply retry backoff to dropped flips as well.
                            // Ordinary rebuilds retry on the next serial check.
                            for dropped in builds {
                                if dropped
                                    .previous
                                    .as_deref()
                                    .is_some_and(ZoneHandler::is_lazy)
                                {
                                    self.build_retries
                                        .record_build_retry(&dropped.origin, dropped.serial);
                                }
                            }
                            connection_lost = true;
                            break;
                        }
                    }
                }
            }
            let pending = self.take_reclaim_pending();
            if reclaim_shares || pending {
                // A lazy handler rebuilt here must not race a reload that already
                // collected the previous handler for its view metadata update.
                let _reload_guard = self.reload_barrier.lock().await;
                self.reload_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                self.reshard_lazy(Vec::new());
            }
            // A committed metadata round proves the source answered, even when a
            // zone's own data errored: a zone-local error is not an outage. Only a
            // failed begin/commit, a timed-out build or a lost connection during
            // one build says otherwise.
            if !connection_lost {
                self.mark_source_up();
            }
            match failure {
                Some(error) => Err(RefreshFailure {
                    error,
                    connection_lost,
                }),
                None => Ok(()),
            }
        }

        /// Queue a build unless this serial is backing off. The one gate, so the
        /// four queue sites cannot drift on when a retry is allowed;
        /// `BuildRetries::retry_due` runs the round again at the backoff deadline,
        /// so a skipped build does not need the probe to move.
        fn queue_build(
            &self,
            round: &mut MetadataRound,
            origin: &LowerName,
            previous: Option<Arc<ZoneHandler>>,
            serial: u32,
        ) {
            if self.build_retries.build_allowed(origin, serial) {
                let previous_generation = previous
                    .as_deref()
                    .and_then(ZoneHandler::as_snapshot)
                    .map(super::SnapshotZoneHandler::generation);
                round.pending.push(PendingBuild {
                    origin: origin.clone(),
                    previous,
                    previous_generation,
                    serial,
                });
            }
        }

        /// The metadata phase: one read transaction across every configured zone.
        /// Lazy updates apply immediately; snapshot builds are collected and run
        /// after the commit, each in its own shorter-lived transaction.
        async fn apply_metadata_round(
            &self,
            conn: &mut DB::Connection,
        ) -> anyhow::Result<MetadataRound> {
            let mut tx = match conn.begin().await {
                Ok(tx) => tx,
                Err(error) => {
                    // A transaction cannot start: the source itself is unavailable,
                    // not one zone's metadata.
                    self.mark_source_down();
                    return Err(error.into());
                }
            };
            let mut round = MetadataRound {
                pending: Vec::new(),
                new_lazy: Vec::new(),
                failure: None,
                reclaim_shares: false,
            };

            // The database decides the set. Re-read it every round so a zone added
            // to `zones` starts being served without a restart. A name absent from
            // the database is never removed here: it stays a tombstone whose handler
            // is dropped below, so its names answer SERVFAIL instead of leaking.
            let db_names = match self.source.zone_names_on(&mut tx).await {
                Ok(names) => names,
                Err(error) => {
                    // The set itself is unreadable, so no name can be served from
                    // this source; unlike a zone-local data error, that is an
                    // outage for this plugin.
                    self.mark_source_down();
                    return Err(error);
                }
            };
            let filter_set: Option<HashSet<&str>> = self
                .filter
                .as_ref()
                .map(|names| names.iter().map(String::as_str).collect());
            // A filter entry the database never had was only a provisional claim
            // while the database was unreachable; the first successful enumeration
            // replaces that set with the real one. Compare parsed names so a row
            // that is present but not canonical still keeps its SERVFAIL claim.
            let db_lower: HashSet<LowerName> = db_names
                .iter()
                .filter_map(|name| Name::from_ascii(name).ok().map(LowerName::from))
                .collect();
            let mut discovered = 0usize;
            let mut pruned = Vec::new();
            {
                let mut routing = self
                    .routing
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.provisional.swap(false, AtomicOrdering::Relaxed) {
                    let missing: Vec<LowerName> = routing
                        .configured
                        .iter()
                        .filter(|origin| !db_lower.contains(*origin))
                        .cloned()
                        .collect();
                    for origin in missing {
                        warn!(
                            zone = %origin,
                            "configured zones filter entry is not in the database; ignored"
                        );
                        routing.remove_configured(&origin);
                        pruned.push(origin);
                    }
                }
                for name in db_names {
                    if filter_set
                        .as_ref()
                        .is_some_and(|set| !set.contains(name.as_str()))
                    {
                        continue;
                    }
                    let Ok(name) = Name::from_ascii(&name) else {
                        warn!(zone = %name, "skipping an invalid zone row");
                        continue;
                    };
                    if routing.insert_configured(LowerName::from(name)) {
                        discovered += 1;
                    }
                }
            }
            // `remove_configured` already dropped any handler and index entry;
            // clear the build retry state and startup budget share for the
            // unclaimed origin as well.
            for origin in pruned {
                self.build_retries.clear_build_retry(&origin);
                if self.take_startup_unloaded(&origin) {
                    round.reclaim_shares = true;
                }
            }
            #[cfg(test)]
            if self.pause_after_prune.load(AtomicOrdering::Acquire) {
                self.prune_gate.notify_one();
                self.prune_gate.notified().await;
            }
            self.set_known.store(true, AtomicOrdering::Relaxed);
            if discovered > 0 {
                info!(zones = discovered, "zones discovered in the database");
            }

            let origins: Vec<LowerName> = self
                .routing
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .configured
                .iter()
                .cloned()
                .collect();
            for origin in &origins {
                match self.source.metadata_on(&mut tx, origin).await {
                    Ok(Some(metadata)) => {
                        self.refresh_zone(origin, metadata, &mut round);
                    }
                    Ok(None) => {
                        // A decommissioned zone must stop answering: drop the
                        // handler so every query inside it answers SERVFAIL until
                        // the row returns.
                        warn!(zone = %origin, "configured zone disappeared from the database");
                        self.block_zone(origin);
                    }
                    // A signed zone is refused, not retried: the condition is in the
                    // data, so the round would fail on every poll. The zone is
                    // skipped — a handler loaded before the signatures appeared is
                    // dropped, so the refusal is effective — and the other zones
                    // still refresh.
                    Err(error) if is_signed_zone(&error) => {
                        warn!(zone = %origin, error = %error, "skipping a signed zone");
                        self.block_zone(origin);
                    }
                    // Other unrepresentable data keeps the metadata that was loaded
                    // last: a rollback or a typo is the writer's to fix, and the
                    // previous answer is still the best one this process has.
                    Err(error) if is_invalid_zone(&error) => {
                        // The data cannot clear by waiting, so a build would fail
                        // the same way; a writer's fix moves the probe and
                        // triggers the next round.
                        self.build_retries.clear_build_retry(origin);
                        warn!(zone = %origin, error = %error, "invalid zone data; the zone stays unloaded or on its previous metadata");
                    }
                    Err(error) => {
                        // A zone-local read error (a missing table or column, a
                        // corrupt row) is not evidence that the source is down:
                        // the other zones still read it. Begin, commit, the poll
                        // and a round timeout own the health flag.
                        warn!(zone = %origin, error = %error, "metadata refresh failed");
                        let error = error.context(format!("refreshing zone {origin}"));
                        round.failure.get_or_insert(error);
                    }
                }
            }
            // A failed commit is a failed round too: the caller must not consume the
            // polled version, so the state it read is retried on the next poll.
            if let Err(error) = tx.commit().await {
                self.mark_source_down();
                self.reshard_pending_lazy();
                return Err(error.into());
            }
            if !round.new_lazy.is_empty() {
                self.reshard_lazy(std::mem::take(&mut round.new_lazy));
                round.reclaim_shares = false;
            }
            Ok(round)
        }

        /// Apply one zone's refreshed metadata. A loaded lazy zone keeps its cache
        /// path; a snapshot zone queues a build when its serial moved or its
        /// failed build is due for a retry; a mode flip replaces the handler. The
        /// serial guard is the same RFC 1982 rule the lazy handler applies: only
        /// a forward move is a change.
        fn refresh_zone(
            &self,
            origin: &LowerName,
            metadata: ZoneMetadata,
            round: &mut MetadataRound,
        ) {
            let handler = self.handler(origin);
            let installed = handler.as_ref().map(|handler| {
                let mode = handler.mode();
                let serial = handler.serial();
                let (retry_pending, retry_allowed) = self.build_retries.retry_state(origin, serial);
                InstalledZone {
                    mode,
                    serial,
                    snapshot_pending: handler
                        .as_lazy()
                        .is_some_and(|lazy| lazy.snapshot_pending()),
                    retry_pending,
                    retry_allowed,
                }
            });
            let plan = plan_refresh(installed, metadata.load_mode, metadata.serial());
            match plan {
                RefreshPlan::QueueNewLazy => {
                    // A lazy handler has no snapshot build to wait for.
                    self.build_retries.clear_build_retry(origin);
                    round.new_lazy.push((origin.clone(), metadata));
                    info!(zone = %origin, "queued lazy zone for publication");
                }
                RefreshPlan::QueueNewSnapshot => {
                    let serial = metadata.serial();
                    self.queue_build(round, origin, None, serial);
                }
                RefreshPlan::ApplyLazy => {
                    // Only a snapshot behind its metadata has a build to wait
                    // for; every other retry entry is stale and would keep
                    // `self.build_retries.retry_due()` true forever.
                    self.build_retries.clear_build_retry(origin);
                    let Some(handler) = handler else {
                        return;
                    };
                    if let Some(lazy) = handler.as_lazy()
                        && let Some((old, new)) = lazy.apply_metadata(metadata)
                    {
                        info!(zone = %origin, old, new, "zone epoch advanced");
                    }
                }
                RefreshPlan::QueueSnapshotBuild => {
                    let Some(handler) = handler else {
                        return;
                    };
                    let serial = metadata.serial();
                    self.queue_build(round, origin, Some(handler), serial);
                }
                RefreshPlan::KeepSnapshot {
                    retry_pending,
                    retry_allowed,
                } => {
                    let Some(handler) = handler else {
                        return;
                    };
                    let order =
                        crate::lazy::SerialOrder::compare(handler.serial(), metadata.serial());
                    match order {
                        crate::lazy::SerialOrder::Older => warn!(
                            zone = %origin,
                            old = handler.serial(),
                            new = metadata.serial(),
                            "zone serial went backwards; keeping the snapshot"
                        ),
                        crate::lazy::SerialOrder::Incomparable => warn!(
                            zone = %origin,
                            old = handler.serial(),
                            new = metadata.serial(),
                            "zone serial differs by 2^31; keeping the snapshot"
                        ),
                        crate::lazy::SerialOrder::Same | crate::lazy::SerialOrder::Newer => {}
                    }
                    if retry_pending {
                        // The data cannot clear by waiting, but the writer may fix it
                        // without a serial bump. Keep the entry while the backoff holds
                        // the retry, and rebuild at the installed serial once it is due.
                        // A rollback or 2^31 mismatch would read a serial the install
                        // guard rejects; leave the entry pending until the row returns
                        // to the served serial instead of clearing it on that rejection.
                        if order == crate::lazy::SerialOrder::Same {
                            if retry_allowed {
                                let serial = handler.serial();
                                self.queue_build(round, origin, Some(handler), serial);
                            }
                        } else if retry_allowed {
                            // The metadata serial is rolled back or incomparable,
                            // so this round cannot build; re-arm the backoff or
                            // `retry_due` would run a round every poll until it
                            // returns to the served serial.
                            self.build_retries
                                .record_build_retry(origin, handler.serial());
                        }
                    } else {
                        // No failed build at this serial: an entry left by an earlier
                        // attempt is stale and would keep `retry_due` true forever.
                        self.build_retries.clear_build_retry(origin);
                    }
                }
                RefreshPlan::QueueFlipBuild => {
                    let Some(handler) = handler else {
                        return;
                    };
                    let serial = metadata.serial();
                    self.queue_build(round, origin, Some(handler), serial);
                }
                RefreshPlan::KeepFlipRetry { retry_allowed } => {
                    let Some(handler) = handler else {
                        return;
                    };
                    // Keep a pending flip retryable if the writer restores the accepted serial.
                    if retry_allowed {
                        self.build_retries
                            .record_build_retry(origin, handler.serial());
                    }
                }
                RefreshPlan::RejectModeChange => {
                    let Some(handler) = handler else {
                        return;
                    };
                    // Without a serial move this row does not ask for a build, so
                    // an entry left by an earlier attempt is stale.
                    self.build_retries.clear_build_retry(origin);
                    warn!(
                        zone = %origin,
                        old = handler.mode().as_str(),
                        new = metadata.load_mode.as_str(),
                        "zone load mode changed without a serial move; keeping the current handler"
                    );
                }
                RefreshPlan::QueueFlipToLazy => {
                    self.build_retries.clear_build_retry(origin);
                    // The flip adds a lazy zone, so every lazy share changes.
                    round.new_lazy.push((origin.clone(), metadata));
                    info!(zone = %origin, "queued switch to lazy mode");
                }
                RefreshPlan::QueueFlipToSnapshot => {
                    let Some(handler) = handler else {
                        return;
                    };
                    // The lazy handler keeps the new metadata if the build never
                    // lands: the flip is a zone change like any other.
                    let serial = metadata.serial();
                    if let Some(lazy) = handler.as_lazy() {
                        lazy.apply_metadata(metadata);
                    }
                    self.queue_build(round, origin, Some(handler), serial);
                }
            }
        }

        /// Build and publish one snapshot in its own read transaction. A permanent
        /// data error keeps the previous snapshot (or leaves the zone unloaded),
        /// counts a build failure and backs off by serial; a transient error fails
        /// the round so the next poll retries.
        async fn build_snapshot(
            &self,
            conn: &mut DB::Connection,
            pending: PendingBuild,
            reclaim_shares: &mut bool,
        ) -> BuildOutcome {
            let origin = &pending.origin;
            let mut tx = match conn.begin().await {
                Ok(tx) => tx,
                Err(error) => {
                    self.mark_source_down();
                    return BuildOutcome::Failed {
                        error: error.into(),
                        connection_lost: true,
                    };
                }
            };
            // Commit only a successful read: an error is the build's verdict, and a
            // commit failure must not mask it.
            let built = match self.source.snapshot_on_versioned(&mut tx, origin).await {
                Ok(snapshot) => match tx.commit().await {
                    Ok(()) => Ok(snapshot),
                    Err(error) => {
                        self.mark_source_down();
                        return BuildOutcome::Failed {
                            error: error.into(),
                            connection_lost: true,
                        };
                    }
                },
                Err(error) => Err(error),
            };
            match built {
                Ok((Some(snapshot), view_generation)) => {
                    let (serial, records, bytes) =
                        (snapshot.serial(), snapshot.records(), snapshot.bytes());
                    // The row can move while the build runs; install only if it
                    // still says snapshot, or a flip back to lazy would be undone.
                    if snapshot.load_mode() != LoadMode::Snapshot {
                        warn!(
                            zone = %origin,
                            "zone left snapshot mode while its build ran; keeping the current handler"
                        );
                        return BuildOutcome::Settled;
                    }
                    // A flip already published pending.serial through the lazy handler.
                    // Its build uses a later transaction and may see a rollback.
                    if pending
                        .previous
                        .as_deref()
                        .is_some_and(ZoneHandler::is_lazy)
                        && !flip_serial_allowed(pending.serial, serial)
                    {
                        warn!(zone = %origin, accepted = pending.serial, serial, "rejecting stale snapshot during mode change");
                        return BuildOutcome::Permanent;
                    }
                    if let Some(previous) = pending.previous.as_deref()
                        && previous.as_snapshot().is_some()
                        && !snapshot_serial_allowed(pending.serial, previous.serial(), serial)
                    {
                        warn!(
                            zone = %origin,
                            old = previous.serial(),
                            new = serial,
                            "snapshot serial did not advance; keeping the previous snapshot"
                        );
                        // Only a same-serial retry has pending state to keep; a
                        // normal rebuild at an advanced serial was not queued
                        // from a retry entry, so it settles without re-arming.
                        return if pending.serial == previous.serial() {
                            BuildOutcome::Permanent
                        } else {
                            BuildOutcome::Settled
                        };
                    }
                    // Installing a snapshot is serialized with a view reload, and
                    // a declaration change since the build started makes its rows
                    // stale (including lazy-to-snapshot and startup builds).
                    let _reload_guard = self.reload_barrier.lock().await;
                    self.reload_epoch
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if self.source.views_generation() != view_generation {
                        let replaced = pending.previous_generation.is_some_and(|expected| {
                            pending
                                .previous
                                .as_deref()
                                .and_then(ZoneHandler::as_snapshot)
                                .is_some_and(|handler| handler.generation() != expected)
                        });
                        return superseded_view_build_outcome(origin, replaced);
                    }
                    if let Some(handler) = pending
                        .previous
                        .as_deref()
                        .and_then(ZoneHandler::as_snapshot)
                    {
                        let expected = pending
                            .previous_generation
                            .expect("snapshot predecessor records its generation");
                        if !handler.replace_if_generation(expected, snapshot) {
                            warn!(
                                zone = %origin,
                                "discarding a snapshot build superseded by a view reload"
                            );
                            return BuildOutcome::Settled;
                        }
                        info!(
                            zone = %origin,
                            serial,
                            records,
                            bytes,
                            "snapshot rebuilt"
                        );
                    } else {
                        // A lazy predecessor means this is a flip out of lazy, so
                        // the remaining lazy zones must take a larger share.
                        let flipped_from_lazy = pending
                            .previous
                            .as_deref()
                            .is_some_and(ZoneHandler::is_lazy);
                        // A startup-unloaded zone was counted as lazy in the
                        // initial split, so its first load as a snapshot must hand
                        // that diluted share back. A runtime-discovered snapshot
                        // was never counted and leaves the lazy handlers alone.
                        let was_startup_unloaded = self.take_startup_unloaded(origin);
                        self.install_snapshot(origin, snapshot);
                        *reclaim_shares |= flipped_from_lazy || was_startup_unloaded;
                        info!(
                            zone = %origin,
                            serial,
                            records,
                            bytes,
                            "snapshot loaded"
                        );
                    }
                    BuildOutcome::Settled
                }
                Ok((None, _)) => {
                    warn!(zone = %origin, "configured zone disappeared from the database");
                    self.block_zone(origin);
                    BuildOutcome::Settled
                }
                Err(error) if is_signed_zone(&error) => {
                    warn!(zone = %origin, error = %error, "skipping a signed zone");
                    self.block_zone(origin);
                    BuildOutcome::Settled
                }
                Err(error) if is_permanent_zone_error(&error) => {
                    let previous = pending.previous.as_ref();
                    match pending
                        .previous
                        .as_deref()
                        .and_then(ZoneHandler::as_snapshot)
                    {
                        Some(handler) => {
                            warn!(
                                zone = %origin,
                                error = %error,
                                "snapshot build failed; keeping the previous snapshot"
                            );
                            handler.record_build_failure();
                        }
                        // A lazy handler keeps serving with the metadata it just
                        // applied; an unloaded zone stays unloaded until its retry
                        // deadline runs another round. Neither needs a serial move.
                        None => {
                            let state = if previous.is_some() {
                                "zone stays lazy"
                            } else {
                                "zone stays unloaded"
                            };
                            warn!(zone = %origin, error = %error, state, "snapshot build failed");
                        }
                    }
                    BuildOutcome::Permanent
                }
                Err(error) => {
                    warn!(zone = %origin, error = %error, "snapshot build failed");
                    if let Some(handler) = pending.previous.as_deref() {
                        handler.record_build_failure();
                    }
                    let connection_lost = is_connection_error(&error);
                    BuildOutcome::Failed {
                        error: error.context(format!("loading zone {origin}")),
                        connection_lost,
                    }
                }
            }
        }

        fn block_zone(&self, origin: &LowerName) {
            // Publish before detaching the handler so a missing owner cannot
            // briefly fall through to the next resolver.
            self.blocked
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(origin.clone());
            self.remove(origin);
        }

        fn remove(&self, origin: &LowerName) {
            self.routing
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove_handler(origin);
            self.build_retries.clear_build_retry(origin);
        }
    }
);

fn flip_serial_allowed(accepted: u32, built: u32) -> bool {
    built == accepted || serial_advanced(accepted, built)
}

/// Whether a rebuild may replace a served snapshot. The built serial may equal
/// the served one only when the build was queued at that same serial, which is
/// the retry of a repaired row without a serial bump; an advanced metadata
/// serial still requires forward progress. A rollback or an exact 2^31
/// difference is always rejected.
fn snapshot_serial_allowed(queued: u32, served: u32, built: u32) -> bool {
    match SerialNumber::new(built).partial_cmp(&SerialNumber::new(served)) {
        Some(CmpOrdering::Equal) => queued == served,
        Some(CmpOrdering::Greater) => true,
        _ => false,
    }
}

/// RFC 1982 forward move. A rollback or an exact 2^31 difference is not one.
fn serial_advanced(old: u32, new: u32) -> bool {
    SerialNumber::new(new).partial_cmp(&SerialNumber::new(old)) == Some(CmpOrdering::Greater)
}

/// Whether a failed read lost the database connection rather than tripping on
/// one zone's data. A zone-local error (a missing table, a corrupt value) stays
/// local: the other zones still read the connection, and the round retries the
/// same one. Only the connection-level sqlx failures end the round and mark the
/// source down.
fn is_connection_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
        .is_some_and(is_connection_sqlx_error)
}

fn is_connection_sqlx_error(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Io(_)
            | sqlx::Error::Protocol(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::PoolClosed
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::WorkerCrashed
            | sqlx::Error::BeginFailed
    )
}

#[cfg(test)]
mod tests;
