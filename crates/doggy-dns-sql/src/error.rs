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

/// Interpret the `names.weighted` switch values seen for one stored owner.
/// The lazy read aggregates the selected view's rows with `default`'s into a
/// `(min, max)` pair; a single stored row is passed as `(value, value)`.
/// `(0, 0)` is off, `(0, 1)` or `(1, 1)` is on, anything else is corrupt.
pub(crate) fn name_weighted_switch(origin: &LowerName, min: i64, max: i64) -> anyhow::Result<bool> {
    match (min, max) {
        (0, 0) => Ok(false),
        (0, 1) | (1, 1) => Ok(true),
        _ => Err(invalid_zone(origin, "name weighted")),
    }
}

/// Validate one stored `names.weighted` value and return whether it is on.
pub(crate) fn validate_name_weighted(origin: &LowerName, value: i64) -> anyhow::Result<bool> {
    name_weighted_switch(origin, value, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::Name;
    use std::str::FromStr;

    #[test]
    fn name_weighted_switch_truth_table() -> anyhow::Result<()> {
        let origin = LowerName::from(Name::from_str("example.com.").expect("origin"));
        assert!(!name_weighted_switch(&origin, 0, 0)?);
        assert!(name_weighted_switch(&origin, 0, 1)?);
        assert!(name_weighted_switch(&origin, 1, 1)?);
        for (min, max) in [(1, 0), (0, 2), (2, 2), (-1, 1)] {
            let error = name_weighted_switch(&origin, min, max).expect_err("invalid bounds");
            assert!(is_invalid_zone(&error), "{error:#}");
        }
        assert!(!validate_name_weighted(&origin, 0)?);
        assert!(validate_name_weighted(&origin, 1)?);
        assert!(validate_name_weighted(&origin, 2).is_err());
        Ok(())
    }
}
