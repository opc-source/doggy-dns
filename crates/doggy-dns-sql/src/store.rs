//! Lazy SQL reads for one zone: the `ZoneStore` over a read transaction.

use crate::limits::{MAX_RECORDS_PER_RRSET, MAX_RRSETS_PER_NAME};
use crate::query::ZoneStore;
use crate::rdata;
use crate::zone::zone_has_dnssec;
use anyhow::{Context, Result};
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use sqlx::{Row, SqliteConnection};
use tracing::warn;

pub(crate) struct SqlStore<'a> {
    conn: &'a mut SqliteConnection,
    zone_id: i64,
    /// Only for warnings; the row itself stays borrowed by `answer`.
    origin: &'a Name,
}

impl<'a> SqlStore<'a> {
    pub(crate) fn new(conn: &'a mut SqliteConnection, zone_id: i64, origin: &'a Name) -> Self {
        Self {
            conn,
            zone_id,
            origin,
        }
    }
}

impl ZoneStore for SqlStore<'_> {
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool> {
        is_cut(self.conn, self.zone_id, name).await
    }

    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        names_has(self.conn, self.zone_id, name).await
    }

    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<Vec<Record>>> {
        let Some((rrset_id, ttl)) =
            load_rrset(self.conn, self.zone_id, self.origin, lookup, record_type).await?
        else {
            return Ok(None);
        };
        let records = load_records(self.conn, rrset_id, owner, ttl, record_type).await?;
        // A row with no records carries no data. The snapshot joins it away, so
        // treating it as absent keeps both modes on the same answer (NODATA,
        // and SERVFAIL for a cut missing its NS).
        Ok(if records.is_empty() {
            None
        } else {
            Some(records)
        })
    }

    async fn all_rrsets(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
    ) -> Result<Vec<(RecordType, Vec<Record>)>> {
        let rrsets = load_all_rrsets(self.conn, self.zone_id, self.origin, lookup).await?;
        let mut out = Vec::with_capacity(rrsets.len());
        for (record_type, ttl, rrset_id) in rrsets {
            out.push((
                record_type,
                load_records(self.conn, rrset_id, owner, ttl, record_type).await?,
            ));
        }
        Ok(out)
    }

    async fn has_dnssec(&mut self) -> Result<bool> {
        zone_has_dnssec(self.conn, self.zone_id).await
    }
}

/// Whether `name` is a delegation cut. Only a chain target reaches the source
/// below a cut — the lazy handler routes the query name itself — so the source
/// stops the chain there.
async fn is_cut(conn: &mut SqliteConnection, zone_id: i64, name: &LowerName) -> Result<bool> {
    let found = sqlx::query("SELECT 1 FROM names WHERE zone_id = ?1 AND name = ?2 AND is_cut = 1")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

/// Whether the `names` table holds `name` (an existing node, which may or may
/// not carry an RRset of the queried type).
async fn names_has(conn: &mut SqliteConnection, zone_id: i64, name: &LowerName) -> Result<bool> {
    let found = sqlx::query("SELECT 1 FROM names WHERE zone_id = ?1 AND name = ?2 LIMIT 1")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

/// The `rrsets` row for one type at one name. A stored `SOA` RRset is never
/// returned: the `zones` row is the only SOA source (spec §6.4), so a stray row
/// must not shadow the synthesized apex record.
async fn load_rrset(
    conn: &mut SqliteConnection,
    zone_id: i64,
    zone_origin: &Name,
    name: &LowerName,
    record_type: RecordType,
) -> Result<Option<(i64, u32)>> {
    let row = sqlx::query(
        "SELECT id, ttl FROM rrsets WHERE zone_id = ?1 AND name = ?2 AND record_type = ?3",
    )
    .bind(zone_id)
    .bind(name.to_string())
    .bind(i64::from(u16::from(record_type)))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if record_type == RecordType::SOA {
        warn!(
            zone = %zone_origin,
            name = %name,
            "ignoring a stored SOA rrset; the zones row is the source"
        );
        return Ok(None);
    }
    Ok(Some((
        row.try_get("id")?,
        u32::try_from(row.try_get::<i64, _>("ttl")?)
            .with_context(|| format!("zone {zone_origin} has an invalid rrset ttl"))?,
    )))
}

/// Every `(type, ttl, rrset id)` at one name, for an `ANY` query. A stored
/// `SOA` RRset is excluded for the same reason [`load_rrset`] ignores one (the
/// apex SOA comes from the `zones` row), and a row with no records is excluded
/// because it carries no data. Both filters are in SQL so the RRset cap counts
/// exactly the RRsets a snapshot keeps.
async fn load_all_rrsets(
    conn: &mut SqliteConnection,
    zone_id: i64,
    zone_origin: &Name,
    name: &LowerName,
) -> Result<Vec<(RecordType, u32, i64)>> {
    let rows = sqlx::query(
        "SELECT r.id, r.record_type, r.ttl FROM rrsets r \
         WHERE r.zone_id = ?1 AND r.name = ?2 AND r.record_type != ?3 \
         AND EXISTS (SELECT 1 FROM records c WHERE c.rrset_id = r.id) \
         ORDER BY r.record_type LIMIT ?4",
    )
    .bind(zone_id)
    .bind(name.to_string())
    .bind(i64::from(u16::from(RecordType::SOA)))
    .bind(i64::try_from(MAX_RRSETS_PER_NAME + 1).expect("rrset cap fits i64"))
    .fetch_all(&mut *conn)
    .await?;
    anyhow::ensure!(
        rows.len() <= MAX_RRSETS_PER_NAME,
        "{name} holds more than {MAX_RRSETS_PER_NAME} RRsets"
    );
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
            .context("rrset type out of range")?;
        let record_type = RecordType::from(code);
        out.push((
            record_type,
            u32::try_from(row.try_get::<i64, _>("ttl")?)
                .with_context(|| format!("zone {zone_origin} has an invalid rrset ttl"))?,
            row.try_get("id")?,
        ));
    }
    Ok(out)
}

async fn load_records(
    conn: &mut SqliteConnection,
    rrset_id: i64,
    name: &LowerName,
    ttl: u32,
    record_type: RecordType,
) -> Result<Vec<Record>> {
    let owner = Name::from(name.clone());
    let rows =
        sqlx::query("SELECT rdata FROM records WHERE rrset_id = ?1 ORDER BY ordinal LIMIT ?2")
            .bind(rrset_id)
            .bind(i64::try_from(MAX_RECORDS_PER_RRSET + 1).expect("record cap fits i64"))
            .fetch_all(&mut *conn)
            .await?;
    anyhow::ensure!(
        rows.len() <= MAX_RECORDS_PER_RRSET,
        "rrset {rrset_id} holds more than {MAX_RECORDS_PER_RRSET} records"
    );
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let blob: Vec<u8> = row.try_get("rdata")?;
        let data = rdata::decode(record_type, &blob)?;
        records.push(Record::from_rdata(owner.clone(), ttl, data));
    }
    Ok(records)
}
