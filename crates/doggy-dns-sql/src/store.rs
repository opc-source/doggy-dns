//! Lazy SQL reads for one zone: the `ZoneStore` over a read transaction.

use crate::backend::{SqlBackend, render_sql};
use crate::error::{invalid_zone, validate_record_weight};
use crate::limits::{MAX_ANY_RECORDS, MAX_RECORDS_PER_RRSET, MAX_RRSETS_PER_NAME};
use crate::query::{ZoneStore, ensure_any_limits};
use crate::rdata;
use anyhow::Result;
use doggy_dns_basic::view::DEFAULT_VIEW_NAME;
use futures_util::TryStreamExt;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Row, Type};
use std::collections::{HashMap, HashSet};
use tracing::warn;

/// The view merge rule shared by the batched glue query and the per-name read:
/// a view RRset shadows `default` only when it actually holds records.
const VIEW_MERGE_OVERLAY: &str = ", 'default') AND (r.view <> 'default' OR NOT EXISTS (\
                    SELECT 1 FROM rrsets v JOIN records d ON d.rrset_id = v.id \
                    WHERE v.zone_id = r.zone_id AND v.name = r.name \
                    AND v.record_type = r.record_type AND v.view = ";

// The bounds are explained in `zone.rs`, and every read here needs the same
// `render_sql`-then-`sqlx::query` shape: one literal segment list, one bind list.
pub(crate) struct SqlStore<'a, DB: SqlBackend> {
    conn: &'a mut DB::Connection,
    zone_id: i64,
    origin: &'a LowerName,
    view: &'a str,
    /// False when the handler's routing metadata already knows the zone has
    /// no delegation cuts, so cut probes skip the SQL round trip.
    has_cuts: bool,
}

impl<'a, DB: SqlBackend> SqlStore<'a, DB> {
    pub(crate) fn new(
        conn: &'a mut DB::Connection,
        zone_id: i64,
        origin: &'a LowerName,
        view: &'a str,
        has_cuts: bool,
    ) -> Self {
        Self {
            conn,
            zone_id,
            origin,
            view,
            has_cuts,
        }
    }

    /// Force cut probes for a serial-change revalidation even when the cached
    /// routing metadata had no cuts.
    pub(crate) fn enable_cut_probes(&mut self) {
        self.has_cuts = true;
    }
}

