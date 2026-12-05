//! Lazy SQL reads for one zone: the `ZoneStore` over a read transaction.

use crate::backend::{SqlBackend, render_sql};
use crate::error::invalid_zone;
use crate::limits::{MAX_RECORDS_PER_RRSET, MAX_RRSETS_PER_NAME};
use crate::query::ZoneStore;
use crate::rdata;
use anyhow::Result;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Row, Type};
use tracing::warn;

// The bounds are explained in `zone.rs`, and every read here needs the same
// `render_sql`-then-`sqlx::query` shape: one literal segment list, one bind list.
pub(crate) struct SqlStore<'a, DB: SqlBackend> {
    conn: &'a mut DB::Connection,
    zone_id: i64,
    /// Only for warnings and data-error classification; the row itself stays
    /// borrowed by `answer`.
    origin: &'a LowerName,
}

impl<'a, DB: SqlBackend> SqlStore<'a, DB> {
    pub(crate) fn new(conn: &'a mut DB::Connection, zone_id: i64, origin: &'a LowerName) -> Self {
        Self {
            conn,
            zone_id,
            origin,
        }
    }
}

/// The reads behind [`ZoneStore`]. They live on the type rather than as free
/// functions so the sqlx bounds are written once.
impl<DB> SqlStore<'_, DB>
where
    DB: SqlBackend,
    for<'q> DB::Arguments<'q>: IntoArguments<'q, DB>,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'a> &'a str: Encode<'a, DB>,
    for<'a> &'a str: ColumnIndex<DB::Row>,
    for<'a> i64: Encode<'a, DB> + Decode<'a, DB>,
    for<'a> Vec<u8>: Decode<'a, DB>,
    i64: Type<DB>,
    Vec<u8>: Type<DB>,
    str: Type<DB>,
{
    /// Whether `name` is a delegation cut. Only a chain target reaches the source
    /// below a cut — the lazy handler routes the query name itself — so the source
    /// stops the chain there.
    async fn load_is_cut(&mut self, name: &LowerName) -> Result<bool> {
        let key = name.to_string();
        let sql = render_sql::<DB>(&[
            "SELECT 1 FROM names WHERE zone_id = ",
            " AND name = ",
            " AND is_cut = 1",
        ]);
        let found = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(key.as_str())
            .fetch_optional(&mut *self.conn)
            .await?;
        Ok(found.is_some())
    }

    /// Whether the `names` table holds `name` (an existing node, which may or may
    /// not carry an RRset of the queried type).
    async fn load_names_has(&mut self, name: &LowerName) -> Result<bool> {
        let key = name.to_string();
        let sql = render_sql::<DB>(&[
            "SELECT 1 FROM names WHERE zone_id = ",
            " AND name = ",
            " LIMIT 1",
        ]);
        let found = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(key.as_str())
            .fetch_optional(&mut *self.conn)
            .await?;
        Ok(found.is_some())
    }

    /// The `rrsets` row for one type at one name. A stored `SOA` RRset is never
    /// returned: the `zones` row is the only SOA source (spec §6.4), so a stray row
    /// must not shadow the synthesized apex record.
    async fn load_rrset(
        &mut self,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<(i64, u32)>> {
        let zone_origin = self.origin;
        let key = name.to_string();
        let code = i64::from(u16::from(record_type));
        let sql = render_sql::<DB>(&[
            "SELECT id, ttl FROM rrsets WHERE zone_id = ",
            " AND name = ",
            " AND record_type = ",
            "",
        ]);
        let row = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(key.as_str())
            .bind(code)
            .fetch_optional(&mut *self.conn)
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
                .map_err(|_| invalid_zone(zone_origin, "rrset ttl"))?,
        )))
    }

    /// Every `(type, ttl, rrset id)` at one name, for an `ANY` query. A stored
    /// `SOA` RRset is excluded for the same reason [`Self::load_rrset`] ignores
    /// one (the apex SOA comes from the `zones` row), and a row with no records is
    /// excluded because it carries no data. Both filters are in SQL so the RRset
    /// cap counts exactly the RRsets a snapshot keeps.
    async fn load_all_rrsets(&mut self, name: &LowerName) -> Result<Vec<(RecordType, u32, i64)>> {
        let zone_origin = self.origin;
        let key = name.to_string();
        let soa = i64::from(u16::from(RecordType::SOA));
        let cap = i64::try_from(MAX_RRSETS_PER_NAME + 1).expect("rrset cap fits i64");
        let sql = render_sql::<DB>(&[
            "SELECT r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
            " AND r.name = ",
            " AND r.record_type != ",
            " AND EXISTS (SELECT 1 FROM records c WHERE c.rrset_id = r.id) \
             ORDER BY r.record_type LIMIT ",
            "",
        ]);
        let rows = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(key.as_str())
            .bind(soa)
            .bind(cap)
            .fetch_all(&mut *self.conn)
            .await?;
        anyhow::ensure!(
            rows.len() <= MAX_RRSETS_PER_NAME,
            "{name} holds more than {MAX_RRSETS_PER_NAME} RRsets"
        );
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
                .map_err(|_| invalid_zone(zone_origin, "rrset type"))?;
            let record_type = RecordType::from(code);
            out.push((
                record_type,
                u32::try_from(row.try_get::<i64, _>("ttl")?)
                    .map_err(|_| invalid_zone(zone_origin, "rrset ttl"))?,
                row.try_get("id")?,
            ));
        }
        Ok(out)
    }

    async fn load_records(
        &mut self,
        rrset_id: i64,
        name: &LowerName,
        ttl: u32,
        record_type: RecordType,
    ) -> Result<Vec<Record>> {
        let owner = Name::from(name.clone());
        let cap = i64::try_from(MAX_RECORDS_PER_RRSET + 1).expect("record cap fits i64");
        let sql = render_sql::<DB>(&[
            "SELECT rdata FROM records WHERE rrset_id = ",
            " ORDER BY ordinal LIMIT ",
            "",
        ]);
        let rows = sqlx::query::<DB>(&sql)
            .bind(rrset_id)
            .bind(cap)
            .fetch_all(&mut *self.conn)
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
}

impl<DB> ZoneStore for SqlStore<'_, DB>
where
    DB: SqlBackend,
    for<'q> DB::Arguments<'q>: IntoArguments<'q, DB>,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'a> &'a str: Encode<'a, DB>,
    for<'a> &'a str: ColumnIndex<DB::Row>,
    for<'a> i64: Encode<'a, DB> + Decode<'a, DB>,
    for<'a> String: Decode<'a, DB>,
    for<'a> Vec<u8>: Decode<'a, DB>,
    i64: Type<DB>,
    String: Type<DB>,
    Vec<u8>: Type<DB>,
    str: Type<DB>,
{
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool> {
        self.load_is_cut(name).await
    }

    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        self.load_names_has(name).await
    }

    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<Vec<Record>>> {
        let Some((rrset_id, ttl)) = self.load_rrset(lookup, record_type).await? else {
            return Ok(None);
        };
        let records = self.load_records(rrset_id, owner, ttl, record_type).await?;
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
        let rrsets = self.load_all_rrsets(lookup).await?;
        let mut out = Vec::with_capacity(rrsets.len());
        for (record_type, ttl, rrset_id) in rrsets {
            out.push((
                record_type,
                self.load_records(rrset_id, owner, ttl, record_type).await?,
            ));
        }
        Ok(out)
    }

    async fn has_dnssec(&mut self) -> Result<bool> {
        crate::zone::Reads::new(&mut *self.conn)
            .zone_has_dnssec(self.zone_id)
            .await
    }
}
