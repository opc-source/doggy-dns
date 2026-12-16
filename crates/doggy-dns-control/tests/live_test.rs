#![allow(clippy::disallowed_methods)]

use doggy_dns_control::live::{
    LazyZoneSignal, LiveState, SnapshotZoneSignal, SqlSignal, SqlZoneSignal,
};
use doggy_dns_control::{AclPolicy, AclState, LogLevelState, RrlPolicy, RrlState};

/// The Nacos plugin signal reports one thing: how many names this process
/// subscribed. Instance data lives in the Nacos client's cache, so there is no
/// cache size or push timestamp to report. The watcher is shared by every zone
/// of the plugin, so the key is the plugin label, not a zone suffix.
#[test]
fn nacos_signal_reports_subscribed_services() {
    let mut live = LiveState::new();
    live.register_nacos("nacos[0]", || 7);

    let snapshot = live.snapshot();
    let signal = &snapshot["signals"]["nacos[0]"];
    assert_eq!(signal["subscribedServices"], 7);
    assert!(
        signal.get("lastPushSecondsAgo").is_none(),
        "the plugin signal carries no push freshness"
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
                mode: "snapshot".to_string(),
                epoch: 2,
                metadata_age_secs: 4,
                lazy: None,
                snapshot: Some(SnapshotZoneSignal {
                    records: 42,
                    bytes: 4096,
                    builds: 2,
                    build_failures: 1,
                    lookups: 11,
                    lookup_failures: 1,
                }),
            },
            SqlZoneSignal {
                origin: "example.org.".to_string(),
                serial: 9,
                authoritative: false,
                mode: "lazy".to_string(),
                epoch: 0,
                metadata_age_secs: 0,
                lazy: Some(LazyZoneSignal {
                    entries: 1,
                    bytes: 10,
                    retired_entries: 2,
                    retired_bytes: 20,
                    hits: 12,
                    stale_hits: 3,
                    outage_stale_hits: 1,
                    retired_hits: 4,
                    refreshes: 5,
                    failures: 6,
                    rejected_stale: 7,
                    rejected_inflight: 8,
                    in_flight: 9,
                    misses: 1,
                }),
                snapshot: None,
            },
        ],
    });

    let snapshot = live.snapshot();
    let zone = &snapshot["signals"]["sql[0][example.com.,example.org.]"]["zones"][0];
    assert_eq!(zone["origin"], "example.com.");
    assert_eq!(zone["serial"], 7);
    assert_eq!(zone["authoritative"], true, "an owner zone");
    assert_eq!(zone["mode"], "snapshot");
    assert_eq!(zone["epoch"], 2);
    assert_eq!(zone["metadataAgeSecs"], 4);
    assert!(
        zone.get("lazy").is_none(),
        "snapshot zones have no lazy block"
    );
    let snapshot_block = &zone["snapshot"];
    assert_eq!(snapshot_block["records"], 42);
    assert_eq!(snapshot_block["bytes"], 4096);
    assert_eq!(snapshot_block["builds"], 2);
    assert_eq!(snapshot_block["buildFailures"], 1);
    assert_eq!(snapshot_block["lookups"], 11);
    assert_eq!(snapshot_block["lookupFailures"], 1);
    assert!(
        snapshot_block.get("ageSecs").is_none(),
        "snapshot age is the common metadataAgeSecs"
    );
    assert!(
        zone.get("stale_hits").is_none(),
        "the rendered zone carries no snake_case key"
    );
    let overlay = &snapshot["signals"]["sql[0][example.com.,example.org.]"]["zones"][1];
    assert_eq!(
        overlay["authoritative"], false,
        "the per-zone mode comes from the database, not the plugin"
    );
    assert_eq!(overlay["mode"], "lazy");
    assert!(
        overlay.get("snapshot").is_none(),
        "lazy zones have no snapshot block"
    );
    assert_eq!(overlay["lazy"]["entries"], 1);
    assert_eq!(overlay["lazy"]["bytes"], 10);
    assert_eq!(overlay["lazy"]["misses"], 1);
    assert_eq!(overlay["lazy"]["retiredEntries"], 2);
    assert_eq!(overlay["lazy"]["retiredBytes"], 20);
    assert_eq!(overlay["lazy"]["hits"], 12);
    assert_eq!(overlay["lazy"]["staleHits"], 3);
    assert_eq!(overlay["lazy"]["outageStaleHits"], 1);
    assert_eq!(overlay["lazy"]["retiredHits"], 4);
    assert_eq!(overlay["lazy"]["refreshes"], 5);
    assert_eq!(overlay["lazy"]["failures"], 6);
    assert_eq!(overlay["lazy"]["rejectedStale"], 7);
    assert_eq!(overlay["lazy"]["rejectedInflight"], 8);
    assert_eq!(overlay["lazy"]["inFlight"], 9);
    assert!(
        overlay["lazy"].get("rejected_inflight").is_none(),
        "the nested lazy block is camelCase too"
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

/// The MCP runtime status carries the ACL and RRL blocks; the untagged snapshot
/// behind `/readyz` does not, because that probe answers "is this instance
/// serving?", not "what policy is it enforcing?".
#[test]
fn mcp_snapshot_carries_controls_but_readyz_does_not() {
    let live = LiveState::new();
    let logs = LogLevelState {
        stdout: Some("info".to_string()),
        otlp: None,
    };
    let acl = AclState {
        policy: AclPolicy::default(),
        denied: 3,
        dropped: 1,
    };

    let rrl = RrlState {
        policy: RrlPolicy::default(),
        candidates: 10,
        exempt: 0,
        over_limit: 5,
        dropped: 2,
        truncated: 1,
        logged: 2,
    };

    let snapshot = live.snapshot_with_controls(logs, acl, rrl);
    assert_eq!(snapshot["acl"]["policy"]["enabled"], false);
    assert_eq!(snapshot["acl"]["denied"], 3);
    assert_eq!(snapshot["acl"]["dropped"], 1);
    assert_eq!(snapshot["rrl"]["policy"]["enabled"], false);
    assert_eq!(snapshot["rrl"]["overLimit"], 5);
    assert_eq!(snapshot["rrl"]["dropped"], 2);
    assert_eq!(snapshot["rrl"]["truncated"], 1);
    assert_eq!(snapshot["rrl"]["logged"], 2);

    let readyz = live.snapshot();
    assert!(
        readyz.get("acl").is_none(),
        "the snapshot behind /readyz carries no ACL state"
    );
    assert!(
        readyz.get("rrl").is_none(),
        "the snapshot behind /readyz carries no RRL state"
    );
}
