#![allow(clippy::disallowed_methods)]

use doggy_dns_control::live::LiveState;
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

/// A registered probe is rendered as-is under its signal name; the binary owns
/// any domain-specific shape such as the SQL snapshot rendering.
#[test]
fn registered_signal_is_rendered_under_its_name() {
    let mut live = LiveState::new();
    live.register(
        "sql[0][example.com.]",
        || serde_json::json!({"configured": 1, "loaded": 0}),
    );

    let snapshot = live.snapshot();
    assert_eq!(snapshot["signals"]["sql[0][example.com.]"]["configured"], 1);
    assert_eq!(snapshot["signals"]["sql[0][example.com.]"]["loaded"], 0);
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
