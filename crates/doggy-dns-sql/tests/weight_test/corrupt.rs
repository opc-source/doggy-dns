use super::*;

#[tokio::test]
async fn corrupt_owner_record_weight_fails_closed_in_lazy_and_snapshot() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[(5, Ipv4Addr::new(192, 0, 2, 1))],
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query(
        "UPDATE records SET weight = 101 WHERE rrset_id IN (\
         SELECT id FROM rrsets WHERE zone_id = ?1 AND name = 'www.example.com.' \
         AND record_type = 1)",
    )
    .bind(zone_id)
    .execute(&mut corrupt)
    .await
    .expect("corrupt record weight");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let error = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .err()
        .expect("corrupt record weight must fail lazy lookup");
    assert!(is_invalid_zone(&error), "{error:#}");
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .err()
        .expect("corrupt record weight must fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn corrupt_name_switch_without_address_rows_fails_lazy_lookups() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "empty.example.com.", false).await;
    insert_name(&mut conn, zone_id, "flag.example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "flag.example.com.", true).await;
    insert_name(&mut conn, zone_id, "plain.example.com.", false).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = 'empty.example.com.'")
        .bind(zone_id)
        .execute(&mut corrupt)
        .await
        .expect("corrupt name switch without an address rrset");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    for record_type in [RecordType::A, RecordType::AAAA] {
        let error = source
            .lookup(
                &origin,
                DEFAULT_VIEW_ID,
                &lower("empty.example.com."),
                record_type,
            )
            .await
            .err()
            .expect("corrupt weighted must fail a lazy address lookup without an address rrset");
        assert!(is_invalid_zone(&error), "{error:#}");
    }

    let flagged = source
        .lookup(
            &origin,
            DEFAULT_VIEW_ID,
            &lower("flag.example.com."),
            RecordType::A,
        )
        .await
        .expect("a valid switch without an address rrset still answers")
        .response;
    assert!(matches!(
        flagged,
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }
    ));
    let plain = source
        .lookup(
            &origin,
            DEFAULT_VIEW_ID,
            &lower("plain.example.com."),
            RecordType::A,
        )
        .await
        .expect("normal NODATA")
        .response;
    assert!(matches!(
        plain,
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }
    ));
    let missing = source
        .lookup(
            &origin,
            DEFAULT_VIEW_ID,
            &lower("missing.example.com."),
            RecordType::A,
        )
        .await
        .expect("normal NXDOMAIN")
        .response;
    assert!(matches!(
        missing,
        AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }
    ));
    let positive = source
        .lookup(
            &origin,
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("normal positive answer")
        .response;
    let AuthorityResponse::Answer { answers, .. } = positive else {
        panic!("expected a positive answer, got {positive:?}");
    };
    assert_eq!(answers.len(), 1);
    assert_eq!(a_ip(&answers[0]), Ipv4Addr::new(192, 0, 2, 1));

    let error = source
        .snapshot(&origin)
        .await
        .err()
        .expect("corrupt weighted must still fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn corrupt_first_cname_owner_switch_fails_address_lookups_but_keeps_cname_answers() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    insert_name(&mut conn, zone_id, "target.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 10),
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = 'alias.example.com.'")
        .bind(zone_id)
        .execute(&mut corrupt)
        .await
        .expect("corrupt first CNAME owner switch");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    for record_type in [RecordType::A, RecordType::AAAA] {
        let error = source
            .lookup(
                &origin,
                DEFAULT_VIEW_ID,
                &lower("alias.example.com."),
                record_type,
            )
            .await
            .err()
            .expect("corrupt first CNAME owner switch must fail an address lookup");
        assert!(is_invalid_zone(&error), "{record_type}: {error:#}");
    }
    let cname = source
        .lookup(
            &origin,
            DEFAULT_VIEW_ID,
            &lower("alias.example.com."),
            RecordType::CNAME,
        )
        .await
        .expect("a CNAME query does not consume the address weight switch")
        .response;
    let AuthorityResponse::Answer { answers, .. } = cname else {
        panic!("expected a CNAME answer, got {cname:?}");
    };
    assert_eq!(answers.len(), 1);
    assert!(matches!(answers[0].data, RData::CNAME(_)));

    let error = source
        .snapshot(&origin)
        .await
        .err()
        .expect("corrupt switch must still fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn corrupt_stored_owner_switch_fails_wildcard_and_cname_lookups_without_address_rows() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    insert_name(&mut conn, zone_id, "target.example.com.", false).await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    for name in ["*.example.com.", "target.example.com."] {
        sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = ?2")
            .bind(zone_id)
            .bind(name)
            .execute(&mut corrupt)
            .await
            .expect("corrupt stored owner switch");
    }
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    for name in ["foo.example.com.", "alias.example.com."] {
        let error = source
            .lookup(&origin, DEFAULT_VIEW_ID, &lower(name), RecordType::A)
            .await
            .err()
            .expect("corrupt stored owner weighted must fail a lazy address lookup");
        assert!(is_invalid_zone(&error), "{name}: {error:#}");
    }
}

