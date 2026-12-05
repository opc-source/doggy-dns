//! Metadata polling, refresh rounds and snapshot rebuilds for `SqlAuthority`.

use super::{BuildRetry, METADATA_READ_TIMEOUT, SNAPSHOT_BUILD_TIMEOUT, SqlAuthority, ZoneHandler};
use crate::source::{is_invalid_zone, is_permanent_zone_error, is_signed_zone};
use crate::{LoadMode, ZoneMetadata};
use hickory_proto::rr::{LowerName, SerialNumber};
use sqlx::{Connection, SqliteConnection};
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

/// A snapshot build collected by the metadata phase, run after it commits.
struct PendingBuild {
    origin: LowerName,
    previous: Option<Arc<ZoneHandler>>,
    /// The metadata serial this build targets, for the retry backoff.
    serial: u32,
}

/// What one build left to do. `Settled` installed the snapshot, removed the
/// handler, or had nothing to do; `Permanent` hit zone data this source cannot
/// represent, so the old handler stays and the serial's backoff applies;
/// `Failed` could not finish for this zone, or for the connection the remaining
/// builds would use.
enum BuildOutcome {
    Settled,
    Permanent,
    Failed {
        error: anyhow::Error,
        /// The connection cannot serve the remaining builds; the caller redials.
        connection_lost: bool,
    },
}

/// Why a round did not complete. A zone-local failure leaves the connection
/// usable, so the poll retries on it; only a lost connection is replaced.
struct RefreshFailure {
    error: anyhow::Error,
    /// The connection cannot serve the retry; the poll redials.
    connection_lost: bool,
}

/// One `PRAGMA data_version` read: a stalled poll would otherwise park the
/// management runtime the control plane shares. Not the metadata budget.
const POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// The metadata phase's result: the builds to run and the zone-local read
/// errors that make the round retry.
struct MetadataRound {
    pending: Vec<PendingBuild>,
    failure: Option<anyhow::Error>,
}

impl SqlAuthority {
    /// Re-read every configured zone's metadata on `conn`. The metadata phase is
    /// one read transaction across every zone, so a writer committing between
    /// two zones cannot leave half the zones on the old serial. Snapshot builds
    /// then run one transaction each, so a long build does not hold that shared
    /// transaction open; each build checks the serial it actually read.
    ///
    /// A round that failed for any zone returns `Err`, even though the other
    /// zones were applied, the transaction committed and their builds ran: the
    /// caller keeps its `data_version` baseline and retries the round, and a
    /// zone that has not been refreshed yet must not look like it has. A
    /// configured zone whose row is gone (`Ok(None)`) is a configuration
    /// problem, not a read failure, so it stays a warning.
    pub async fn refresh_metadata(&self, conn: &mut SqliteConnection) -> anyhow::Result<()> {
        self.refresh(conn, None, None)
            .await
            .map_err(|failure| failure.error)
    }

