use doggy_dns_xdp::stats::{XdpStatsDelta, XdpStatsExt};
use doggy_dns_xdp::types::XdpStats;

#[test]
fn delta_of_the_first_snapshot_is_the_snapshot() {
    let current = XdpStats {
        hit: 3,
        negative_hit: 1,
        stale_hit: 6,
        miss: 2,
        expired: 4,
        drop: 5,
        acl_refused: 7,
        acl_dropped: 0,
        rrl_dropped: 0,
        rrl_truncated: 0,
        rrl_logged: 0,
    };

    let delta = current.delta_from(&XdpStats::default());

    assert_eq!(delta.hit, 3);
    assert_eq!(delta.negative_hit, 1);
    assert_eq!(delta.stale_hit, 6);
    assert_eq!(delta.miss, 2);
    assert_eq!(delta.expired, 4);
    assert_eq!(delta.drop, 5);
    assert_eq!(delta.acl_refused, 7);
    assert_eq!(delta.acl_dropped, 0);
    assert!(!delta.reset);
}

#[test]
fn delta_subtracts_previous_counts() {
    let previous = XdpStats {
        hit: 10,
        negative_hit: 2,
        stale_hit: 4,
        miss: 5,
        expired: 1,
        drop: 0,
        acl_refused: 2,
        acl_dropped: 5,
        rrl_dropped: 0,
        rrl_truncated: 0,
        rrl_logged: 0,
    };
    let current = XdpStats {
        hit: 13,
        negative_hit: 2,
        stale_hit: 7,
        miss: 8,
        expired: 1,
        drop: 1,
        acl_refused: 5,
        acl_dropped: 12,
        rrl_dropped: 0,
        rrl_truncated: 0,
        rrl_logged: 0,
    };

    let delta = current.delta_from(&previous);

    assert_eq!(delta.hit, 3);
    assert_eq!(delta.negative_hit, 0);
    assert_eq!(delta.stale_hit, 3);
    assert_eq!(delta.miss, 3);
    assert_eq!(delta.expired, 0);
    assert_eq!(delta.drop, 1);
    assert_eq!(delta.acl_refused, 3);
    assert_eq!(delta.acl_dropped, 7);
    assert!(!delta.reset);
}

#[test]
fn delta_flags_reset_when_a_counter_goes_backwards() {
    let previous = XdpStats {
        hit: 10,
        ..Default::default()
    };
    let current = XdpStats {
        hit: 2,
        miss: 1,
        ..Default::default()
    };

    let delta = current.delta_from(&previous);

    assert!(delta.reset);
    assert_eq!(delta.hit, 2);
    assert_eq!(delta.miss, 1);
}

#[test]
fn delta_flags_reset_when_acl_refused_goes_backwards() {
    // Only `acl_refused` moves backwards; every other counter is flat or
    // forward, so `reset` can only come from the `acl_refused` step.
    let previous = XdpStats {
        hit: 10,
        acl_refused: 9,
        ..Default::default()
    };
    let current = XdpStats {
        hit: 12,
        acl_refused: 4,
        ..Default::default()
    };

    let delta = current.delta_from(&previous);

    assert!(delta.reset);
    assert_eq!(delta.acl_refused, 4);
    assert_eq!(delta.hit, 2);
}

#[test]
fn delta_flags_reset_when_acl_dropped_goes_backwards() {
    // Only `acl_dropped` moves backwards; every other counter is flat, so
    // `reset` can only come from the `acl_dropped` step.
    let previous = XdpStats {
        acl_dropped: 7,
        ..Default::default()
    };
    let current = XdpStats {
        acl_dropped: 2,
        ..Default::default()
    };

    let delta = current.delta_from(&previous);

    assert!(delta.reset);
    assert_eq!(delta.acl_dropped, 2);
}

#[test]
fn entries_skip_zero_counters() {
    let delta = XdpStatsDelta {
        hit: 2,
        negative_hit: 0,
        stale_hit: 3,
        miss: 1,
        expired: 0,
        drop: 0,
        acl_refused: 2,
        acl_dropped: 4,
        rrl_dropped: 0,
        rrl_truncated: 0,
        rrl_logged: 0,
        reset: false,
    };

    let entries: Vec<_> = delta.entries().collect();

    assert_eq!(
        entries,
        vec![
            ("hit", 2),
            ("stale_hit", 3),
            ("miss", 1),
            ("acl_refused", 2),
            ("acl_dropped", 4)
        ]
    );
}

#[test]
fn emit_delta_reports_only_non_zero_changes() {
    use doggy_dns_xdp::stats::emit_delta;

    let mut previous = XdpStats::default();
    let mut recorded = Vec::new();

    emit_delta(
        &mut previous,
        XdpStats {
            hit: 1,
            ..Default::default()
        },
        &mut |label, count| recorded.push((label, count)),
    );

    assert_eq!(recorded, vec![("hit", 1)]);
    assert_eq!(previous.hit, 1);

    recorded.clear();
    emit_delta(
        &mut previous,
        XdpStats {
            hit: 3,
            miss: 2,
            ..Default::default()
        },
        &mut |label, count| recorded.push((label, count)),
    );

    assert_eq!(recorded, vec![("hit", 2), ("miss", 2)]);
    assert_eq!(previous.hit, 3);
}
