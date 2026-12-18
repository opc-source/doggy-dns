//! Lazy SQL reads for one zone: the `ZoneStore` over a read transaction.

use crate::backend::{SqlBackend, render_sql};
use crate::error::invalid_zone;
use crate::limits::{MAX_ANY_RECORDS, MAX_RECORDS_PER_RRSET, MAX_RRSETS_PER_NAME};
use crate::query::{ZoneStore, ensure_any_limits};
use crate::rdata;
use anyhow::Result;
use doggy_dns_basic::view::DEFAULT_VIEW_NAME;
use futures_util::TryStreamExt;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Row, Type};
use tracing::warn;

// The bounds are explained in `zone.rs`, and every read here needs the same
// `render_sql`-then-`sqlx::query` shape: one literal segment list, one bind list.
pub(crate) struct SqlStore<'a, DB: SqlBackend> {
    conn: &'a mut DB::Connection,
    zone_id: i64,
    origin: &'a LowerName,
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
        let key = name.to_ascii();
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
        let key = name.to_ascii();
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

    /// Select the winning nonempty RRset and its records in one statement.
    /// A separate record read can see a different commit under READ COMMITTED.
    async fn load_records(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        ty: Option<RecordType>,
    ) -> Result<Vec<Record>> {
        let name = lookup.to_ascii();
        let (predicate, code, cap) = match ty {
            Some(ty) => (" AND r.record_type = ", ty, MAX_RECORDS_PER_RRSET),
            None => (" AND r.record_type <> ", RecordType::SOA, MAX_ANY_RECORDS),
        };
        let baseline = self.view == DEFAULT_VIEW_NAME;
        let sql = if baseline {
            render_sql::<DB>(&[
                "SELECT r.record_type, r.ttl, c.rdata FROM rrsets r \
                 JOIN records c ON c.rrset_id = r.id WHERE r.zone_id = ",
                " AND r.name = ",
                predicate,
                " AND r.view = ",
                " ORDER BY r.record_type, c.ordinal LIMIT ",
                "",
            ])
        } else {
            // Bound the name lookup before ordering. Otherwise SQLite can
            // scan the entire zone in type order for a merged ANY.
            render_sql::<DB>(&[
                "SELECT s.record_type, s.ttl, c.rdata FROM (\
                    SELECT r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
                " AND r.name = ",
                predicate,
                " AND r.view IN (",
                ", 'default') AND (r.view <> 'default' OR NOT EXISTS (\
                    SELECT 1 FROM rrsets v JOIN records d ON d.rrset_id = v.id \
                    WHERE v.zone_id = r.zone_id AND v.name = r.name \
                    AND v.record_type = r.record_type AND v.view = ",
                ")) AND EXISTS (SELECT 1 FROM records e WHERE e.rrset_id = r.id) LIMIT ",
                ") s JOIN records c ON c.rrset_id = s.id ORDER BY s.record_type, c.ordinal LIMIT ",
                "",
            ])
        };
        let mut query = sqlx::query::<DB>(&sql)
            .bind(self.zone_id)
            .bind(name.as_str())
            .bind(i64::from(u16::from(code)))
            .bind(self.view);
        if !baseline {
            query = query
                .bind(self.view)
                .bind(i64::try_from(MAX_RRSETS_PER_NAME + 1)?);
        }
        let mut rows = query.bind(i64::try_from(cap + 1)?).fetch(&mut *self.conn);
        let mut records = Vec::new();
        let mut previous = None;
        let apex = ty.is_none() && lookup == self.origin;
        let mut sets = 0;
        let mut in_set = 0;
        while let Some(row) = rows.try_next().await? {
            if ty == Some(RecordType::SOA) {
                warn!(zone = %self.origin, name = %lookup, "ignoring a stored SOA rrset; the zones row is the source");
                break;
            }
            let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
                .map_err(|_| invalid_zone(self.origin, "rrset type"))?;
            if previous != Some(code) {
                previous = Some(code);
                in_set = 0;
                sets += 1;
            }
            in_set += 1;
            anyhow::ensure!(
                in_set <= MAX_RECORDS_PER_RRSET,
                "rrset at {lookup} holds more than {MAX_RECORDS_PER_RRSET} records"
            );
            if ty.is_none() {
                ensure_any_limits(owner, sets, records.len() + 1, apex)?;
            }
            let ttl = u32::try_from(row.try_get::<i64, _>("ttl")?)
                .map_err(|_| invalid_zone(self.origin, "rrset ttl"))?;
            let blob: Vec<u8> = row.try_get("rdata")?;
            let data = rdata::decode(RecordType::from(code), &blob)?;
            records.push(Record::from_rdata(Name::from(owner.clone()), ttl, data));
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
        let records = self.load_records(lookup, owner, Some(record_type)).await?;
        Ok((!records.is_empty()).then_some(records))
    }

    async fn all_rrsets(&mut self, lookup: &LowerName, owner: &LowerName) -> Result<Vec<Record>> {
        self.load_records(lookup, owner, None).await
    }

    async fn has_dnssec(&mut self) -> Result<bool> {
        crate::zone::Reads::new(&mut *self.conn)
            .zone_has_dnssec(self.zone_id)
            .await
    }
}

#[cfg(test)]
mod tests;