#[tokio::test]
async fn corrupt_stored_wildcard_cname_switch_fails_address_lookups_but_keeps_cname_answers() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_cname(&mut conn, zone_id, "*.example.com.", "target.example.com.").await;
    insert_name(&mut conn, zone_id, "wild.example.com.", false).await;
    insert_name(&mut conn, zone_id, "*.wild.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "*.wild.example.com.",
        "target.example.com.",
    )
    .await;
    insert_name(&mut conn, zone_id, "target.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = '*.example.com.'")
        .bind(zone_id)
        .execute(&mut corrupt)
        .await
        .expect("corrupt wildcard owner switch");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    for record_type in [RecordType::A, RecordType::AAAA] {
        let error = source
            .lookup(
                &origin,
                DEFAULT_VIEW_ID,
                &lower("foo.example.com."),
                record_type,
            )
            .await
            .err()
            .expect("corrupt wildcard weighted must fail a lazy address lookup through its CNAME");
        assert!(is_invalid_zone(&error), "{error:#}");
    }

    let cname = source
        .lookup(
            &origin,
            DEFAULT_VIEW_ID,
            &lower("foo.example.com."),
            RecordType::CNAME,
        )
        .await
        .expect("the switch applies only to address queries")
        .response;
    assert!(matches!(
        cname,
        AuthorityResponse::Answer { ref answers, .. }
            if answers.len() == 1 && answers[0].record_type() == RecordType::CNAME
    ));

    let normal = source
        .lookup(
            &origin,
            DEFAULT_VIEW_ID,
            &lower("bar.wild.example.com."),
            RecordType::A,
        )
        .await
        .expect("a normal wildcard CNAME still chases to its target")
        .response;
    let AuthorityResponse::Answer { answers, .. } = normal else {
        panic!("expected a wildcard CNAME answer, got {normal:?}");
    };
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0].record_type(), RecordType::CNAME);
    assert_eq!(a_ip(&answers[1]), Ipv4Addr::new(192, 0, 2, 1));
}

#[tokio::test]
async fn corrupt_intermediate_cname_owner_switch_fails_lazy_address_lookups() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(&mut conn, zone_id, "alias.example.com.", "mid.example.com.").await;
    insert_name(&mut conn, zone_id, "mid.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "mid.example.com.",
        "target.example.com.",
    )
    .await;
    insert_name(&mut conn, zone_id, "target.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = 'mid.example.com.'")
        .bind(zone_id)
        .execute(&mut corrupt)
        .await
        .expect("corrupt intermediate owner switch");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    for record_type in [RecordType::A, RecordType::AAAA] {
        let error = source
            .lookup(
                &origin,
                DEFAULT_VIEW_ID,
                &lower("alias.example.com."),
                record_type,
            )
            .await
            .err()
            .expect("corrupt intermediate CNAME owner must fail a lazy address lookup");
        assert!(is_invalid_zone(&error), "{error:#}");
    }
}

#[tokio::test]
async fn corrupt_glue_record_weight_is_ignored_by_lazy_mx_but_refused_by_snapshot_build() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "mx.example.com.", false).await;
    weighted_name(&mut conn, zone_id, "mail.example.com.").await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "mx.example.com.",
        RecordType::MX,
        60,
        &[(
            1,
            RData::MX(MX::new(
                10,
                Name::from_str("mail.example.com.").expect("mx target"),
            )),
        )],
    )
    .await;
    weighted_a(
        &mut conn,
        zone_id,
        "mail.example.com.",
        &[(1, Ipv4Addr::new(192, 0, 2, 25))],
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query(
        "UPDATE records SET weight = 101 WHERE rrset_id IN (\
         SELECT id FROM rrsets WHERE zone_id = ?1 AND name = 'mail.example.com.' \
         AND record_type = 1)",
    )
    .bind(zone_id)
    .execute(&mut corrupt)
    .await
    .expect("corrupt glue weight");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let response = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("mx.example.com."),
            RecordType::MX,
        )
        .await
        .expect("lazy glue ignores a weight it never consumes")
        .response;
    let AuthorityResponse::Answer {
        answers,
        additionals,
    } = response
    else {
        panic!("expected an MX answer, got {response:?}");
    };
    assert_eq!(answers.len(), 1);
    assert_eq!(additionals.len(), 1);
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .err()
        .expect("snapshot build still validates every stored weight");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn corrupt_referral_and_non_address_weights_are_ignored_by_lazy_reads() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "sub.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "sub.example.com.",
        RecordType::NS,
        60,
        &[
            (
                1,
                RData::NS(NS(
                    Name::from_str("ns1.sub.example.com.").expect("ns target")
                )),
            ),
            (
                1,
                RData::NS(NS(
                    Name::from_str("ns2.sub.example.com.").expect("ns target")
                )),
            ),
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "txt.example.com.", false).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "txt.example.com.",
        RecordType::TXT,
        60,
        &[
            (
                1,
                RData::TXT(TXT::try_new(vec![b"one".to_vec()].into_iter()).expect("txt")),
            ),
            (
                1,
                RData::TXT(TXT::try_new(vec![b"two".to_vec()].into_iter()).expect("txt")),
            ),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query(
        "UPDATE records SET weight = 101 WHERE rrset_id IN (\
         SELECT id FROM rrsets WHERE zone_id = ?1 AND name IN ('sub.example.com.', 'txt.example.com.'))",
    )
    .bind(zone_id)
    .execute(&mut corrupt)
    .await
    .expect("corrupt non-address weights");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), FULL_ANY);
    let referral = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("sub.example.com."),
            RecordType::NS,
        )
        .await
        .expect("lazy referral ignores weights")
        .response;
    assert!(matches!(
        referral,
        AuthorityResponse::Referral { ref authorities, .. } if authorities.len() == 2
    ));
    let txt = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("txt.example.com."),
            RecordType::TXT,
        )
        .await
        .expect("lazy TXT ignores weights")
        .response;
    assert!(matches!(
        txt,
        AuthorityResponse::Answer { ref answers, .. } if answers.len() == 2
    ));
    let any = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("txt.example.com."),
            RecordType::ANY,
        )
        .await
        .expect("lazy full ANY ignores weights")
        .response;
    assert!(matches!(
        any,
        AuthorityResponse::Answer { ref answers, .. } if answers.len() == 2
    ));
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .err()
        .expect("snapshot build still refuses corrupt weights");
    assert!(is_invalid_zone(&error), "{error:#}");
}
