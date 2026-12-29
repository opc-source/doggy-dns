//! Permanent zone-data errors: conditions that cannot clear by waiting for the
//! database, so a refresh round must not retry them forever.

use crate::limits::MAX_RECORD_WEIGHT;
use hickory_proto::rr::LowerName;
use std::fmt;

/// A zone this phase refuses to serve because it carries DNSSEC RRsets. It is a
/// property of the data, not of the database's availability: startup fails for
/// such a zone instead of leaving it unloaded and retrying a condition that
/// cannot clear by itself.
#[derive(Debug)]
pub struct SignedZoneError {
    pub origin: LowerName,
}

impl fmt::Display for SignedZoneError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "zone {} contains DNSSEC RRsets; this phase serves unsigned zones only",
            self.origin
        )
    }
}

impl std::error::Error for SignedZoneError {}

/// Whether `error` is the signed-zone refusal rather than a read failure.
pub fn is_signed_zone(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SignedZoneError>().is_some()
}

/// Zone data that can never become readable by waiting: a value outside its
/// column's legal range, or a name that is not canonical. Like a signed zone it
/// is a data error, so startup fails instead of retrying on every poll.
#[derive(Debug)]
pub struct InvalidZoneError {
    pub origin: LowerName,
    pub field: &'static str,
}

impl fmt::Display for InvalidZoneError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "zone {} has an invalid {}",
            self.origin, self.field
        )
    }
}

impl std::error::Error for InvalidZoneError {}

pub fn is_invalid_zone(error: &anyhow::Error) -> bool {
    error.downcast_ref::<InvalidZoneError>().is_some()
}

/// Whether the error is a data condition the refresh loop cannot clear by
/// retrying.
pub fn is_permanent_zone_error(error: &anyhow::Error) -> bool {
    is_signed_zone(error) || is_invalid_zone(error)
}

pub(crate) fn invalid_zone(origin: &LowerName, field: &'static str) -> anyhow::Error {
    anyhow::Error::new(InvalidZoneError {
        origin: origin.clone(),
        field,
    })
}

/// Validate a stored `records.weight` against the schema's legal range.
pub(crate) fn validate_record_weight(origin: &LowerName, weight: i64) -> anyhow::Result<u32> {
    u32::try_from(weight)
        .ok()
        .filter(|&weight| weight <= MAX_RECORD_WEIGHT)
        .ok_or_else(|| invalid_zone(origin, "record weight"))
}
