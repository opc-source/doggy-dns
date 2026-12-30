//! The change-probe poller: its dedicated connection, its health marking and
//! the bounded refresh round it runs.

use super::refresh::RefreshFailure;
use super::{Inner, METADATA_READ_TIMEOUT, SNAPSHOT_BUILD_TIMEOUT};
use crate::backend::{Probe, sql_read_impl};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

/// Connecting and probing each get a fresh deadline so a stalled database
/// cannot prevent the poller from reconnecting.
const POLL_TIMEOUT: Duration = Duration::from_secs(30);

sql_read_impl!(
    impl<DB> Inner<DB> {
        /// Poll the backend's change probe on one dedicated connection and refresh
        /// every configured zone when it moves. The task holds only a `Weak`, so
        /// dropping the authority ends it.
        ///
        /// The probe's signal differs by backend: SQLite's counter is
        /// per-connection, while the PostgreSQL manifest feed is shared across
        /// connections. Either way a new connection always drops the baseline and
        /// its first round refreshes unconditionally, and the baseline advances only
        /// after a round *completed*; a failed or timed-out round leaves it behind,
        /// so the next poll sees the unconsumed change and retries the same state
        /// instead of waiting for an unrelated write. A build held back by its
        /// backoff gets a round at the deadline, whether or not the probe moved.
        pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
            self.poll_interval.send_replace(interval);
            let mut schedule = self.poll_interval.subscribe();
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                // Every failed or stalled step drops the same live flag, and the task
                // holds only a `Weak`, so the upgrade is the probe for a dropped
                // authority as much as the flag write is.
                let mark_source_down = || {
                    if let Some(authority) = weak.upgrade() {
                        authority.mark_source_down();
                    }
                };
                // The filter is immutable, so the poll's input is taken once, up
                // front: the task then holds no `Arc` across the probe's wait.
                let Some((options, filter)) = weak.upgrade().map(|authority| {
                    (authority.source.options().clone(), authority.filter.clone())
                }) else {
                    return;
                };
                loop {
                    let mut probe: Option<Probe> = None;
                    // The pool configures its own connections, but this one never
                    // passes through it: `connect_dedicated` applies the same
                    // session setup here, before the probe runs.
                    match tokio::time::timeout(POLL_TIMEOUT, DB::connect_dedicated(&options))
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("metadata connection timed out")))
                    {
                        Ok(mut conn) => {
                            loop {
                                let read = tokio::time::timeout(
                                    POLL_TIMEOUT,
                                    DB::probe(&mut conn, filter.as_deref()),
                                )
                                .await;
                                let mut redial = false;
                                match read {
                                    Err(_) => {
                                        // A stalled read would otherwise park the
                                        // management runtime the control plane shares.
                                        mark_source_down();
                                        warn!("change probe timed out");
                                        redial = true;
                                    }
                                    Ok(Ok(value)) => {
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
                                        if Some(&value) != probe.as_ref()
                                            || authority.build_retries.retry_due()
                                        {
                                            match authority.refresh_round(&mut conn).await {
                                                Ok(()) => probe = Some(value),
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
                                        mark_source_down();
                                        warn!(error = %error, "change probe failed");
                                        redial = true;
                                    }
                                }
                                if redial {
                                    break;
                                }
                                if !wait_for_poll(&mut schedule).await || weak.upgrade().is_none() {
                                    return;
                                }
                            }
                        }
                        Err(error) => {
                            mark_source_down();
                            warn!(error = %error, "metadata connection failed");
                        }
                    }
                    // One pause per redial, so a persistent failure cannot spin the
                    // loop as fast as it can open connections.
                    if !wait_for_poll(&mut schedule).await || weak.upgrade().is_none() {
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

        pub(super) fn mark_source_up(&self) {
            if self.source_health.mark_up() {
                info!("sql source available");
            }
        }

        /// One refresh round bounded by the zone budgets, so a read that stalls
        /// cannot park the only refresh loop. A failed round does not consume the
        /// polled version; `connection_lost` tells the poll whether the retry needs
        /// a new connection.
        async fn refresh_round(&self, conn: &mut DB::Connection) -> Result<(), RefreshFailure> {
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
);

/// Both the normal poll and the redial delay are measured from completion.
/// Reloading repeatedly must not postpone a due probe indefinitely.
async fn wait_for_poll(schedule: &mut tokio::sync::watch::Receiver<Duration>) -> bool {
    let finished = Instant::now();
    loop {
        let due = finished + *schedule.borrow_and_update();
        match tokio::time::timeout_at(due, schedule.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => return false,
            Err(_) => return true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn interval_changes_keep_the_original_completion_time() {
        let (tx, mut rx) = tokio::sync::watch::channel(Duration::from_secs(10));
        let started = Instant::now();
        let wait = tokio::spawn(async move { wait_for_poll(&mut rx).await });
        tokio::time::sleep(Duration::from_secs(3)).await;
        tx.send_replace(Duration::from_secs(20));
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert!(!wait.is_finished());
        tx.send_replace(Duration::from_secs(5));
        assert!(wait.await.expect("poll task"));
        assert_eq!(started.elapsed(), Duration::from_secs(12));
    }
}