    /// One refresh: a metadata transaction, then one read transaction per
    /// snapshot build. `refresh_round` bounds the phases separately; tests call
    /// `refresh_metadata` and get the same work without the budgets.
    async fn refresh(
        &self,
        conn: &mut SqliteConnection,
        metadata_timeout: Option<Duration>,
        build_timeout: Option<Duration>,
    ) -> Result<(), RefreshFailure> {
        let metadata = self.apply_metadata_round(conn);
        let round = match metadata_timeout {
            Some(limit) => match tokio::time::timeout(limit, metadata).await {
                Ok(round) => round,
                Err(_) => {
                    self.mark_source_down();
                    return Err(RefreshFailure {
                        error: anyhow::anyhow!("metadata refresh timed out"),
                        connection_lost: true,
                    });
                }
            },
            None => metadata.await,
        };
        // A failed begin/commit left the connection unusable; the poll redials.
        let round = round.map_err(|error| RefreshFailure {
            error,
            connection_lost: true,
        })?;
        // Zone-local metadata errors still let the other zones' builds run; the
        // round reports them afterwards so the poll retries the same version.
        let mut failure = round.failure;
        let mut connection_lost = false;
        let mut builds = round.pending.into_iter();
        while let Some(pending) = builds.next() {
            let origin = pending.origin.clone();
            let serial = pending.serial;
            let previous = pending.previous.clone();
            let build = self.build_snapshot(conn, pending);
            let result = match build_timeout {
                Some(limit) => match tokio::time::timeout(limit, build).await {
                    Ok(result) => result,
                    Err(_) => {
                        // The query future was dropped, but sqlx cannot interrupt
                        // the statement; the caller redials rather than reusing
                        // this connection for the remaining zones.
                        if let Some(handler) =
                            previous.as_deref().and_then(ZoneHandler::as_snapshot)
                        {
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
                BuildOutcome::Settled => self.clear_build_retry(&origin),
                BuildOutcome::Permanent => {
                    // The data cannot clear by waiting, but the writer may fix it
                    // without a serial bump; the backoff keeps an unrelated write
                    // from re-reading the zone on every round.
                    self.record_build_retry(&origin, serial);
                }
                BuildOutcome::Failed {
                    error,
                    connection_lost: lost,
                } => {
                    // One zone's build must not starve the zones after it: the
                    // round reports the failure (so it is retried), but the
                    // zone backs off instead of rebuilding every poll.
                    self.record_build_retry(&origin, serial);
                    warn!(
                        zone = %origin,
                        error = %error,
                        "snapshot build failed; other zones continue"
                    );
                    failure.get_or_insert(error);
                    if lost {
                        // A dropped flip already advanced its lazy predecessor,
                        // so record its retry too; without an entry the next
                        // round cannot tell it from a no-move mode change. An
                        // ordinary rebuild keeps no backoff: the next round's
                        // serial check requeues it.
                        for dropped in builds {
                            if dropped
                                .previous
                                .as_deref()
                                .and_then(ZoneHandler::as_lazy)
                                .is_some()
                            {
                                self.record_build_retry(&dropped.origin, dropped.serial);
                            }
                        }
                        connection_lost = true;
                        break;
                    }
                }
            }
        }
        // A committed metadata round proves the source answered, even when a
        // zone's own data errored: a zone-local error is not an outage. Only a
        // failed begin/commit or a timed-out build says otherwise.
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
    /// four queue sites cannot drift on when a retry is allowed; `retry_due`
    /// runs the round again at the backoff deadline, so a skipped build does
    /// not need `data_version` to move.
    fn queue_build(
        &self,
        round: &mut MetadataRound,
        origin: &LowerName,
        previous: Option<Arc<ZoneHandler>>,
        serial: u32,
    ) {
        if self.build_allowed(origin, serial) {
            round.pending.push(PendingBuild {
                origin: origin.clone(),
                previous,
                serial,
            });
        }
    }

    /// Whether any zone's build backoff has expired. The poll runs a round at
    /// that deadline even when `data_version` has not moved, so a build skipped
    /// while backing off is retried without waiting for an unrelated write.
    fn retry_due(&self) -> bool {
        let now = Instant::now();
        self.build_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|retry| retry.next_attempt <= now)
    }

    /// Whether a build for exactly this origin and serial failed and has not
    /// been cleared by a later success.
    fn build_retry_pending(&self, origin: &LowerName, serial: u32) -> bool {
        self.build_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(origin)
            .is_some_and(|retry| retry.serial == serial)
    }

    /// Whether a build for this origin and serial is due. A newer serial is
    /// always due; the same serial waits out its backoff.
    fn build_allowed(&self, origin: &LowerName, serial: u32) -> bool {
        let retries = self
            .build_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match retries.get(origin) {
            Some(retry) => retry.serial != serial || Instant::now() >= retry.next_attempt,
            None => true,
        }
    }

    /// Delay the next attempt at this serial: 30 s, then 60, 120, 240, capped
    /// at 300. A poll interval shorter than the delay therefore skips the zone
    /// for a few rounds, which lets the zones behind it build.
    fn record_build_retry(&self, origin: &LowerName, serial: u32) {
        let mut retries = self
            .build_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failures = match retries.get(origin) {
            Some(retry) if retry.serial == serial => retry.failures.saturating_add(1),
            _ => 1,
        };
        let exponent = failures.saturating_sub(1).min(4);
        let delay = Duration::from_secs((30u64 << exponent).min(300));
        retries.insert(
            origin.clone(),
            BuildRetry {
                serial,
                failures,
                next_attempt: Instant::now() + delay,
            },
        );
    }

    fn clear_build_retry(&self, origin: &LowerName) {
        self.build_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(origin);
    }

    /// The metadata phase: one read transaction across every configured zone.
    /// Lazy updates apply immediately; snapshot builds are collected and run
    /// after the commit, each in its own shorter-lived transaction.
    async fn apply_metadata_round(
        &self,
        conn: &mut SqliteConnection,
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
            failure: None,
        };
        for origin in self.configured.iter() {
            match self.source.metadata_on(&mut tx, origin).await {
                Ok(Some(metadata)) => {
                    self.refresh_zone(origin, metadata, &mut round);
                }
                Ok(None) => {
                    // A decommissioned zone must stop answering: drop the
                    // handler so every query inside it answers SERVFAIL until
                    // the row returns.
                    warn!(zone = %origin, "configured zone disappeared from the database");
                    self.remove(origin);
                }
                // A signed zone is refused, not retried: the condition is in the
                // data, so the round would fail on every poll. The zone is
                // skipped — a handler loaded before the signatures appeared is
                // dropped, so the refusal is effective — and the other zones
                // still refresh.
                Err(error) if is_signed_zone(&error) => {
                    warn!(zone = %origin, error = %error, "skipping a signed zone");
                    self.remove(origin);
                }
                // Other unrepresentable data keeps the metadata that was loaded
                // last: a rollback or a typo is the writer's to fix, and the
                // previous answer is still the best one this process has.
                Err(error) if is_invalid_zone(&error) => {
                    // The data cannot clear by waiting, so a build would fail
                    // the same way; a writer's fix moves `data_version` and
                    // triggers the next round.
                    self.clear_build_retry(origin);
                    warn!(zone = %origin, error = %error, "invalid zone data; keeping the previous metadata");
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
            return Err(error.into());
        }
        Ok(round)
    }

    /// Apply one zone's refreshed metadata. A loaded lazy zone keeps its cache
    /// path; a snapshot zone queues a build only when its serial moved; a mode
    /// flip replaces the handler. The serial guard is the same RFC 1982 rule
    /// the lazy handler applies: only a forward move is a change.
    fn refresh_zone(&self, origin: &LowerName, metadata: ZoneMetadata, round: &mut MetadataRound) {
        let Some(handler) = self.handler(origin) else {
            match metadata.load_mode {
                LoadMode::Lazy => {
                    // A lazy handler has no snapshot build to wait for.
                    self.clear_build_retry(origin);
                    self.install_lazy(origin, metadata);
                    info!(zone = %origin, "zone metadata loaded");
                }
                LoadMode::Snapshot => {
                    self.queue_build(round, origin, None, metadata.serial());
                }
            }
            return;
        };
        let mode = handler.mode();
        let order =
            SerialNumber::new(metadata.serial()).partial_cmp(&SerialNumber::new(handler.serial()));
        let advanced = order == Some(CmpOrdering::Greater);
        if mode == metadata.load_mode {
            // Only a snapshot behind its metadata has a build to wait for;
            // every other retry entry is stale and would keep `retry_due`
            // true forever.
            if !(mode == LoadMode::Snapshot && advanced) {
                self.clear_build_retry(origin);
            }
            match mode {
                LoadMode::Lazy => {
                    if let Some(lazy) = handler.as_lazy()
                        && let Some((old, new)) = lazy.apply_metadata(metadata)
                    {
                        info!(zone = %origin, old, new, "zone epoch advanced");
                    }
                }
                LoadMode::Snapshot => {
                    if advanced {
                        self.queue_build(round, origin, Some(handler), metadata.serial());
                    } else {
                        match order {
                            Some(CmpOrdering::Less) => warn!(
                                zone = %origin,
                                old = handler.serial(),
                                new = metadata.serial(),
                                "zone serial went backwards; keeping the snapshot"
                            ),
                            None => warn!(
                                zone = %origin,
                                old = handler.serial(),
                                new = metadata.serial(),
                                "zone serial differs by 2^31; keeping the snapshot"
                            ),
                            Some(CmpOrdering::Equal | CmpOrdering::Greater) => {}
                        }
                    }
                }
            }
            return;
        }
        if !advanced {
            // A flip whose build failed transiently already moved the lazy
            // predecessor to the new serial, so the retry looks like a mode
            // change without a move. The pending retry is what tells them
            // apart; the build itself is still gated by `queue_build`.
            if metadata.load_mode == LoadMode::Snapshot
                && handler.as_lazy().is_some()
                && self.build_retry_pending(origin, metadata.serial())
            {
                self.queue_build(round, origin, Some(handler), metadata.serial());
            } else {
                // Without a serial move this row does not ask for a build, so
                // an entry left by an earlier attempt is stale.
                self.clear_build_retry(origin);
                warn!(
                    zone = %origin,
                    old = mode.as_str(),
                    new = metadata.load_mode.as_str(),
                    "zone load mode changed without a serial move; keeping the current handler"
                );
            }
            return;
        }
        match metadata.load_mode {
            LoadMode::Lazy => {
                self.clear_build_retry(origin);
                self.install_lazy(origin, metadata);
                info!(zone = %origin, "zone load mode switched to lazy");
            }
            LoadMode::Snapshot => {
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
        conn: &mut SqliteConnection,
        pending: PendingBuild,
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
        let built = match self.source.snapshot_on(&mut tx, origin).await {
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
            Ok(Some(snapshot)) => {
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
                // A lazy predecessor is replaced by the flip itself: its serial
                // was advanced with the new metadata before the build queued.
                if let Some(previous) = pending.previous.as_deref()
                    && previous.as_snapshot().is_some()
                    && !serial_advanced(previous.serial(), serial)
                {
                    warn!(
                        zone = %origin,
                        old = previous.serial(),
                        new = serial,
                        "snapshot serial did not advance; keeping the previous snapshot"
                    );
                    return BuildOutcome::Settled;
                }
                if let Some(handler) = pending
                    .previous
                    .as_deref()
                    .and_then(ZoneHandler::as_snapshot)
                {
                    handler.replace(snapshot);
                    info!(
                        zone = %origin,
                        serial,
                        records,
                        bytes,
                        "snapshot rebuilt"
                    );
                } else {
                    self.install_snapshot(origin, snapshot);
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
            Ok(None) => {
                warn!(zone = %origin, "configured zone disappeared from the database");
                self.remove(origin);
                BuildOutcome::Settled
            }
            Err(error) if is_signed_zone(&error) => {
                warn!(zone = %origin, error = %error, "skipping a signed zone");
                self.remove(origin);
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
                    // applied (the next poll sees no serial move); an unloaded
                    // zone stays unloaded until a later bump retries.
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
                if let Some(handler) = pending
                    .previous
                    .as_deref()
                    .and_then(ZoneHandler::as_snapshot)
                {
                    handler.record_build_failure();
                }
                BuildOutcome::Failed {
                    error: error.context(format!("loading zone {origin}")),
                    connection_lost: false,
                }
            }
        }
    }

    fn remove(&self, origin: &LowerName) {
        self.zones
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(origin);
        self.clear_build_retry(origin);
    }

    /// Poll `PRAGMA data_version` on one dedicated connection and refresh every
    /// configured zone when it moves. The task holds only a `Weak`, so dropping
    /// the authority ends it.
    ///
    /// `data_version` is a per-connection counter: it is only meaningful against
    /// the connection it was read on, so a new connection drops the baseline and
    /// its first round refreshes unconditionally. The baseline advances only
    /// after a round *completed*; a failed or timed-out round leaves it behind,
    /// so the next poll sees the unconsumed version and retries the same state
    /// instead of waiting for an unrelated write. A build held back by its
    /// backoff gets a round at the deadline, whether or not the version moved.
    pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let Some(options) = weak
                .upgrade()
                .map(|authority| authority.source.options().clone())
            else {
                return;
            };
            loop {
                let mut data_version: Option<i64> = None;
                match SqliteConnection::connect_with(&options).await {
                    Ok(mut conn) => loop {
                        let version = tokio::time::timeout(
                            POLL_TIMEOUT,
                            sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                                .fetch_one(&mut conn),
                        )
                        .await;
                        let mut redial = false;
                        match version {
                            Err(_) => {
                                // A stalled read would otherwise park the
                                // management runtime the control plane shares.
                                if let Some(authority) = weak.upgrade() {
                                    authority.mark_source_down();
                                }
                                warn!("data_version poll timed out");
                                redial = true;
                            }
                            Ok(Ok(version)) => {
                                let Some(authority) = weak.upgrade() else {
                                    return;
                                };
                                // Stamp before the round: the poll answered, so
                                // the poller is alive even if the round fails.
                                *authority
                                    .last_poll
                                    .write()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(Instant::now());
                                if Some(version) != data_version || authority.retry_due() {
                                    match authority.refresh_round(&mut conn).await {
                                        Ok(()) => data_version = Some(version),
                                        // A round that lost its connection can
                                        // leave a statement open on it, so the
                                        // retry starts on a fresh one; a
                                        // zone-local failure retries on this one.
                                        Err(failure) => redial = failure.connection_lost,
                                    }
                                } else {
                                    // The poll answered and no round is due: the
                                    // source is reachable. Marking up before a
                                    // round would flap the health flag whenever
                                    // that round keeps failing.
                                    authority.mark_source_up();
                                }
                            }
                            Ok(Err(error)) => {
                                if let Some(authority) = weak.upgrade() {
                                    authority.mark_source_down();
                                }
                                warn!(error = %error, "data_version poll failed");
                                redial = true;
                            }
                        }
                        if redial {
                            break;
                        }
                        tokio::time::sleep(interval).await;
                        if weak.upgrade().is_none() {
                            return;
                        }
                    },
                    Err(error) => {
                        if let Some(authority) = weak.upgrade() {
                            authority.mark_source_down();
                        }
                        warn!(error = %error, "metadata connection failed");
                    }
                }
                // One pause per redial, so a persistent failure cannot spin the
                // loop as fast as it can open connections.
                tokio::time::sleep(interval).await;
                if weak.upgrade().is_none() {
                    return;
                }
            }
        })
    }

    /// Move the live flag shared with the zone handlers. The snapshot field is
    /// derived from it on the next `snapshot()` call.
    pub(super) fn mark_source_down(&self) {
        if self.source_health.mark_down() {
            warn!("sql source unavailable; serving cached data");
        }
    }

    fn mark_source_up(&self) {
        if self.source_health.mark_up() {
            info!("sql source available");
        }
    }

    /// One refresh round bounded by the zone budgets, so a read that stalls
    /// cannot park the only refresh loop. A failed round does not consume the
    /// polled version; `connection_lost` tells the poll whether the retry needs
    /// a new connection.
    async fn refresh_round(&self, conn: &mut SqliteConnection) -> Result<(), RefreshFailure> {
        let round = self
            .refresh(
                conn,
                Some(METADATA_READ_TIMEOUT),
                Some(SNAPSHOT_BUILD_TIMEOUT),
            )
            .await;
        if let Err(failure) = &round {
            // A begin/commit failure or a metadata timeout already marked the
            // source down; a zone-local error or a slow build must not. The
            // round is retried without consuming the polled version.
            self.refresh_failures.fetch_add(1, Ordering::Relaxed);
            warn!(
                error = %failure.error,
                connection_lost = failure.connection_lost,
                "metadata refresh failed; retrying on the next poll"
            );
        }
        round
    }
}

/// RFC 1982 forward move. A rollback or an exact 2^31 difference is not one.
fn serial_advanced(old: u32, new: u32) -> bool {
    SerialNumber::new(new).partial_cmp(&SerialNumber::new(old)) == Some(CmpOrdering::Greater)
}
