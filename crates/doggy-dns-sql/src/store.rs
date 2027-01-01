//! Lazy SQL reads for one zone: the `ZoneStore` over a read transaction.

use crate::backend::{ReusableSqlBuilder, SqlBackend, SqlBind, SqlBuilder, sql_read_impl};
use crate::error::{
    invalid_zone, name_weighted_switch, validate_name_weighted, validate_record_weight,
};
use crate::limits::{MAX_ANY_RECORDS, MAX_RECORDS_PER_RRSET, MAX_RRSETS_PER_NAME};
use crate::query::{ZoneStore, ensure_any_limits, is_weighted_type};
use crate::rdata;
use anyhow::Result;
use doggy_dns_basic::view::DEFAULT_VIEW_NAME;
use futures_util::TryStreamExt;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use sqlx::Row;
use std::collections::HashSet;
use tracing::warn;

/// The view merge rule shared by the batched glue query and the per-name read:
/// a view RRset shadows `default` only when it actually holds records.
const VIEW_MERGE_OVERLAY: &str = ", 'default') AND (r.view <> 'default' OR NOT EXISTS (\
                    SELECT 1 FROM rrsets v JOIN records d ON d.rrset_id = v.id \
                    WHERE v.zone_id = r.zone_id AND v.name = r.name \
                    AND v.record_type = r.record_type AND v.view = ";

// The two fixed `load_name_present` statements, pre-rendered for `?` and `$n`
// placeholder styles so a probe does not allocate its SQL on every call.
const NAME_PRESENT_CUTS_SQL: &str = "SELECT 1 FROM names WHERE zone_id = ? \
     AND view IN (?, 'default') AND name = ? AND is_cut = 1 LIMIT 1";
const NAME_PRESENT_CUTS_SQL_NUMBERED: &str = "SELECT 1 FROM names WHERE zone_id = $1 \
     AND view IN ($2, 'default') AND name = $3 AND is_cut = 1 LIMIT 1";
const NAME_PRESENT_SQL: &str =
    "SELECT 1 FROM names WHERE zone_id = ? AND view IN (?, 'default') AND name = ? LIMIT 1";
const NAME_PRESENT_SQL_NUMBERED: &str =
    "SELECT 1 FROM names WHERE zone_id = $1 AND view IN ($2, 'default') AND name = $3 LIMIT 1";
const NAME_WEIGHTED_SQL: &str =
    "SELECT weighted FROM names WHERE zone_id = ? AND view IN (?, 'default') AND name = ?";
const NAME_WEIGHTED_SQL_NUMBERED: &str =
    "SELECT weighted FROM names WHERE zone_id = $1 AND view IN ($2, 'default') AND name = $3";

/// Render the `load_names_in` statement into `out`, reusing the caller's
/// buffer. `keys` placeholders follow the fixed zone and view placeholders.
fn render_names_in_sql<DB: SqlBackend>(key_count: usize, cuts_only: bool, out: &mut String) {
    out.clear();
    out.push_str("SELECT name FROM names WHERE zone_id = ");
    DB::push_placeholder(1, out);
    out.push_str(" AND view IN (");
    DB::push_placeholder(2, out);
    out.push_str(", 'default') AND name IN (");
    for index in 0..key_count {
        if index > 0 {
            out.push_str(", ");
        }
        DB::push_placeholder(index + 3, out);
    }
    out.push_str(if cuts_only { ") AND is_cut = 1" } else { ")" });
}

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
    /// Reusable buffers for name probes: one lookup walks several ancestors and
    /// reuses the rendered `IN` statement and key list without reallocating.
    probe_sql: String,
    probe_keys: Vec<String>,
    /// Reusable statement buffer for fixed-shape record reads.
    sql: String,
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
            probe_sql: String::new(),
            probe_keys: Vec::new(),
            sql: String::new(),
        }
    }

    /// Force cut probes for a serial-change revalidation even when the cached
    /// routing metadata had no cuts.
    pub(crate) fn enable_cut_probes(&mut self) {
        self.has_cuts = true;
    }
}