/// The reads behind [`ZoneStore`]. They live on the type rather than as free
/// functions so the sqlx bounds are written once.
impl<DB> SqlStore<'_, DB>
where
    DB: SqlBackend,
    DB::Arguments: IntoArguments<DB>,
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
    /// Whether the `names` table holds `name` in the selected view or in
    /// `default`, optionally requiring it to be a delegation cut. The union is
    /// what makes a default-only name resolvable for a view client. A default
    /// cut applies to every view, and a view only ever adds its own.
    async fn load_name_present(&mut self, name: &LowerName, cuts_only: bool) -> Result<bool> {
        let key = name.to_ascii();
        let sql = if cuts_only {
            render_sql::<DB>(&[
                "SELECT 1 FROM names WHERE zone_id = ",
                " AND view IN (",
                ", 'default') AND name = ",
                " AND is_cut = 1 LIMIT 1",
            ])
        } else {
            render_sql::<DB>(&[
                "SELECT 1 FROM names WHERE zone_id = ",
                " AND view IN (",
                ", 'default') AND name = ",
                " LIMIT 1",
            ])
        };
        let found = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(self.zone_id)
            .bind(self.view)
            .bind(key.as_str())
            .fetch_optional(&mut *self.conn)
            .await?;
        Ok(found.is_some())
    }

    /// Return the requested names present in the selected view or default.
    async fn load_names_in(
        &mut self,
        names: &[LowerName],
        cuts_only: bool,
    ) -> Result<HashSet<String>> {
        if names.is_empty() {
            return Ok(HashSet::new());
        }
        let keys: Vec<String> = names.iter().map(|name| name.to_ascii()).collect();
        let mut segments: Vec<&str> = Vec::with_capacity(keys.len() + 3);
        segments.push("SELECT name FROM names WHERE zone_id = ");
        segments.push(" AND view IN (");
        segments.push(", 'default') AND name IN (");
        segments.extend(keys.iter().skip(1).map(|_| ", "));
        segments.push(if cuts_only { ") AND is_cut = 1" } else { ")" });
        let sql = render_sql::<DB>(&segments);
        let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(self.zone_id)
            .bind(self.view);
        for key in &keys {
            query = query.bind(key.as_str());
        }
        let mut rows = query.fetch(&mut *self.conn);
        let mut found = HashSet::with_capacity(keys.len());
        while let Some(row) = rows.try_next().await? {
            found.insert(row.try_get("name")?);
        }
        Ok(found)
    }

    /// Batch the A/AAAA reads for every additional target into one statement,
    /// capped at `limit` rows.
    ///
    /// A cold lookup with many MX/SRV/NS targets otherwise issues two queries
    /// per target inside the same read transaction. The statement orders rows
    /// by the target's answer position, then type; the caller still regroups
    /// them into target order and truncates at `limit`.
    async fn load_additional_records(
        &mut self,
        targets: &[LowerName],
        limit: usize,
    ) -> Result<Vec<Vec<Record>>> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let names: Vec<String> = targets.iter().map(|target| target.to_ascii()).collect();
        let baseline = self.view == DEFAULT_VIEW_NAME;
        let mut segments: Vec<String> = Vec::with_capacity(names.len() * 2 + 12);
        if baseline {
            segments.push(
                "SELECT r.name, r.record_type, r.ttl, c.rdata, c.weight FROM rrsets r \
                 JOIN records c ON c.rrset_id = r.id WHERE r.zone_id = "
                    .to_string(),
            );
        } else {
            segments.push(
                "SELECT s.name, s.record_type, s.ttl, c.rdata, c.weight FROM (\
                    SELECT r.id, r.name, r.record_type, r.ttl FROM rrsets r \
                    WHERE r.zone_id = "
                    .to_string(),
            );
        }
        segments.push(" AND r.name IN (".to_string());
        segments.extend(names.iter().skip(1).map(|_| ", ".to_string()));
        segments.push(") AND r.record_type IN (".to_string());
        segments.push(", ".to_string());
        if baseline {
            segments.push(") AND r.view = ".to_string());
            segments.push(" ORDER BY CASE r.name WHEN ".to_string());
        } else {
            segments.push(") AND r.view IN (".to_string());
            segments.push(VIEW_MERGE_OVERLAY.to_string());
            segments.push(
                ")) AND EXISTS (SELECT 1 FROM records e WHERE e.rrset_id = r.id)\
                 ) s JOIN records c ON c.rrset_id = s.id \
                 ORDER BY CASE s.name WHEN "
                    .to_string(),
            );
        }
        let prefix = if baseline { "r" } else { "s" };
        for (index, _) in names.iter().enumerate() {
            let tail = if index + 1 == names.len() {
                format!(" THEN {index} END, {prefix}.record_type, c.ordinal LIMIT ")
            } else {
                format!(" THEN {index} WHEN ")
            };
            segments.push(tail);
        }
        segments.push(String::new());
        let sql = render_sql::<DB>(&segments);
        let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql.as_str())).bind(self.zone_id);
        for name in &names {
            query = query.bind(name.as_str());
        }
        query = query
            .bind(i64::from(u16::from(RecordType::A)))
            .bind(i64::from(u16::from(RecordType::AAAA)));
        if baseline {
            query = query.bind(self.view);
        } else {
            query = query.bind(self.view).bind(self.view);
        }
        for name in &names {
            query = query.bind(name.as_str());
        }
        query = query.bind(i64::try_from(limit)?);
        let mut rows = query.fetch(&mut *self.conn);
        let mut grouped: HashMap<String, (Vec<Record>, HashMap<u16, usize>)> =
            HashMap::with_capacity(targets.len());
        let mut parsed_owner: Option<(String, Name)> = None;
        while let Some(row) = rows.try_next().await? {
            let stored: String = row.try_get("name")?;
            let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
                .map_err(|_| invalid_zone(self.origin, "rrset type"))?;
            let ttl = u32::try_from(row.try_get::<i64, _>("ttl")?)
                .map_err(|_| invalid_zone(self.origin, "rrset ttl"))?;
            let blob: Vec<u8> = row.try_get("rdata")?;
            let data = rdata::decode(RecordType::from(code), &blob)
                .map_err(|_| invalid_zone(self.origin, "record rdata"))?;
            validate_record_weight(self.origin, row.try_get::<i64, _>("weight")?)?;
            if parsed_owner
                .as_ref()
                .is_none_or(|(name, _)| name != &stored)
            {
                let owner = Name::from_ascii(&stored)
                    .map_err(|_| invalid_zone(self.origin, "rrset name"))?;
                parsed_owner = Some((stored.clone(), owner));
            }
            let owner = parsed_owner
                .as_ref()
                .expect("parsed owner set above")
                .1
                .clone();
            let (records, counts) = grouped.entry(stored.clone()).or_default();
            let count = counts.entry(code).or_default();
            *count += 1;
            anyhow::ensure!(
                *count <= MAX_RECORDS_PER_RRSET,
                "rrset at {stored} holds more than {MAX_RECORDS_PER_RRSET} records"
            );
            records.push(Record::from_rdata(owner, ttl, data));
        }
        drop(rows);
        Ok(names
            .into_iter()
            .map(|name| {
                grouped
                    .remove(&name)
                    .map(|(records, _)| records)
                    .unwrap_or_default()
            })
            .collect())
    }

    /// Select the winning nonempty RRset and its records in one statement.
    /// A separate record read can see a different commit under READ COMMITTED.
    async fn load_records(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        ty: Option<RecordType>,
    ) -> Result<(Vec<Record>, Vec<u32>, bool)> {
        let name = lookup.to_ascii();
        let (predicate, code, cap) = match ty {
            Some(ty) => (" AND r.record_type = ", ty, MAX_RECORDS_PER_RRSET),
            None => (" AND r.record_type <> ", RecordType::SOA, MAX_ANY_RECORDS),
        };
        let baseline = self.view == DEFAULT_VIEW_NAME;
        let collect_weights = matches!(ty, Some(RecordType::A) | Some(RecordType::AAAA));
        // A non-baseline view bounds the name lookup in a subquery before
        // ordering; otherwise SQLite can scan the entire zone in type order
        // for a merged ANY.
        let sql = if baseline && collect_weights {
            render_sql::<DB>(&[
                "SELECT r.record_type, r.ttl, c.rdata, c.weight, n.min_weighted, n.max_weighted \
                 FROM rrsets r JOIN records c ON c.rrset_id = r.id \
                 CROSS JOIN (SELECT COALESCE(MIN(weighted), 0) AS min_weighted, \
                 COALESCE(MAX(weighted), 0) AS max_weighted FROM names WHERE zone_id = ",
                " AND name = ",
                " AND view IN (",
                ", 'default')) n WHERE r.zone_id = ",
                " AND r.name = ",
                predicate,
                " AND r.view = ",
                " ORDER BY r.record_type, c.ordinal LIMIT ",
                "",
            ])
        } else if baseline {
            render_sql::<DB>(&[
                "SELECT r.record_type, r.ttl, c.rdata, c.weight \
                 FROM rrsets r JOIN records c ON c.rrset_id = r.id WHERE r.zone_id = ",
                " AND r.name = ",
                predicate,
                " AND r.view = ",
                " ORDER BY r.record_type, c.ordinal LIMIT ",
                "",
            ])
        } else if collect_weights {
            render_sql::<DB>(&[
                "SELECT s.record_type, s.ttl, c.rdata, c.weight, n.min_weighted, n.max_weighted \
                 FROM (\
                    SELECT r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
                " AND r.name = ",
                predicate,
                " AND r.view IN (",
                VIEW_MERGE_OVERLAY,
                ")) AND EXISTS (SELECT 1 FROM records e WHERE e.rrset_id = r.id) LIMIT ",
                ") s JOIN records c ON c.rrset_id = s.id \
                 CROSS JOIN (SELECT COALESCE(MIN(weighted), 0) AS min_weighted, \
                 COALESCE(MAX(weighted), 0) AS max_weighted FROM names WHERE zone_id = ",
                " AND name = ",
                " AND view IN (",
                ", 'default')) n ORDER BY s.record_type, c.ordinal LIMIT ",
                "",
            ])
        } else {
            render_sql::<DB>(&[
                "SELECT s.record_type, s.ttl, c.rdata, c.weight FROM (\
                    SELECT r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
                " AND r.name = ",
                predicate,
                " AND r.view IN (",
                VIEW_MERGE_OVERLAY,
                ")) AND EXISTS (SELECT 1 FROM records e WHERE e.rrset_id = r.id) LIMIT ",
                ") s JOIN records c ON c.rrset_id = s.id ORDER BY s.record_type, c.ordinal LIMIT ",
                "",
            ])
        };
        let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql.as_str()));
        query = match (baseline, collect_weights) {
            (true, true) => query
                .bind(self.zone_id)
                .bind(name.as_str())
                .bind(self.view)
                .bind(self.zone_id)
                .bind(name.as_str())
                .bind(i64::from(u16::from(code)))
                .bind(self.view),
            (true, false) => query
                .bind(self.zone_id)
                .bind(name.as_str())
                .bind(i64::from(u16::from(code)))
                .bind(self.view),
            (false, true) => query
                .bind(self.zone_id)
                .bind(name.as_str())
                .bind(i64::from(u16::from(code)))
                .bind(self.view)
                .bind(self.view)
                .bind(i64::try_from(MAX_RRSETS_PER_NAME + 1)?)
                .bind(self.zone_id)
                .bind(name.as_str())
                .bind(self.view),
            (false, false) => query
                .bind(self.zone_id)
                .bind(name.as_str())
                .bind(i64::from(u16::from(code)))
                .bind(self.view)
                .bind(self.view)
                .bind(i64::try_from(MAX_RRSETS_PER_NAME + 1)?),
        };
        let mut rows = query.bind(i64::try_from(cap + 1)?).fetch(&mut *self.conn);
        let mut records = Vec::new();
        let mut weights = Vec::new();
        let mut weighted = false;
        let owner_name = Name::from(owner.clone());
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
            let data = rdata::decode(RecordType::from(code), &blob)
                .map_err(|_| invalid_zone(self.origin, "record rdata"))?;
            let weight = validate_record_weight(self.origin, row.try_get::<i64, _>("weight")?)?;
            if collect_weights {
                let min_weighted = row.try_get::<i64, _>("min_weighted")?;
                let max_weighted = row.try_get::<i64, _>("max_weighted")?;
                weighted = match (min_weighted, max_weighted) {
                    (0, 0) => false,
                    (0, 1) | (1, 1) => true,
                    _ => return Err(invalid_zone(self.origin, "name weighted")),
                };
                weights.push(weight);
            }
            records.push(Record::from_rdata(owner_name.clone(), ttl, data));
        }
        Ok((records, weights, weighted))
    }
}

