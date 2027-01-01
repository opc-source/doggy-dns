use super::*;

#[tokio::test]
async fn switch_on_keeps_non_address_any_glue_and_referral_records() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;

    weighted_name(&mut conn, zone_id, "multi.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "multi.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (0, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    let mx = |target: &str| RData::MX(MX::new(10, Name::from_str(target).expect("mx target")));
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "multi.example.com.",
        RecordType::MX,
        60,
        &[(0, mx("mail1.example.com.")), (0, mx("mail2.example.com."))],
    )
    .await;
    weighted_name(&mut conn, zone_id, "mail1.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "mail1.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 11)),
            (0, Ipv4Addr::new(192, 0, 2, 12)),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "mail2.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "mail2.example.com.",
        &[(0, Ipv4Addr::new(192, 0, 2, 21))],
    )
    .await;

    insert_name(&mut conn, zone_id, "sub.example.com.", true).await;
    set_name_weighted(&mut conn, zone_id, "default", "sub.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "sub.example.com.",
        RecordType::NS,
        60,
        &[
            (
                0,
                RData::NS(NS(
                    Name::from_str("ns1.sub.example.com.").expect("ns target")
                )),
            ),
            (
                0,
                RData::NS(NS(
                    Name::from_str("ns2.sub.example.com.").expect("ns target")
                )),
            ),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "ns1.sub.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "ns1.sub.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 53)),
            (0, Ipv4Addr::new(192, 0, 2, 54)),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "ns2.sub.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "ns2.sub.example.com.",
        &[(0, Ipv4Addr::new(192, 0, 2, 55))],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), FULL_ANY);
    let snapshot = snapshot_of(&source).await;
    let origin = lower("example.com.");
    let query = lower("multi.example.com.");

    let lazy_mx = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::MX)
        .await
        .expect("lazy MX lookup")
        .response;
    let fast_mx = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::MX)
        .await
        .expect("snapshot MX answer");
    for response in [&lazy_mx, &fast_mx] {
        let AuthorityResponse::Answer {
            answers,
            additionals,
        } = response
        else {
            panic!("non-A/AAAA must stay a plain answer, got {response:?}");
        };
        assert_eq!(
            answers.len(),
            2,
            "a non-address RRset keeps every zero-weight record"
        );
        assert!(
            answers
                .iter()
                .all(|record| record.record_type() == RecordType::MX)
        );
        assert_eq!(
            additionals.len(),
            3,
            "additional glue keeps every zero-weight record"
        );
        assert!(
            additionals
                .iter()
                .all(|record| record.record_type() == RecordType::A)
        );
    }

    let lazy_any = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("lazy ANY lookup")
        .response;
    let fast_any = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("snapshot ANY answer");
    for response in [&lazy_any, &fast_any] {
        let AuthorityResponse::Answer { answers, .. } = response else {
            panic!("full ANY must stay a plain answer, got {response:?}");
        };
        assert_eq!(
            answers
                .iter()
                .filter(|record| record.record_type() == RecordType::A)
                .count(),
            2,
            "full ANY keeps every zero-weight address record"
        );
        assert_eq!(answers.len(), 4, "full ANY keeps every stored record");
    }

    let referral_query = lower("sub.example.com.");
    let lazy_referral = source
        .lookup(&origin, DEFAULT_VIEW_ID, &referral_query, RecordType::NS)
        .await
        .expect("lazy referral")
        .response;
    let fast_referral = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &referral_query, RecordType::NS)
        .await
        .expect("snapshot referral");
    for response in [&lazy_referral, &fast_referral] {
        let AuthorityResponse::Referral {
            authorities,
            additionals,
        } = response
        else {
            panic!("a cut must stay a referral, got {response:?}");
        };
        assert_eq!(
            authorities.len(),
            2,
            "the referral keeps every zero-weight NS record"
        );
        assert_eq!(
            additionals.len(),
            3,
            "the referral glue keeps every zero-weight record"
        );
    }
}
