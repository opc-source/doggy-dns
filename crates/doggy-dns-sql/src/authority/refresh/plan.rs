//! Pure refresh planning: what a refreshed zone's metadata asks the authority
//! to do, without touching the handler or the retry table.

use crate::LoadMode;

/// The state of the handler currently installed for one refreshed zone.
#[derive(Clone, Copy, Debug)]
pub(super) struct InstalledZone {
    pub(super) mode: LoadMode,
    pub(super) serial: u32,
    pub(super) snapshot_pending: bool,
    pub(super) retry_pending: bool,
    pub(super) retry_allowed: bool,
}

/// What one refreshed zone's metadata asks the authority to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RefreshPlan {
    QueueNewLazy,
    QueueNewSnapshot,
    ApplyLazy,
    QueueSnapshotBuild,
    KeepSnapshot {
        retry_pending: bool,
        retry_allowed: bool,
    },
    QueueFlipBuild,
    KeepFlipRetry {
        retry_allowed: bool,
    },
    RejectModeChange,
    QueueFlipToLazy,
    QueueFlipToSnapshot,
}

/// Decide how a refreshed zone's metadata is applied, without touching the
/// handler or the retry table. The serial guard is the same RFC 1982 rule the
/// lazy handler applies: only a forward move is a change.
pub(super) fn plan_refresh(
    installed: Option<InstalledZone>,
    metadata_mode: LoadMode,
    metadata_serial: u32,
) -> RefreshPlan {
    use crate::lazy::SerialOrder;

    let Some(installed) = installed else {
        return match metadata_mode {
            LoadMode::Lazy => RefreshPlan::QueueNewLazy,
            LoadMode::Snapshot => RefreshPlan::QueueNewSnapshot,
        };
    };
    let order = SerialOrder::compare(installed.serial, metadata_serial);
    let advanced = order == SerialOrder::Newer;
    if installed.mode == metadata_mode {
        return match installed.mode {
            LoadMode::Lazy => RefreshPlan::ApplyLazy,
            LoadMode::Snapshot if advanced => RefreshPlan::QueueSnapshotBuild,
            LoadMode::Snapshot => RefreshPlan::KeepSnapshot {
                retry_pending: installed.retry_pending,
                retry_allowed: installed.retry_allowed,
            },
        };
    }
    if !advanced {
        // The accepted target survives cancellation of the metadata
        // transaction, even before the build has a retry entry.
        if order == SerialOrder::Same
            && installed.mode == LoadMode::Lazy
            && installed.snapshot_pending
        {
            return RefreshPlan::QueueFlipBuild;
        }
        if installed.mode == LoadMode::Lazy && installed.retry_pending {
            return RefreshPlan::KeepFlipRetry {
                retry_allowed: installed.retry_allowed,
            };
        }
        return RefreshPlan::RejectModeChange;
    }
    match metadata_mode {
        LoadMode::Lazy => RefreshPlan::QueueFlipToLazy,
        LoadMode::Snapshot => RefreshPlan::QueueFlipToSnapshot,
    }
}
