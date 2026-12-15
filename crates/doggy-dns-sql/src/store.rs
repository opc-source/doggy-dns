//! Lazy SQL reads for one zone: the `ZoneStore` over a read transaction.

use crate::backend::{SqlBackend, render_sql};
use crate::error::invalid_zone;
use crate::limits::{MAX_RECORDS_PER_RRSET, MAX_RRSETS_PER_NAME};
use crate::query::{ZoneStore, ensure_any_record_cap};
use crate::rdata;
use anyhow::Result;
use doggy_dns_basic::view::DEFAULT_VIEW_NAME;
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
    /// The view every read is bound to. `default` is the baseline each read
    /// falls back to, so the `default` view binds the same name twice.
    view: &'a str,
}

impl<'a, DB: SqlBackend> SqlStore<'a, DB> {
    pub(crate) fn new(
        conn: &'a mut DB::Connection,
        zone_id: i64,
        origin: &'a LowerName,
        view: &'a str,
    ) -> Self {
        Self {
            conn,
            zone_id,
            origin,
            view,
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
    for<'a> String: Decode<'a, DB>,
    for<'a> Vec<u8>: Decode<'a, DB>,
    i64: Type<DB>,
    String: Type<DB>,
    Vec<u8>: Type<DB>,
    str: Type<DB>,
{
    /// Whether `name` is a delegation cut in the selected view or in `default`:
    /// a default cut applies to every view, and a view can only ever add its
    /// own. Only a chain target reaches the source below a cut — the lazy
    /// handler routes the query name itself — so the source stops the chain
    /// there.
    async fn load_is_cut(&mut self, name: &LowerName) -> Result<bool> {
        let key = name.to_string();
        let sql = render_sql::<DB>(&[
            "SELECT 1 FROM names WHERE zone_id = ",
            " AND view IN (",
            ", 'default') AND name = ",
            " AND is_cut = 1 LIMIT 1",
        ]);
        let found = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(self.view)
            .bind(key.as_str())
            .fetch_optional(&mut *self.conn)
            .await?;
        Ok(found.is_some())
    }

    /// Whether the `names` table holds `name` in the selected view or in
    /// `default` (an existing node, which may or may not carry an RRset of the
    /// queried type). The union is what makes a default-only name resolvable
    /// for a view client.
    async fn load_names_has(&mut self, name: &LowerName) -> Result<bool> {
        let key = name.to_string();
        let sql = render_sql::<DB>(&[
            "SELECT 1 FROM names WHERE zone_id = ",
            " AND view IN (",
            ", 'default') AND name = ",
            " LIMIT 1",
        ]);
        let found = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(self.view)
            .bind(key.as_str())
            .fetch_optional(&mut *self.conn)
            .await?;
        Ok(found.is_some())
    }

    /// The `rrsets` row for one type at one name, the selected view's row
    /// winning over `default`'s. A stored `SOA` RRset is never returned: the
    /// `zones` row is the only SOA source (spec §6.4), so a stray row must not
    /// shadow the synthesized apex record. A row with no records is excluded for
    /// the same reason [`Self::load_all_rrsets`] excludes one: it carries no
    /// data, so answering from it would hide default's records behind an empty
    /// answer, and a row empty on both sides stays absent (NODATA) instead.
    async fn load_rrset(
        &mut self,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<(i64, u32)>> {
        let view = self.view;
        self.load_rrset_in(name, record_type, view).await
    }

    /// [`Self::load_rrset`] bound to an explicit view, so the record-level
    /// fallback below can ask `default` directly.
    async fn load_rrset_in(
        &mut self,
        name: &LowerName,
        record_type: RecordType,
        view: &str,
    ) -> Result<Option<(i64, u32)>> {
        let zone_origin = self.origin;
        let key = name.to_string();
        let code = i64::from(u16::from(record_type));
        let sql = render_sql::<DB>(&[
            "SELECT r.view, r.id, r.ttl FROM rrsets r WHERE r.zone_id = ",
            " AND r.view IN (",
            ", 'default') AND r.name = ",
            " AND r.record_type = ",
            " AND EXISTS (SELECT 1 FROM records c WHERE c.rrset_id = r.id)",
        ]);
        let rows = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(view)
            .bind(key.as_str())
            .bind(code)
            .fetch_all(&mut *self.conn)
            .await?;
        // At most two rows: the view's and default's. The first one stored wins
        // unless the view's own row shows up, which then replaces it.
        let mut found = None;
        for row in rows {
            let stored: String = row.try_get("view")?;
            let candidate = (
                row.try_get("id")?,
                u32::try_from(row.try_get::<i64, _>("ttl")?)
                    .map_err(|_| invalid_zone(zone_origin, "rrset ttl"))?,
            );
            if stored == view {
                found = Some(candidate);
                break;
            }
            found.get_or_insert(candidate);
        }
        let Some(found) = found else {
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
        Ok(Some(found))
    }

    /// Every `(type, ttl, rrset id)` at one name, for an `ANY` query, merged by
    /// type with the selected view winning over `default`. A stored `SOA` RRset
    /// is excluded for the same reason [`Self::load_rrset`] ignores one (the
    /// apex SOA comes from the `zones` row), and a row with no records is
    /// excluded because it carries no data. Both filters are in SQL so the
    /// RRset cap counts exactly the RRsets a snapshot keeps.
    async fn load_all_rrsets(&mut self, name: &LowerName) -> Result<Vec<(RecordType, u32, i64)>> {
        let zone_origin = self.origin;
        let key = name.to_string();
        let soa = i64::from(u16::from(RecordType::SOA));
        // Two views, so at most two rows per type; one past the cap is still
        // enough to detect an over-cap name after the merge.
        let cap = i64::try_from(2 * (MAX_RRSETS_PER_NAME + 1)).expect("rrset cap fits i64");
        let sql = render_sql::<DB>(&[
            "SELECT r.view, r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
            " AND r.view IN (",
            ", 'default') AND r.name = ",
            " AND r.record_type != ",
            " AND EXISTS (SELECT 1 FROM records c WHERE c.rrset_id = r.id) \
             ORDER BY r.record_type LIMIT ",
            "",
        ]);
        let rows = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(self.view)
            .bind(key.as_str())
            .bind(soa)
            .bind(cap)
            .fetch_all(&mut *self.conn)
            .await?;
        let mut merged: std::collections::BTreeMap<u16, (RecordType, u32, i64)> =
            std::collections::BTreeMap::new();
        for row in rows {
            let stored: String = row.try_get("view")?;
            let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
                .map_err(|_| invalid_zone(zone_origin, "rrset type"))?;
            let entry = (
                RecordType::from(code),
                u32::try_from(row.try_get::<i64, _>("ttl")?)
                    .map_err(|_| invalid_zone(zone_origin, "rrset ttl"))?,
                row.try_get("id")?,
            );
            if stored == self.view {
                merged.insert(code, entry);
            } else {
                merged.entry(code).or_insert(entry);
            }
        }
        anyhow::ensure!(
            merged.len() <= MAX_RRSETS_PER_NAME,
            "{name} holds more than {MAX_RRSETS_PER_NAME} RRsets"
        );
        let mut out = Vec::with_capacity(merged.len());
        out.extend(merged.into_values());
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

    /// `default`'s records for one type when the selected view's rrset came
    /// back empty. `None` for the `default` view and for a type that is empty
    /// on both sides.
    async fn load_default_records(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<Vec<Record>>> {
        if self.view == DEFAULT_VIEW_NAME {
            return Ok(None);
        }
        let Some((rrset_id, ttl)) = self
            .load_rrset_in(lookup, record_type, DEFAULT_VIEW_NAME)
            .await?
        else {
            return Ok(None);
        };
        let records = self.load_records(rrset_id, owner, ttl, record_type).await?;
        Ok((!records.is_empty()).then_some(records))
    }

    /// Load every RRset of one full-`ANY` answer, enforcing the cumulative
    /// record cap as each RRset is read so an oversized name stops before the
    /// rest of the rows are loaded. A view rrset that a concurrent replace
    /// emptied falls back to `default`'s same type, and a type empty on both
    /// sides is omitted rather than emitted as an empty entry.
    async fn load_any_rrsets(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        rrsets: Vec<(RecordType, u32, i64)>,
        record_cap: usize,
    ) -> Result<Vec<(RecordType, Vec<Record>)>> {
        let mut out = Vec::with_capacity(rrsets.len());
        let mut loaded = 0usize;
        for (record_type, ttl, rrset_id) in rrsets {
            let mut records = self.load_records(rrset_id, owner, ttl, record_type).await?;
            if records.is_empty() {
                records = self
                    .load_default_records(lookup, owner, record_type)
                    .await?
                    .unwrap_or_default();
            }
            if records.is_empty() {
                continue;
            }
            loaded += records.len();
            ensure_any_record_cap(owner, loaded, record_cap)?;
            out.push((record_type, records));
        }
        Ok(out)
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
        if !records.is_empty() {
            return Ok(Some(records));
        }
        // `load_rrset` keeps only an rrset that has a record (`EXISTS`), and
        // SQLite and PostgreSQL read both statements from one snapshot. MySQL
        // honours the session isolation (which may be READ COMMITTED), so a
        // concurrent record replace can empty the selected view's rrset here.
        // The probe treats a record-less row as absent and answers from
        // `default`, so this read must fall back to it as well instead of
        // hiding default's records behind a NODATA.
        self.load_default_records(lookup, owner, record_type).await
    }

    async fn all_rrsets(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_cap: usize,
    ) -> Result<Vec<(RecordType, Vec<Record>)>> {
        let rrsets = self.load_all_rrsets(lookup).await?;
        self.load_any_rrsets(lookup, owner, rrsets, record_cap)
            .await
    }

    async fn has_dnssec(&mut self) -> Result<bool> {
        crate::zone::Reads::new(&mut *self.conn)
            .zone_has_dnssec(self.zone_id)
            .await
    }
}

#[cfg(test)]
mod tests;
