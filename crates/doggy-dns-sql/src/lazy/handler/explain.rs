//! Read-only explanation of a lazy zone lookup.

use super::super::cache::Slot;
use super::LazyZoneHandler;
use crate::explain::classify_response;
use doggy_dns_plugin::explain::{AuthorityExplain, CacheExplain, ExplainDetail, SqlExplain};
use hickory_proto::rr::{LowerName, RecordType};
use tokio::time::Instant;

impl LazyZoneHandler {
    /// Read-only explanation of one lazy lookup: route the name exactly like
    /// `resolve`, peek the current epoch and view cache entry without promoting
    /// its LRU position, and report an expired entry as `stale`. No counter,
    /// permit, source read or background refresh is touched. `None` means the
    /// name is outside this zone's origin.
    pub fn explain_read_only(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        if !self.inner.origin.zone_of(name) {
            return None;
        }
        // Recompute the route if metadata advanced between choosing it and
        // reading the metadata a synthesized DS-at-cut NODATA needs: an owned
        // zone must be explained, never reported as Skip.
        let (route, key, synthesized) = loop {
            let (route, cut) = self.route(name, view);
            match &cut {
                Some(cut) if cut == name && record_type == RecordType::DS => {
                    let state = self.inner.state.read().expect("state lock poisoned");
                    if state.epoch != route.epoch {
                        continue;
                    }
                    break (
                        route,
                        route.key(name, Slot::Typed(record_type)),
                        Some(self.apex_nodata(&state.metadata)),
                    );
                }
                Some(cut) => break (route, route.question(cut, RecordType::NS), None),
                None => break (route, route.question(name, record_type), None),
            }
        };
        let authoritative = route.authoritative;
        let now = Instant::now();
        let (cache, result, reason) = {
            let cache = self.inner.cache.lock().expect("cache lock poisoned");
            // The live DS-at-cut branch peeks strictly (no NXDOMAIN fallback);
            // other questions mirror `question`'s slot fallback.
            let entry = if synthesized.is_some() {
                cache.peek(&key)
            } else {
                cache.peek_question(&key).map(|(_slot, entry)| entry)
            };
            let miss = || {
                let (result, reason) = match synthesized.as_ref() {
                    Some(response) => classify_response(response, authoritative),
                    None => (None, Some("cache_miss")),
                };
                (
                    Some(CacheExplain {
                        state: "miss",
                        remaining_ttl_secs: None,
                    }),
                    result,
                    reason,
                )
            };
            if let Some(entry) = entry {
                if now < entry.expires_at {
                    let remaining = entry.expires_at.saturating_duration_since(now).as_secs();
                    let (result, reason) =
                        classify_response(&entry.value.to_response(), authoritative);
                    (
                        Some(CacheExplain {
                            state: "hit",
                            remaining_ttl_secs: Some(remaining),
                        }),
                        result,
                        reason,
                    )
                } else if synthesized.is_some() {
                    // The live path ignores an expired DS-at-cut entry and
                    // synthesizes fresh metadata NODATA, so report a miss with
                    // that synthesized result, not `stale`.
                    miss()
                } else {
                    (
                        Some(CacheExplain {
                            state: "stale",
                            remaining_ttl_secs: None,
                        }),
                        None,
                        Some("cache_stale"),
                    )
                }
            } else {
                miss()
            }
        };
        Some(AuthorityExplain {
            matched_zone: Some(self.inner.origin.clone()),
            authoritative: Some(authoritative),
            detail: ExplainDetail::Sql(SqlExplain {
                mode: Some("lazy"),
                cache,
                soa_serial: Some(route.serial),
                result,
            }),
            reason,
        })
    }
}
