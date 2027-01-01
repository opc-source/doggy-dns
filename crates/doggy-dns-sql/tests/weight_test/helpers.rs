use super::*;

pub(crate) const FULL_ANY: SqlSourceConfig = SqlSourceConfig {
    negative_ttl_cap: None,
    any: AnyPolicy::Full,
};

pub(crate) async fn snapshot_of(source: &SqlZoneSource) -> ZoneSnapshot {
    source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone")
}

pub(crate) fn weighted_tail(response: &AuthorityResponse) -> (&[Record], usize, &[u32]) {
    let AuthorityResponse::Weighted {
        answers,
        start,
        weights,
        ..
    } = response
    else {
        panic!("expected a weighted response, got {response:?}");
    };
    (answers, *start, weights)
}

pub(crate) fn a_ip(record: &Record) -> Ipv4Addr {
    match &record.data {
        RData::A(address) => address.0,
        other => panic!("expected A, got {other:?}"),
    }
}

pub(crate) fn aaaa_ip(record: &Record) -> Ipv6Addr {
    match &record.data {
        RData::AAAA(address) => address.0,
        other => panic!("expected AAAA, got {other:?}"),
    }
}

pub(crate) async fn weighted_name(conn: &mut SqliteConnection, zone_id: i64, name: &str) {
    insert_name(conn, zone_id, name, false).await;
    set_name_weighted(conn, zone_id, "default", name, true).await;
}

pub(crate) async fn weighted_a(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &str,
    entries: &[(i64, Ipv4Addr)],
) {
    weighted_a_in(conn, zone_id, "default", name, entries).await;
}

pub(crate) async fn weighted_a_in(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    entries: &[(i64, Ipv4Addr)],
) {
    let records: Vec<(i64, RData)> = entries
        .iter()
        .map(|&(weight, ip)| (weight, RData::A(A(ip))))
        .collect();
    insert_rrset_weighted(conn, zone_id, view, name, RecordType::A, 60, &records).await;
}

pub(crate) enum Expect {
    Weighted {
        start: usize,
        weights: &'static [u32],
    },
    Plain {
        records: usize,
    },
    NoData,
    ChainedNegative {
        answers: usize,
    },
}

pub(crate) fn assert_expect(response: &AuthorityResponse, expect: &Expect, label: &str) {
    match expect {
        Expect::Weighted { start, weights } => {
            let AuthorityResponse::Weighted {
                answers,
                start: actual_start,
                weights: actual_weights,
                overlay: false,
                ..
            } = response
            else {
                panic!("{label}: expected a weighted answer, got {response:?}");
            };
            assert_eq!(*actual_start, *start, "{label}: weighted start");
            assert_eq!(actual_weights.as_ref(), *weights, "{label}: weights");
            assert_eq!(
                answers.len(),
                *start + weights.len(),
                "{label}: chain links plus candidates"
            );
        }
        Expect::Plain { records } => {
            let AuthorityResponse::Answer { answers, .. } = response else {
                panic!("{label}: expected a plain answer, got {response:?}");
            };
            assert_eq!(answers.len(), *records, "{label}: plain record count");
        }
        Expect::NoData => assert!(
            matches!(
                response,
                AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }
            ),
            "{label}: expected NODATA, got {response:?}"
        ),
        Expect::ChainedNegative { answers: expected } => {
            let AuthorityResponse::ChainedNegative {
                response_code,
                answers,
                ..
            } = response
            else {
                panic!("{label}: expected a chained negative, got {response:?}");
            };
            assert_eq!(*response_code, ResponseCode::NoError, "{label}");
            assert_eq!(answers.len(), *expected, "{label}: chain answers");
        }
    }
}
