//! The `zones` row and the metadata reads that produce one.

use crate::error::invalid_zone;
use anyhow::Result;
use futures_util::TryStreamExt;
use hickory_proto::rr::rdata::SOA;
use hickory_proto::rr::{LowerName, Name};
use sqlx::{Row, SqliteConnection};
use std::collections::HashSet;

/// How one zone reads its data: `lazy` reads SQLite on a cache miss, `snapshot`
/// keeps the whole zone in memory and reads SQLite only at load/refresh. It is
/// the `zones.load_mode` column, so it travels with the zone's metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadMode {
    #[default]
    Lazy,
    Snapshot,
}

impl LoadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lazy => "lazy",
            Self::Snapshot => "snapshot",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "lazy" => Some(Self::Lazy),
            "snapshot" => Some(Self::Snapshot),
            _ => None,
        }
    }
}

pub(crate) struct ZoneRow {
    pub(crate) id: i64,
    pub(crate) origin: Name,
    pub(crate) origin_lower: LowerName,
    pub(crate) soa: SOA,
    pub(crate) soa_ttl: u32,
    pub(crate) serial: u32,
    pub(crate) minimum: u32,
    pub(crate) authoritative: bool,
    pub(crate) load_mode: LoadMode,
}

fn parse_load_mode(origin: &LowerName, value: String) -> Result<LoadMode> {
    LoadMode::parse(&value).ok_or_else(|| invalid_zone(origin, "load_mode"))
}

pub(crate) async fn load_zone(
    conn: &mut SqliteConnection,
    origin: &LowerName,
) -> Result<Option<ZoneRow>> {
    let row = sqlx::query(
        "SELECT id, authoritative, load_mode, soa_mname, soa_rname, soa_serial, soa_refresh, \
         soa_retry, soa_expire, soa_minimum, soa_ttl FROM zones WHERE name = ?1",
    )
    .bind(origin.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let invalid = |field: &'static str| invalid_zone(origin, field);
    let serial =
        u32::try_from(row.try_get::<i64, _>("soa_serial")?).map_err(|_| invalid("soa_serial"))?;
    let minimum =
        u32::try_from(row.try_get::<i64, _>("soa_minimum")?).map_err(|_| invalid("soa_minimum"))?;
    let soa_ttl =
        u32::try_from(row.try_get::<i64, _>("soa_ttl")?).map_err(|_| invalid("soa_ttl"))?;
    let soa = SOA::new(
        Name::from_ascii(row.try_get::<String, _>("soa_mname")?)
            .map_err(|_| invalid("soa_mname"))?,
        Name::from_ascii(row.try_get::<String, _>("soa_rname")?)
            .map_err(|_| invalid("soa_rname"))?,
        serial,
        i32::try_from(row.try_get::<i64, _>("soa_refresh")?).map_err(|_| invalid("soa_refresh"))?,
        i32::try_from(row.try_get::<i64, _>("soa_retry")?).map_err(|_| invalid("soa_retry"))?,
        i32::try_from(row.try_get::<i64, _>("soa_expire")?).map_err(|_| invalid("soa_expire"))?,
        minimum,
    );
    Ok(Some(ZoneRow {
        id: row.try_get("id")?,
        origin: Name::from(origin.clone()),
        origin_lower: origin.clone(),
        soa,
        soa_ttl,
        serial,
        minimum,
        authoritative: row.try_get::<i64, _>("authoritative")? != 0,
        load_mode: parse_load_mode(origin, row.try_get("load_mode")?)?,
    }))
}

pub(crate) async fn load_cuts(
    conn: &mut SqliteConnection,
    zone_id: i64,
    origin: &LowerName,
) -> Result<HashSet<LowerName>> {
    let mut rows = sqlx::query("SELECT name FROM names WHERE zone_id = ?1 AND is_cut = 1")
        .bind(zone_id)
        .fetch(&mut *conn);
    let mut cuts = HashSet::new();
    while let Some(row) = rows.try_next().await? {
        let stored: String = row.try_get("name")?;
        let name = Name::from_ascii(&stored).map_err(|_| invalid_zone(origin, "cut name"))?;
        let cut = LowerName::from(name);
        // Lookups bind `LowerName`, so a row that is not already lowercase and
        // dot-terminated can never match: the cut would be silently ignored.
        // The schema CHECK rejects such a row, but this defense covers a
        // database built without it; a data error must not retry forever.
        if stored != cut.to_string() {
            return Err(invalid_zone(origin, "cut name"));
        }
        cuts.insert(cut);
    }
    Ok(cuts)
}

pub(crate) async fn zone_has_dnssec(conn: &mut SqliteConnection, zone_id: i64) -> Result<bool> {
    let found = sqlx::query(
        "SELECT 1 FROM rrsets WHERE zone_id = ?1 \
         AND record_type IN (43, 46, 47, 48, 50, 51) LIMIT 1",
    )
    .bind(zone_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}
