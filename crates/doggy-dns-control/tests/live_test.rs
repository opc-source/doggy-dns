#![allow(clippy::disallowed_methods)]

use doggy_dns_control::live::{LiveState, SqlSignal, SqlZoneSignal};

/// The zone signal reports one thing: how many names this process subscribed.
/// Instance data lives in the Nacos client's cache, so there is no cache size
/// or push timestamp to report.
#[test]
fn nacos_zone_signal_reports_subscribed_services() {
    let mut live = LiveState::new();
    live.register_nacos_zone("nacos.local", || 7);

    let snapshot = live.snapshot();
    let signal = &snapshot["signals"]["nacos.nacos.local"];
    assert_eq!(signal["subscribedServices"], 7);
    assert!(
        signal.get("lastPushSecondsAgo").is_none(),
        "the zone signal carries no push freshness"
    );
    assert!(
        signal.get("cachedServices").is_none(),
        "the signal does not pretend to count a cache doggy-dns does not keep"
    );
    assert!(
        snapshot.get("logs").is_none(),
        "the snapshot behind /readyz carries no log filter state"
    );
}

#[test]
fn xdp_signal_reports_attach_state() {
    let mut live = LiveState::new();
    live.register_xdp(|| true);

    let snapshot = live.snapshot();
    assert_eq!(snapshot["signals"]["xdp"]["attached"], true);
}

/// A SQL plugin's signal carries each loaded zone's counters under camelCase
/// keys, so the typed structs and the README's rendered shape cannot drift.
#[test]
fn sql_signal_reports_every_zone_under_camel_case_keys() {
    let mut live = LiveState::new();
    live.register_sql("sql[0][example.com.,example.org.]", || SqlSignal {
        configured: 2,
        loaded: 2,
        refresh_failures: 1,
        poll_age_secs: Some(3),
        source_down: true,
        zones: vec![
            SqlZoneSignal {
                origin: "example.com.".to_string(),
                serial: 7,
                authoritative: true,
                epoch: 2,
                metadata_age_secs: 4,
                entries: 3,
                bytes: 1234,
                retired_entries: 1,
                retired_bytes: 99,
                hits: 11,
                misses: 5,
                stale_hits: 2,
                outage_stale_hits: 2,
                retired_hits: 3,
                refreshes: 1,
                failures: 4,
                rejected_stale: 6,
                rejected_inflight: 0,
                in_flight: 0,
            },
            SqlZoneSignal {
                origin: "example.org.".to_string(),
                serial: 9,
                authoritative: false,
                epoch: 0,
                metadata_age_secs: 0,
                entries: 1,
                bytes: 10,
                hits: 0,
                misses: 1,
                stale_hits: 0,
                refreshes: 0,
                failures: 0,
                rejected_stale: 0,
                rejected_inflight: 0,
                in_flight: 0,
                ..Default::default()
            },
        ],
    });

    let snapshot = live.snapshot();
    let zone = &snapshot["signals"]["sql[0][example.com.,example.org.]"]["zones"][0];
    assert_eq!(zone["origin"], "example.com.");
    assert_eq!(zone["serial"], 7);
    assert_eq!(zone["authoritative"], true, "an owner zone");
    assert_eq!(zone["epoch"], 2);
    assert_eq!(zone["metadataAgeSecs"], 4);
    assert_eq!(zone["entries"], 3);
    assert_eq!(zone["bytes"], 1234);
    assert_eq!(zone["hits"], 11);
    assert_eq!(zone["misses"], 5);
    assert_eq!(zone["staleHits"], 2, "snake_case fields render camelCase");
    assert_eq!(zone["outageStaleHits"], 2);
    assert_eq!(zone["retiredHits"], 3);
    assert_eq!(zone["retiredEntries"], 1);
    assert_eq!(zone["retiredBytes"], 99);
    assert_eq!(zone["refreshes"], 1);
    assert_eq!(zone["failures"], 4);
    assert_eq!(zone["rejectedStale"], 6);
    assert!(
        zone.get("stale_hits").is_none(),
        "the rendered zone carries no snake_case key"
    );
    let overlay = &snapshot["signals"]["sql[0][example.com.,example.org.]"]["zones"][1];
    assert_eq!(
        overlay["authoritative"], false,
        "the per-zone mode comes from the database, not the plugin"
    );
    let signal = &snapshot["signals"]["sql[0][example.com.,example.org.]"];
    assert_eq!(signal["configured"], 2);
    assert_eq!(signal["loaded"], 2);
    assert_eq!(signal["refreshFailures"], 1);
    assert_eq!(signal["pollAgeSecs"], 3);
    assert_eq!(signal["sourceDown"], true);
}

/// A plugin whose database has not answered yet has no loaded zone: the signal
/// reports the configured count and an empty array rather than inventing a
/// placeholder zone.
#[test]
fn sql_signal_with_no_loaded_zone_renders_an_empty_list() {
    let mut live = LiveState::new();
    live.register_sql("sql[0][example.com.]", || SqlSignal {
        configured: 1,
        loaded: 0,
        refresh_failures: 0,
        poll_age_secs: None,
        zones: Vec::new(),
        ..Default::default()
    });

    let snapshot = live.snapshot();
    let signal = &snapshot["signals"]["sql[0][example.com.]"];
    assert_eq!(signal["configured"], 1);
    assert_eq!(signal["loaded"], 0);
    assert!(signal["pollAgeSecs"].is_null());
    assert_eq!(signal["zones"], serde_json::json!([]));
}
