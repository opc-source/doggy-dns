//! Read-only SQLite zone source.
//!
//! Every read runs on a read-only connection; the zone row, its cuts and the
//! answer come from one read transaction, so the serial returned with an answer
//! is the snapshot that answer was derived from.

use crate::query::answer;
use crate::store::SqlStore;
use crate::zone::{ZoneRow, load_cuts, load_zone, zone_has_dnssec};
use crate::{LoadMode, LookupResult, ZoneMetadata, ZoneSource};
use anyhow::Result;
use async_trait::async_trait;
use hickory_proto::rr::{LowerName, RecordType};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Acquire, SqliteConnection, SqlitePool};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

pub use crate::error::{
    InvalidZoneError, SignedZoneError, is_invalid_zone, is_permanent_zone_error, is_signed_zone,
};
pub use crate::query::SqlSourceConfig;
pub use crate::snapshot::ZoneSnapshot;
use crate::snapshot::build_snapshot;

pub struct SqlZoneSource {
    pool: SqlitePool,
    options: SqliteConnectOptions,
    config: SqlSourceConfig,
}

/// What startup read for one configured zone, selected by its `load_mode`.
pub(crate) enum LoadedZone {
    Lazy(Box<ZoneMetadata>),
    Snapshot(Box<ZoneSnapshot>),
}

impl SqlZoneSource {
    pub fn connect(url: &str, max_connections: u32, config: SqlSourceConfig) -> Result<Self> {
        let options = SqliteConnectOptions::from_str(url)?.read_only(true);
        // Lazy pool: a temporarily unreachable database must not abort startup;
        // the first metadata/lookup call reports the error and the refresh task
        // installs the zones once the database returns.
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_lazy_with(options.clone());
        Ok(Self {
            pool,
            options,
            config,
        })
    }

    pub fn options(&self) -> &SqliteConnectOptions {
        &self.options
    }

    pub async fn metadata_on(
        &self,
        conn: &mut SqliteConnection,
        origin: &LowerName,
    ) -> Result<Option<ZoneMetadata>> {
        // The zone row supplies the SOA, the serial and the zone's mode
        // (`authoritative`); the cuts come with it from the same snapshot.
        let Some(zone) = load_zone(conn, origin).await? else {
            return Ok(None);
        };
        Ok(Some(metadata_for_zone(conn, origin, zone).await?))
    }

    /// Load one configured zone for startup in a single transaction. The row's
    /// load mode decides whether only metadata or the whole snapshot is read, so
    /// a snapshot zone does not load its cuts twice.
    pub(crate) async fn load(
        &self,
        origin: &LowerName,
        metadata_timeout: Duration,
        build_timeout: Duration,
    ) -> Result<Option<LoadedZone>> {
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let zone = match tokio::time::timeout(metadata_timeout, load_zone(&mut tx, origin)).await {
            Ok(zone) => zone?,
            Err(_) => anyhow::bail!("zone row read timed out"),
        };
        let Some(zone) = zone else {
            return Ok(None);
        };
        let loaded = match zone.load_mode {
            LoadMode::Lazy => {
                let metadata = tokio::time::timeout(
                    metadata_timeout,
                    metadata_for_zone(&mut tx, origin, zone),
                )
                .await
                .map_err(|_| anyhow::anyhow!("zone metadata read timed out"))??;
                LoadedZone::Lazy(Box::new(metadata))
            }
            LoadMode::Snapshot => {
                let snapshot = tokio::time::timeout(build_timeout, build_snapshot(&mut tx, zone))
                    .await
                    .map_err(|_| anyhow::anyhow!("zone snapshot build timed out"))??;
                LoadedZone::Snapshot(Box::new(snapshot))
            }
        };
        tx.commit().await?;
        Ok(Some(loaded))
    }

    /// One zone's metadata in its own read transaction. A test helper: startup
    /// and refresh read through [`Self::load`] and [`Self::metadata_on`]
    /// instead: a snapshot zone needs its row and data from one transaction.
    pub async fn metadata(&self, origin: &LowerName) -> Result<Option<ZoneMetadata>> {
        let mut conn = self.pool.acquire().await?;
        // The zone row and its cuts must come from one snapshot: a cut list read
        // after a concurrent commit could disagree with the SOA beside it.
        let mut tx = conn.begin().await?;
        let metadata = self.metadata_on(&mut tx, origin).await?;
        tx.commit().await?;
        Ok(metadata)
    }

    /// Load one whole zone in its own read transaction. A test helper: startup
    /// builds a configured zone through [`Self::load`], which reads the row and
    /// the data it selects in one transaction.
    pub async fn snapshot(&self, origin: &LowerName) -> Result<Option<ZoneSnapshot>> {
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let snapshot = self.snapshot_on(&mut tx, origin).await?;
        tx.commit().await?;
        Ok(snapshot)
    }

    /// The same load on a caller's transaction, so a refresh round sees one
    /// database snapshot across its zones.
    pub async fn snapshot_on(
        &self,
        conn: &mut SqliteConnection,
        origin: &LowerName,
    ) -> Result<Option<ZoneSnapshot>> {
        let Some(zone) = load_zone(conn, origin).await? else {
            return Ok(None);
        };
        Ok(Some(build_snapshot(conn, zone).await?))
    }
}

async fn metadata_for_zone(
    conn: &mut SqliteConnection,
    origin: &LowerName,
    zone: ZoneRow,
) -> Result<ZoneMetadata> {
    // Spec §8.4: this phase serves unsigned zones only. A zone carrying any
    // DNSSEC RRset is refused at load, in the same transaction that read the
    // zone, so startup (build) fails for it and the refresh logs and skips it,
    // rather than serving a zone whose signatures this source cannot interpret.
    if zone_has_dnssec(conn, zone.id).await? {
        return Err(anyhow::Error::new(SignedZoneError {
            origin: origin.clone(),
        }));
    }
    let cuts = load_cuts(conn, zone.id, origin).await?;
    Ok(ZoneMetadata::new(
        zone.origin,
        zone.soa_ttl,
        zone.soa,
        Arc::new(cuts),
        zone.authoritative,
        zone.load_mode,
    ))
}

#[async_trait]
impl ZoneSource for SqlZoneSource {
    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<LookupResult> {
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let Some(zone) = load_zone(&mut tx, origin).await? else {
            anyhow::bail!("zone {origin} not found");
        };
        let serial = zone.serial;
        let response = {
            let mut store = SqlStore::new(&mut tx, zone.id, &zone.origin);
            answer(&self.config, &zone, &mut store, name, record_type).await?
        };
        tx.commit().await?;
        Ok(LookupResult { serial, response })
    }
}