// The reads behind [`ZoneStore`]. They live on the type rather than as free
// functions so the sqlx bounds are written once.
sql_read_impl!(
    impl<DB> SqlStore<'_, DB> {
        /// Whether the `names` table holds `name` in the selected view or in
        /// `default`, optionally requiring it to be a delegation cut. The union is
        /// what makes a default-only name resolvable for a view client. A default
        /// cut applies to every view, and a view only ever adds its own.
        async fn load_name_present(&mut self, name: &LowerName, cuts_only: bool) -> Result<bool> {
            let key = name.to_ascii();
            let sql = match (cuts_only, DB::NUMBERED_PLACEHOLDERS) {
                (true, true) => NAME_PRESENT_CUTS_SQL_NUMBERED,
                (true, false) => NAME_PRESENT_CUTS_SQL,
                (false, true) => NAME_PRESENT_SQL_NUMBERED,
                (false, false) => NAME_PRESENT_SQL,
            };
            let found = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql))
                .bind(self.zone_id)
                .bind(self.view)
                .bind(key.as_str())
                .fetch_optional(&mut *self.conn)
                .await?;
            Ok(found.is_some())
        }

        /// Validate the weight switch for `name` in the selected view or `default`.
        /// A name has a switch even when it has no address RRset to carry it
        /// through [`Self::load_records`], so a corrupt value still fails closed.
        async fn load_name_weighted(&mut self, name: &LowerName) -> Result<()> {
            let key = name.to_ascii();
            let sql = if DB::NUMBERED_PLACEHOLDERS {
                NAME_WEIGHTED_SQL_NUMBERED
            } else {
                NAME_WEIGHTED_SQL
            };
            let origin = self.origin;
            let zone_id = self.zone_id;
            let view = self.view;
            let mut rows = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql))
                .bind(zone_id)
                .bind(view)
                .bind(key.as_str())
                .fetch(&mut *self.conn);
            while let Some(row) = rows.try_next().await? {
                validate_name_weighted(origin, row.try_get::<i64, _>("weighted")?)?;
            }
            Ok(())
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
            let Self {
                conn,
                zone_id,
                view,
                probe_sql,
                probe_keys,
                ..
            } = self;
            probe_keys.clear();
            probe_keys.extend(names.iter().map(|name| name.to_ascii()));
            render_names_in_sql::<DB>(probe_keys.len(), cuts_only, probe_sql);
            let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(probe_sql.as_str()))
                .bind(*zone_id)
                .bind(*view);
            for key in probe_keys.iter() {
                query = query.bind(key.as_str());
            }
            let mut rows = query.fetch(&mut **conn);
            let mut found = HashSet::with_capacity(probe_keys.len());
            while let Some(row) = rows.try_next().await? {
                found.insert(row.try_get("name")?);
            }
            Ok(found)
        }

        /// Deepest delegation cut strictly below `origin` on `name`'s path, read
        /// in one batched probe. Only the lazy source calls this: the snapshot
        /// store answers from its in-memory cut sets.
        pub(crate) async fn deepest_cut(
            &mut self,
            origin: &LowerName,
            name: &LowerName,
        ) -> Result<Option<LowerName>> {
            if !self.has_cuts || !origin.zone_of(name) {
                return Ok(None);
            }
            let mut ancestors = Vec::new();
            let mut probe = name.clone();
            while probe != *origin {
                ancestors.push(probe.clone());
                probe = probe.base_name();
            }
            if ancestors.is_empty() {
                return Ok(None);
            }
            let cuts = self.load_names_in(&ancestors, true).await?;
            let index = self.probe_keys.iter().position(|key| cuts.contains(key));
            Ok(index.map(|index| ancestors[index].clone()))
        }

        /// Batch the A/AAAA reads for every additional target into one statement,
        /// capped at `limit` rows.
        ///
        /// A cold lookup with many MX/SRV/NS targets otherwise issues two queries
        /// per target inside the same read transaction. The statement orders rows
        /// by the target's answer position, then type; this method groups them
        /// into target order and the caller truncates at `limit`.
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
            let zone_id = self.zone_id;
            let view = self.view;
            let Self {
                conn, sql, origin, ..
            } = self;
            let mut builder =
                SqlBuilder::<DB>::with_capacity(sql, 2 * names.len() + 6, 512 + names.len() * 64);
            if baseline {
                builder.push(
                    "SELECT r.name, r.record_type, r.ttl, c.rdata FROM rrsets r \
                     JOIN records c ON c.rrset_id = r.id WHERE r.zone_id = ",
                );
            } else {
                builder.push(
                    "SELECT s.name, s.record_type, s.ttl, c.rdata FROM (\
                     SELECT r.id, r.name, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
                );
            }
            builder.bind_int(zone_id);
            builder.push(" AND r.name IN (");
            for (index, name) in names.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                builder.bind_text(name.as_str());
            }
            builder.push(") AND r.record_type IN (");
            builder.bind_int(i64::from(u16::from(RecordType::A)));
            builder.push(", ");
            builder.bind_int(i64::from(u16::from(RecordType::AAAA)));
            let prefix = if baseline { "r" } else { "s" };
            if baseline {
                builder.push(") AND r.view = ");
                builder.bind_text(view);
                builder.push(" ORDER BY CASE r.name WHEN ");
            } else {
                builder.push(") AND r.view IN (");
                builder.bind_text(view);
                builder.push(VIEW_MERGE_OVERLAY);
                builder.bind_text(view);
                builder.push(
                    ")) AND EXISTS (SELECT 1 FROM records e WHERE e.rrset_id = r.id)\
                     ) s JOIN records c ON c.rrset_id = s.id ORDER BY CASE s.name WHEN ",
                );
            }
            for (index, name) in names.iter().enumerate() {
                builder.bind_text(name.as_str());
                builder.push(" THEN ");
                builder.push(&index.to_string());
                if index + 1 == names.len() {
                    builder.push(" END, ");
                    builder.push(prefix);
                    builder.push(".record_type, c.ordinal LIMIT ");
                } else {
                    builder.push(" WHEN ");
                }
            }
            builder.bind_int(i64::try_from(limit)?);
            let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(builder.sql()));
            for bind in builder.binds() {
                query = match *bind {
                    SqlBind::Int(value) => query.bind(value),
                    SqlBind::Text(value) => query.bind(value),
                };
            }
            let mut rows = query.fetch(&mut **conn);
            let mut grouped: Vec<Vec<Record>> = names.iter().map(|_| Vec::new()).collect();
            let mut current = 0usize;
            let mut previous_type = None;
            let mut in_set = 0usize;
            let mut owner: Option<Name> = None;
            while let Some(row) = rows.try_next().await? {
                let stored: String = row.try_get("name")?;
                let index = if names.get(current).is_some_and(|name| name == &stored) {
                    current
                } else if let Some(index) = names.iter().position(|name| name == &stored) {
                    current = index;
                    previous_type = None;
                    in_set = 0;
                    owner = None;
                    index
                } else {
                    // The ORDER BY CASE ranks only the requested names; a row
                    // outside that list cannot belong to any target.
                    continue;
                };
                let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
                    .map_err(|_| invalid_zone(origin, "rrset type"))?;
                if previous_type != Some(code) {
                    previous_type = Some(code);
                    in_set = 0;
                }
                in_set += 1;
                anyhow::ensure!(
                    in_set <= MAX_RECORDS_PER_RRSET,
                    "rrset at {stored} holds more than {MAX_RECORDS_PER_RRSET} records"
                );
                let ttl = u32::try_from(row.try_get::<i64, _>("ttl")?)
                    .map_err(|_| invalid_zone(origin, "rrset ttl"))?;
                let blob: Vec<u8> = row.try_get("rdata")?;
                let data = rdata::decode(RecordType::from(code), &blob)
                    .map_err(|_| invalid_zone(origin, "record rdata"))?;
                if owner.is_none() {
                    owner = Some(
                        Name::from_ascii(&stored)
                            .map_err(|_| invalid_zone(origin, "rrset name"))?,
                    );
                }
                let record_owner = owner.as_ref().expect("owner parsed above");
                grouped[index].push(Record::from_rdata(record_owner.clone(), ttl, data));
            }
            drop(rows);
            Ok(grouped)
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
            let collect_weights = ty.is_some_and(is_weighted_type);
            let zone_id = self.zone_id;
            let view = self.view;
            // A non-baseline view bounds the name lookup in a subquery before
            // ordering; otherwise SQLite can scan the entire zone in type order
            // for a merged ANY. The reusable builder appends each placeholder
            // with its bind, so statement and binds cannot drift apart.
            let Self { conn, sql, .. } = self;
            let mut builder = ReusableSqlBuilder::<'_, '_, DB>::new(sql);
            if baseline && collect_weights {
                builder.push(
                    "SELECT r.record_type, r.ttl, c.rdata, c.weight, n.min_weighted, n.max_weighted \
                     FROM rrsets r JOIN records c ON c.rrset_id = r.id \
                     CROSS JOIN (SELECT COALESCE(MIN(weighted), 0) AS min_weighted, \
                     COALESCE(MAX(weighted), 0) AS max_weighted FROM names WHERE zone_id = ",
                );
                builder.bind_int(zone_id)?;
                builder.push(" AND name = ");
                builder.bind_text(name.as_str())?;
                builder.push(" AND view IN (");
                builder.bind_text(view)?;
                builder.push(", 'default')) n WHERE r.zone_id = ");
                builder.bind_int(zone_id)?;
            } else if baseline {
                builder.push(
                    "SELECT r.record_type, r.ttl, c.rdata \
                     FROM rrsets r JOIN records c ON c.rrset_id = r.id WHERE r.zone_id = ",
                );
                builder.bind_int(zone_id)?;
            } else if collect_weights {
                builder.push(
                    "SELECT s.record_type, s.ttl, c.rdata, c.weight, n.min_weighted, n.max_weighted \
                     FROM (\
                     SELECT r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
                );
                builder.bind_int(zone_id)?;
            } else {
                builder.push(
                    "SELECT s.record_type, s.ttl, c.rdata FROM (\
                     SELECT r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ",
                );
                builder.bind_int(zone_id)?;
            }
            builder.push(" AND r.name = ");
            builder.bind_text(name.as_str())?;
            builder.push(predicate);
            builder.bind_int(i64::from(u16::from(code)))?;
            if baseline {
                builder.push(" AND r.view = ");
                builder.bind_text(view)?;
                builder.push(" ORDER BY r.record_type, c.ordinal LIMIT ");
                builder.bind_int(i64::try_from(cap + 1)?)?;
            } else {
                builder.push(" AND r.view IN (");
                builder.bind_text(view)?;
                builder.push(VIEW_MERGE_OVERLAY);
                builder.bind_text(view)?;
                builder
                    .push(")) AND EXISTS (SELECT 1 FROM records e WHERE e.rrset_id = r.id) LIMIT ");
                builder.bind_int(i64::try_from(MAX_RRSETS_PER_NAME + 1)?)?;
                if collect_weights {
                    builder.push(
                        ") s JOIN records c ON c.rrset_id = s.id \
                         CROSS JOIN (SELECT COALESCE(MIN(weighted), 0) AS min_weighted, \
                         COALESCE(MAX(weighted), 0) AS max_weighted FROM names WHERE zone_id = ",
                    );
                    builder.bind_int(zone_id)?;
                    builder.push(" AND name = ");
                    builder.bind_text(name.as_str())?;
                    builder.push(" AND view IN (");
                    builder.bind_text(view)?;
                    builder.push(", 'default')) n ORDER BY s.record_type, c.ordinal LIMIT ");
                    builder.bind_int(i64::try_from(cap + 1)?)?;
                } else {
                    builder.push(
                        ") s JOIN records c ON c.rrset_id = s.id ORDER BY s.record_type, c.ordinal LIMIT ",
                    );
                    builder.bind_int(i64::try_from(cap + 1)?)?;
                }
            }
            let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(builder.sql()));
            for bind in builder.binds() {
                query = match *bind {
                    SqlBind::Int(value) => query.bind(value),
                    SqlBind::Text(value) => query.bind(value),
                };
            }
            let mut rows = query.fetch(&mut **conn);
            let mut records = Vec::new();
            let mut weights = Vec::new();
            let mut weighted = false;
            let mut owner_name: Option<Name> = None;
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
                if collect_weights {
                    let weight =
                        validate_record_weight(self.origin, row.try_get::<i64, _>("weight")?)?;
                    let min_weighted = row.try_get::<i64, _>("min_weighted")?;
                    let max_weighted = row.try_get::<i64, _>("max_weighted")?;
                    weighted = name_weighted_switch(self.origin, min_weighted, max_weighted)?;
                    weights.push(weight);
                }
                let owner_name = owner_name.get_or_insert_with(|| Name::from(owner.clone()));
                records.push(Record::from_rdata(owner_name.clone(), ttl, data));
            }
            Ok((records, weights, weighted))
        }
    }
);

sql_read_impl!(trait ZoneStore, impl<DB> SqlStore<'_, DB> {
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool> {
        if !self.has_cuts {
            return Ok(false);
        }
        self.load_name_present(name, true).await
    }

    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        self.load_name_present(name, false).await
    }

    async fn check_weighted_switch(&mut self, name: &LowerName) -> Result<()> {
        self.load_name_weighted(name).await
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
});

#[cfg(test)]
mod tests;
