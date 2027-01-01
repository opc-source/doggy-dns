//! Route computation and the serial ordering metadata uses.

use super::super::cache::{CacheKey, Owner, Slot};
use super::{LazyZoneHandler, State};
use crate::query::nearest_cut;
use doggy_dns_basic::view::{DEFAULT_VIEW_ID, DEFAULT_VIEW_NAME};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RecordType, SerialNumber};
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;

/// How a newly read serial compares with the metadata currently in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SerialOrder {
    Newer,
    Same,
    Older,
    Incomparable,
}

impl SerialOrder {
    /// RFC 1982 ordering of `new` against `old`; an exact 2^31 difference is
    /// incomparable rather than newer or older.
    pub(crate) fn compare(old: u32, new: u32) -> Self {
        match SerialNumber::new(new).partial_cmp(&SerialNumber::new(old)) {
            Some(CmpOrdering::Greater) => Self::Newer,
            Some(CmpOrdering::Equal) => Self::Same,
            Some(CmpOrdering::Less) => Self::Older,
            None => Self::Incomparable,
        }
    }
}

/// Delegation and the version used to validate it must come from one read.
#[derive(Clone, Copy)]
pub(super) struct Route {
    pub(super) delegated: bool,
    pub(super) view: u32,
    pub(super) serial: u32,
    pub(super) authoritative: bool,
    pub(super) epoch: u64,
    pub(super) has_cuts: bool,
}

impl Route {
    pub(super) fn owner(self, name: &LowerName) -> Owner {
        Owner {
            epoch: self.epoch,
            view: self.view,
            name: name.clone(),
        }
    }

    pub(super) fn question(self, name: &LowerName, ty: RecordType) -> CacheKey {
        self.key(
            name,
            if self.delegated {
                Slot::Referral
            } else {
                Slot::Typed(ty)
            },
        )
    }

    pub(super) fn key(self, name: &LowerName, slot: Slot) -> CacheKey {
        CacheKey {
            owner: self.owner(name),
            slot,
        }
    }
}

impl LazyZoneHandler {
    /// The closest cut at or above `name`: the selected view's own cut, or
    /// `default`'s (which applies to every view).
    pub(super) fn route(&self, name: &LowerName, view: u32) -> (Route, Option<LowerName>) {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.route_from_state(&state, name, view)
    }

    fn route_from_state(
        &self,
        state: &State,
        name: &LowerName,
        view: u32,
    ) -> (Route, Option<LowerName>) {
        let views = self.inner.views.load();
        let view_name = views.data_view_name(view);
        let view = views.id(view_name).unwrap_or(DEFAULT_VIEW_ID);
        let view_cuts = state.metadata.cuts.get(view_name);
        let default_cuts = state.metadata.cuts.get(DEFAULT_VIEW_NAME);
        let cut = nearest_cut(view_cuts, default_cuts, &self.inner.origin, name);
        let has_cuts = view_cuts.is_some_and(|cuts| !cuts.is_empty())
            || default_cuts.is_some_and(|cuts| !cuts.is_empty());
        (
            Route {
                delegated: cut.is_some(),
                view,
                serial: state.metadata.serial(),
                authoritative: state.metadata.authoritative,
                epoch: state.epoch,
                has_cuts,
            },
            cut,
        )
    }

    /// One consistent metadata snapshot for read-only explanation: the route
    /// and a DS-at-cut synthesized NODATA share the same locked state, so a
    /// concurrent refresh cannot leave the pair mismatched.
    pub(super) fn route_for_explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> (Route, CacheKey, Option<AuthorityResponse>) {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (route, cut) = self.route_from_state(&state, name, view);
        if let Some(key) = Self::ds_cut_key(route, name, record_type, cut.as_ref()) {
            return (route, key, Some(self.apex_nodata(&state.metadata)));
        }
        let key = match &cut {
            Some(cut) => route.question(cut, RecordType::NS),
            None => route.question(name, record_type),
        };
        (route, key, None)
    }

    /// The key the DS-at-cut question shares with the synthesized NODATA.
    pub(super) fn ds_cut_key(
        route: Route,
        name: &LowerName,
        record_type: RecordType,
        cut: Option<&LowerName>,
    ) -> Option<CacheKey> {
        let cut = cut?;
        (cut == name && record_type == RecordType::DS)
            .then(|| route.key(name, Slot::Typed(record_type)))
    }

    /// The synthesized DS-at-cut NODATA when the route's epoch is still current.
    pub(super) fn ds_cut_nodata(&self, route: Route) -> Option<AuthorityResponse> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.epoch == route.epoch).then(|| self.apex_nodata(&state.metadata))
    }

    /// The synthesized DS-at-cut NODATA. The carried SOA is clamped to the
    /// negative TTL — and to the configured cap, exactly as `store_response`
    /// clamps the entry — so the wire TTL and the cache expiry agree.
    fn apex_nodata(&self, metadata: &crate::ZoneMetadata) -> AuthorityResponse {
        let mut soa = metadata.soa.clone();
        let negative_ttl = crate::query::negative_ttl(
            crate::query::negative_ttl_of_soa(&soa),
            self.inner.config.negative_ttl_cap,
        );
        soa.ttl = negative_ttl;
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            soa: Arc::new(soa),
        }
    }
}
