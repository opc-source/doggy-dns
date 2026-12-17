use super::is_connection_error;
use crate::error::InvalidZoneError;
use hickory_proto::rr::{LowerName, Name};
use std::io;
use std::str::FromStr;

#[test]
fn classifies_connection_level_sqlx_errors() {
    let connection_errors = [
        sqlx::Error::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset by peer",
        )),
        sqlx::Error::Protocol("unexpected message".to_owned()),
        sqlx::Error::Tls(Box::new(io::Error::other("tls handshake"))),
        sqlx::Error::PoolClosed,
        sqlx::Error::PoolTimedOut,
        sqlx::Error::WorkerCrashed,
        sqlx::Error::BeginFailed,
    ];
    for error in connection_errors {
        let wrapped = anyhow::Error::new(error).context("loading zone example.com.");
        assert!(is_connection_error(&wrapped), "{wrapped:#}");
    }
}

#[test]
fn keeps_zone_data_and_other_sqlx_errors_local() {
    let invalid = anyhow::Error::new(InvalidZoneError {
        origin: LowerName::from(Name::from_str("example.com.").expect("valid origin")),
        field: "record rdata",
    })
    .context("loading zone example.com.");
    assert!(!is_connection_error(&invalid), "{invalid:#}");

    let local_errors = [
        sqlx::Error::RowNotFound,
        sqlx::Error::ColumnNotFound("rdata".to_owned()),
        sqlx::Error::InvalidArgument("bad bind".to_owned()),
        sqlx::Error::Decode(Box::new(io::Error::other("bad column"))),
    ];
    for error in local_errors {
        let wrapped = anyhow::Error::new(error).context("loading zone example.com.");
        assert!(!is_connection_error(&wrapped), "{wrapped:#}");
    }
}

#[test]
fn flip_build_must_match_or_advance_the_already_published_serial() {
    use super::flip_serial_allowed;
    assert!(!flip_serial_allowed(8, 6));
    assert!(!flip_serial_allowed(8, 8 + (1 << 31)));
    assert!(flip_serial_allowed(8, 8));
    assert!(flip_serial_allowed(8, 9));
    assert!(flip_serial_allowed(u32::MAX, 0));
}
