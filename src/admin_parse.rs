//! Shared DNS input parsing for the admin tools.

use hickory_server::proto::rr::{Name, RecordType};
use std::str::FromStr;

/// Parse a query name, rejecting the empty string (`Name::from_str("")` parses
/// as the root, which would silently turn an empty string into `.`) and forcing
/// the trailing dot.
pub(crate) fn parse_name(raw: &str) -> Result<Name, String> {
    if raw.is_empty() {
        return Err("name must not be empty".to_string());
    }
    let mut name = Name::from_str(raw).map_err(|error| format!("invalid name `{raw}`: {error}"))?;
    name.set_fqdn(true);
    Ok(name)
}

pub(crate) fn parse_record_type(raw: &str) -> Result<RecordType, String> {
    RecordType::from_str(raw).map_err(|error| format!("invalid record type `{raw}`: {error}"))
}