impl<DB> ZoneStore for SqlStore<'_, DB>
where
    DB: SqlBackend,
    DB::Arguments: IntoArguments<DB>,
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
        if !self.has_cuts {
            return Ok(false);
        }
        self.load_name_present(name, true).await
    }

    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        self.load_name_present(name, false).await
    }

    async fn any_cut_between(&mut self, origin: &LowerName, name: &LowerName) -> Result<bool> {
        if !self.has_cuts || !origin.zone_of(name) {
            return Ok(false);
        }
        let mut ancestors = Vec::new();
        let mut probe = name.clone();
        while probe != *origin {
            ancestors.push(probe.clone());
            probe = probe.base_name();
        }
        Ok(!self.load_names_in(&ancestors, true).await?.is_empty())
    }

    async fn closest_existing_encloser(
        &mut self,
        name: &LowerName,
        origin: &LowerName,
    ) -> Result<LowerName> {
        let mut ancestors = Vec::new();
        let mut probe = name.base_name();
        while probe != *origin {
            if probe.num_labels() == 0 {
                return Ok(origin.clone());
            }
            ancestors.push(probe.clone());
            probe = probe.base_name();
        }
        if ancestors.is_empty() {
            return Ok(origin.clone());
        }
        let present = self.load_names_in(&ancestors, false).await?;
        Ok(ancestors
            .into_iter()
            .find(|candidate| present.contains(&candidate.to_ascii()))
            .unwrap_or_else(|| origin.clone()))
    }

    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<crate::query::RecordSet>> {
        let (records, weights, weighted) =
            self.load_records(lookup, owner, Some(record_type)).await?;
        Ok(
            (!records.is_empty()).then_some(crate::query::RecordSet::Owned {
                records,
                weights,
                weighted,
            }),
        )
    }

    async fn all_rrsets(&mut self, lookup: &LowerName, owner: &LowerName) -> Result<Vec<Record>> {
        self.load_records(lookup, owner, None)
            .await
            .map(|(records, _, _)| records)
    }

    async fn additional_records(
        &mut self,
        targets: &[LowerName],
        limit: usize,
    ) -> Result<Vec<Vec<Record>>> {
        self.load_additional_records(targets, limit).await
    }

    async fn has_dnssec(&mut self) -> Result<bool> {
        crate::zone::Reads::new(&mut *self.conn)
            .zone_has_dnssec(self.zone_id)
            .await
    }
}

#[cfg(test)]
mod tests;
