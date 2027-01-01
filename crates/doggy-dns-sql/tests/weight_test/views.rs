use super::*;

#[tokio::test]
async fn views_union_the_name_switch_and_invalid_data_fails_closed() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    insert_name_in(&mut conn, zone_id, "city", "www.example.com.", false).await;
    weighted_a_in(
        &mut conn,
        zone_id,
        "city",
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 3)),
            (5, Ipv4Addr::new(192, 0, 2, 4)),
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "other.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "other.example.com.",
        Ipv4Addr::new(192, 0, 2, 9),
    )
    .await;
    conn.close().await.expect("close writer");

    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("catalog"),
    );
    let city = views.id("city").expect("city view");
    let source =
        SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default(), Arc::clone(&views))
            .expect("connect");
    let response = source
        .lookup(
            &lower("example.com."),
            city,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, _, weights) = weighted_tail(&response);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 5]);
    let index = pick_weighted_index(answers.len(), 0, weights).expect("one positive weight wins");
    assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 4));

    let snapshot = snapshot_of(&source).await;
    let response = snapshot
        .answer(
            &SqlSourceConfig::default(),
            city,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot city answer");
    let (answers, _, weights) = weighted_tail(&response);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 5]);
    let index = pick_weighted_index(answers.len(), 0, weights).expect("one positive weight wins");
    assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 4));

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = 'www.example.com.'")
        .bind(zone_id)
        .execute(&mut corrupt)
        .await
        .expect("corrupt name switch");
    corrupt.close().await.expect("close corrupt writer");

    let error = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .err()
        .expect("corrupt weighted must fail lazy lookup");
    assert!(is_invalid_zone(&error), "{error:#}");
    // Lazy failure is scoped to the corrupt name; a sibling name still answers.
    let other = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("other.example.com."),
            RecordType::A,
        )
        .await
        .expect("a sibling name is unaffected by another name's corrupt switch");
    assert!(matches!(other.response, AuthorityResponse::Answer { .. }));
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .err()
        .expect("corrupt weighted must fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn lazy_and_snapshot_weighted_answers_agree_across_views_wildcard_cname_and_any() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;

    // A view RRset wins, while the switch is the selected view union default.
    insert_name(&mut conn, zone, "view-on.example.com.", false).await;
    set_name_weighted(&mut conn, zone, "default", "view-on.example.com.", true).await;
    weighted_a(
        &mut conn,
        zone,
        "view-on.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    insert_name_in(&mut conn, zone, "city", "view-on.example.com.", false).await;
    weighted_a_in(
        &mut conn,
        zone,
        "city",
        "view-on.example.com.",
        &[
            (10, Ipv4Addr::new(10, 0, 0, 1)),
            (0, Ipv4Addr::new(10, 0, 0, 2)),
        ],
    )
    .await;

    // A view switch turns weighting on where `default` leaves it off.
    insert_name(&mut conn, zone, "view-city-on.example.com.", false).await;
    weighted_a(
        &mut conn,
        zone,
        "view-city-on.example.com.",
        &[(0, Ipv4Addr::new(192, 0, 2, 3))],
    )
    .await;
    insert_name_in(&mut conn, zone, "city", "view-city-on.example.com.", false).await;
    set_name_weighted(&mut conn, zone, "city", "view-city-on.example.com.", true).await;
    weighted_a_in(
        &mut conn,
        zone,
        "city",
        "view-city-on.example.com.",
        &[
            (0, Ipv4Addr::new(10, 0, 0, 3)),
            (5, Ipv4Addr::new(10, 0, 0, 4)),
        ],
    )
    .await;

    // A switched view whose candidates are all zero answers NODATA; the plain
    // view still returns its records unchanged.
    insert_name(&mut conn, zone, "view-drained.example.com.", false).await;
    weighted_a(
        &mut conn,
        zone,
        "view-drained.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 5)),
            (5, Ipv4Addr::new(192, 0, 2, 6)),
        ],
    )
    .await;
    insert_name_in(&mut conn, zone, "city", "view-drained.example.com.", false).await;
    set_name_weighted(&mut conn, zone, "city", "view-drained.example.com.", true).await;
    weighted_a_in(
        &mut conn,
        zone,
        "city",
        "view-drained.example.com.",
        &[
            (0, Ipv4Addr::new(10, 0, 0, 5)),
            (0, Ipv4Addr::new(10, 0, 0, 6)),
        ],
    )
    .await;

    // Wildcards carry the stored `*` owner's switch.
    insert_name(&mut conn, zone, "wild.example.com.", false).await;
    weighted_name(&mut conn, zone, "*.wild.example.com.").await;
    weighted_a(
        &mut conn,
        zone,
        "*.wild.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 7)),
            (1, Ipv4Addr::new(192, 0, 2, 8)),
        ],
    )
    .await;
    insert_name(&mut conn, zone, "viewwild.example.com.", false).await;
    insert_name(&mut conn, zone, "*.viewwild.example.com.", false).await;
    weighted_a(
        &mut conn,
        zone,
        "*.viewwild.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 9)),
            (5, Ipv4Addr::new(192, 0, 2, 10)),
        ],
    )
    .await;
    insert_name_in(&mut conn, zone, "city", "*.viewwild.example.com.", false).await;
    set_name_weighted(&mut conn, zone, "city", "*.viewwild.example.com.", true).await;
    weighted_a_in(
        &mut conn,
        zone,
        "city",
        "*.viewwild.example.com.",
        &[
            (0, Ipv4Addr::new(10, 0, 0, 9)),
            (5, Ipv4Addr::new(10, 0, 0, 10)),
        ],
    )
    .await;

    // CNAME chains carry the final stored target's switch, not the alias's.
    insert_name(&mut conn, zone, "alias.example.com.", false).await;
    insert_cname(&mut conn, zone, "alias.example.com.", "target.example.com.").await;
    weighted_name(&mut conn, zone, "target.example.com.").await;
    weighted_a(
        &mut conn,
        zone,
        "target.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 11)),
            (5, Ipv4Addr::new(192, 0, 2, 12)),
        ],
    )
    .await;
    insert_name(&mut conn, zone, "alias-plain.example.com.", false).await;
    set_name_weighted(&mut conn, zone, "default", "alias-plain.example.com.", true).await;
    insert_cname(
        &mut conn,
        zone,
        "alias-plain.example.com.",
        "target-plain.example.com.",
    )
    .await;
    insert_name(&mut conn, zone, "target-plain.example.com.", false).await;
    weighted_a(
        &mut conn,
        zone,
        "target-plain.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 13)),
            (5, Ipv4Addr::new(192, 0, 2, 14)),
        ],
    )
    .await;
    insert_name(&mut conn, zone, "alias-view.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone,
        "alias-view.example.com.",
        "target-view.example.com.",
    )
    .await;
    insert_name(&mut conn, zone, "target-view.example.com.", false).await;
    weighted_a(
        &mut conn,
        zone,
        "target-view.example.com.",
        &[(0, Ipv4Addr::new(192, 0, 2, 15))],
    )
    .await;
    insert_name_in(&mut conn, zone, "city", "target-view.example.com.", false).await;
    set_name_weighted(&mut conn, zone, "city", "target-view.example.com.", true).await;
    weighted_a_in(
        &mut conn,
        zone,
        "city",
        "target-view.example.com.",
        &[
            (0, Ipv4Addr::new(10, 0, 0, 15)),
            (5, Ipv4Addr::new(10, 0, 0, 16)),
        ],
    )
    .await;
    insert_name(&mut conn, zone, "alias-drained.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone,
        "alias-drained.example.com.",
        "target-drained.example.com.",
    )
    .await;
    weighted_name(&mut conn, zone, "target-drained.example.com.").await;
    weighted_a(
        &mut conn,
        zone,
        "target-drained.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 17)),
            (0, Ipv4Addr::new(192, 0, 2, 18)),
        ],
    )
    .await;

    // Full ANY ignores the switch and keeps every stored record.
    weighted_name(&mut conn, zone, "any.example.com.").await;
    weighted_a(
        &mut conn,
        zone,
        "any.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 19)),
            (0, Ipv4Addr::new(192, 0, 2, 20)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("catalog"),
    );
    let city = views.id("city").expect("city view");
    let source =
        SqlZoneSource::connect(&db.url(), 4, FULL_ANY, Arc::clone(&views)).expect("connect source");
    let snapshot = snapshot_of(&source).await;
    let origin = lower("example.com.");

    let cases = [
        (
            "view-on.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Weighted {
                start: 0,
                weights: &[0, 5],
            },
        ),
        (
            "view-on.example.com.",
            RecordType::A,
            city,
            Expect::Weighted {
                start: 0,
                weights: &[10, 0],
            },
        ),
        (
            "view-on.example.com.",
            RecordType::ANY,
            city,
            Expect::Plain { records: 2 },
        ),
        (
            "view-city-on.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Plain { records: 1 },
        ),
        (
            "view-city-on.example.com.",
            RecordType::A,
            city,
            Expect::Weighted {
                start: 0,
                weights: &[0, 5],
            },
        ),
        (
            "view-drained.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Plain { records: 2 },
        ),
        (
            "view-drained.example.com.",
            RecordType::A,
            city,
            Expect::NoData,
        ),
        (
            "view-drained.example.com.",
            RecordType::ANY,
            city,
            Expect::Plain { records: 2 },
        ),
        (
            "foo.wild.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Weighted {
                start: 0,
                weights: &[0, 1],
            },
        ),
        (
            "x.viewwild.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Plain { records: 2 },
        ),
        (
            "x.viewwild.example.com.",
            RecordType::A,
            city,
            Expect::Weighted {
                start: 0,
                weights: &[0, 5],
            },
        ),
        (
            "alias.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Weighted {
                start: 1,
                weights: &[0, 5],
            },
        ),
        (
            "alias.example.com.",
            RecordType::CNAME,
            DEFAULT_VIEW_ID,
            Expect::Plain { records: 1 },
        ),
        (
            "alias-plain.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Plain { records: 3 },
        ),
        (
            "alias-view.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::Plain { records: 2 },
        ),
        (
            "alias-view.example.com.",
            RecordType::A,
            city,
            Expect::Weighted {
                start: 1,
                weights: &[0, 5],
            },
        ),
        (
            "alias-drained.example.com.",
            RecordType::A,
            DEFAULT_VIEW_ID,
            Expect::ChainedNegative { answers: 1 },
        ),
        (
            "any.example.com.",
            RecordType::ANY,
            DEFAULT_VIEW_ID,
            Expect::Plain { records: 2 },
        ),
    ];
    for (qname, qtype, view, expect) in cases {
        let label = format!("{qname} {qtype} view={view}");
        let lazy = source
            .lookup(&origin, view, &lower(qname), qtype)
            .await
            .expect("lazy lookup")
            .response;
        let fast = snapshot
            .answer(&FULL_ANY, view, &lower(qname), qtype)
            .await
            .expect("snapshot answer");
        assert_eq!(
            format!("{lazy:?}"),
            format!("{fast:?}"),
            "{label}: lazy and snapshot must agree"
        );
        assert_expect(&lazy, &expect, &label);
    }
}
