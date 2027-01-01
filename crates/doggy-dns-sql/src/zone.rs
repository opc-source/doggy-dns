//! The `zones` row, the metadata reads that produce one, and the whole-zone
//! read a snapshot is built from.

use crate::ZoneMetadata;
use crate::backend::{SqlBackend, render_sql, sql_read_impl};
use crate::error::{SignedZoneError, invalid_zone, validate_record_weight};
use crate::limits::{MAX_RECORDS_PER_RRSET, MAX_RRSETS_PER_NAME};
use crate::rdata;
use crate::snapshot::{SnapshotRrset, SnapshotRrsetBuilder, ViewData, ZoneSnapshot};
use anyhow::Result;
use doggy_dns_basic::view::{DEFAULT_VIEW_ID, DEFAULT_VIEW_NAME, ViewCatalog};
use futures_util::TryStreamExt;
use hickory_proto::rr::rdata::SOA;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::LazyLock;
use tracing::warn;

/// Constant `IN (...)` predicate for DNSSEC type codes, built once.
fn dnssec_predicate() -> String {
    format!(
        " AND record_type IN ({}) LIMIT 1",
        crate::query::DNSSEC_TYPE_CODES
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

// Fixed DNSSEC probe statements, pre-rendered for both placeholder styles.
static DNSSEC_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM rrsets WHERE zone_id = ?{}",
        dnssec_predicate()
    )
});
static DNSSEC_SQL_NUMBERED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM rrsets WHERE zone_id = $1{}",
        dnssec_predicate()
    )
});

// Per-view maps start at a small estimate rather than counting the catalog on
// every load.
const ESTIMATED_VIEWS: usize = 8;
// Fixed statements are pre-rendered for both placeholder styles so a lazy cold
// lookup does not allocate its SQL on every call.
const LOAD_ZONE_SQL: &str = "SELECT id, authoritative, load_mode, soa_mname, soa_rname, soa_serial, \
     soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl FROM zones WHERE name = ?";
const LOAD_ZONE_SQL_NUMBERED: &str = "SELECT id, authoritative, load_mode, soa_mname, soa_rname, \
     soa_serial, soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl FROM zones WHERE name = $1";
const LOAD_CUTS_SQL: &str = "SELECT view, name FROM names WHERE zone_id = ? AND is_cut = 1";
const LOAD_CUTS_SQL_NUMBERED: &str =
    "SELECT view, name FROM names WHERE zone_id = $1 AND is_cut = 1";
const LOAD_SNAPSHOT_NAMES_SQL: &str =
    "SELECT view, name, is_cut, weighted FROM names WHERE zone_id = ?";
const LOAD_SNAPSHOT_NAMES_SQL_NUMBERED: &str =
    "SELECT view, name, is_cut, weighted FROM names WHERE zone_id = $1";

// Every read below is generic over `DB: SqlBackend`, and each one states the
// sqlx bounds `SqlBackend` does not: `&mut` of the backend's connection is an
// executor, the backend's argument buffer is bindable, and the values bound and
// decoded here are encodable, decodable and indexable on that backend. They are
// written once, on `Reads`, rather than per read function: an inherent impl's
// where-clauses are proved at the call site, so a caller that already carries
// the block (`GenericSource`, `Inner`) reaches the reads through it.
//
// Each statement is rendered by `render_sql`, which writes the backend's own
// placeholders (`?`, or `$n` for a numbered backend) between literal segments,
// and is then executed through `sqlx::query` with one `.bind(…)` per
// placeholder. The SQL and its binds therefore live side by side, so neither can
// be edited without the other.

/// How one zone reads its data: `lazy` reads the database on a cache miss,
/// `snapshot` keeps the whole zone in memory and reads the database only at
/// load/refresh. It is the `zones.load_mode` column, so it travels with the
/// zone's metadata.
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

/// The read-side seam over one backend connection. Its one inherent impl below
/// states the sqlx bounds every read needs; a caller builds it around the
/// connection it already holds, so no read repeats them.
pub(crate) struct Reads<'a, DB: SqlBackend> {
    conn: &'a mut DB::Connection,
}

impl<'a, DB: SqlBackend> Reads<'a, DB> {
    pub(crate) fn new(conn: &'a mut DB::Connection) -> Self {
        Self { conn }
    }
}

sql_read_impl!(
    impl<DB> Reads<'_, DB> {
        /// Every zone origin in the database, as canonical lowercase FQDN strings.
        ///
        /// The `zones` table is the authority for the served set; a configured
        /// `zones` list only narrows what this returns.
        pub(crate) async fn zone_names(&mut self) -> Result<Vec<String>> {
            let rows = sqlx::query::<DB>("SELECT name FROM zones ORDER BY name")
                .fetch_all(&mut *self.conn)
                .await?;
            let mut names = Vec::with_capacity(rows.len());
            for row in rows {
                names.push(row.try_get("name")?);
            }
            Ok(names)
        }

        pub(crate) async fn load_zone(&mut self, origin: &LowerName) -> Result<Option<ZoneRow>> {
            let key = origin.to_ascii();
            let sql = if DB::NUMBERED_PLACEHOLDERS {
                LOAD_ZONE_SQL_NUMBERED
            } else {
                LOAD_ZONE_SQL
            };
            let row = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql))
                .bind(key.as_str())
                .fetch_optional(&mut *self.conn)
                .await?;
            let Some(row) = row else {
                return Ok(None);
            };
            let invalid = |field: &'static str| invalid_zone(origin, field);
            let serial = u32::try_from(row.try_get::<i64, _>("soa_serial")?)
                .map_err(|_| invalid("soa_serial"))?;
            let minimum = u32::try_from(row.try_get::<i64, _>("soa_minimum")?)
                .map_err(|_| invalid("soa_minimum"))?;
            let soa_ttl =
                u32::try_from(row.try_get::<i64, _>("soa_ttl")?).map_err(|_| invalid("soa_ttl"))?;
            let soa = SOA::new(
                Name::from_ascii(row.try_get::<String, _>("soa_mname")?)
                    .map_err(|_| invalid("soa_mname"))?,
                Name::from_ascii(row.try_get::<String, _>("soa_rname")?)
                    .map_err(|_| invalid("soa_rname"))?,
                serial,
                i32::try_from(row.try_get::<i64, _>("soa_refresh")?)
                    .map_err(|_| invalid("soa_refresh"))?,
                i32::try_from(row.try_get::<i64, _>("soa_retry")?)
                    .map_err(|_| invalid("soa_retry"))?,
                i32::try_from(row.try_get::<i64, _>("soa_expire")?)
                    .map_err(|_| invalid("soa_expire"))?,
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

        /// One zone's metadata: its row plus the cuts read beside it. A configured
        /// zone with no row is `Ok(None)`. `views` decides which `view` values a cut
        /// row may carry (see [`Self::load_cuts`]).
        pub(crate) async fn metadata(
            &mut self,
            origin: &LowerName,
            views: &ViewCatalog,
        ) -> Result<Option<ZoneMetadata>> {
            let Some(zone) = self.load_zone(origin).await? else {
                return Ok(None);
            };
            Ok(Some(self.metadata_for(origin, zone, views).await?))
        }

        /// The metadata of a row already read on this connection, so a caller that
        /// read the row itself does not read it twice.
        ///
        /// `docs/sql-zones.md#the-writers-contract`: this phase serves unsigned zones only, so a zone carrying any
        /// DNSSEC RRset is refused here, in the same transaction that read the zone.
        pub(crate) async fn metadata_for(
            &mut self,
            origin: &LowerName,
            zone: ZoneRow,
            views: &ViewCatalog,
        ) -> Result<ZoneMetadata> {
            if self.zone_has_dnssec(zone.id).await? {
                return Err(anyhow::Error::new(SignedZoneError {
                    origin: origin.clone(),
                }));
            }
            let cuts = self.load_cuts(zone.id, origin, views).await?;
            Ok(ZoneMetadata::new(
                zone.origin,
                zone.soa_ttl,
                zone.soa,
                Arc::new(cuts),
                zone.authoritative,
                zone.load_mode,
            ))
        }

        pub(crate) async fn load_cuts(
            &mut self,
            zone_id: i64,
            origin: &LowerName,
            views: &ViewCatalog,
        ) -> Result<HashMap<String, HashSet<LowerName>>> {
            let sql = if DB::NUMBERED_PLACEHOLDERS {
                LOAD_CUTS_SQL_NUMBERED
            } else {
                LOAD_CUTS_SQL
            };
            let mut rows = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql))
                .bind(zone_id)
                .fetch(&mut *self.conn);
            // Grouped by view: a view's cut set is checked beside `default`'s, so a
            // view cut applies to that view and default's applies to every view.
            let mut cuts: HashMap<String, HashSet<LowerName>> =
                HashMap::with_capacity(ESTIMATED_VIEWS);
            let mut warned = HashSet::new();
            while let Some(row) = rows.try_next().await? {
                let view: String = row.try_get("view")?;
                // A row under a view the configuration does not declare is read by no
                // lookup, so it cannot fail the load: the snapshot build skips such
                // rows the same way, before it looks at the name. `default` and a
                // declared view stay fail-closed below.
                if stored_view_id(views, origin, &view, &mut warned).is_none() {
                    continue;
                }
                let stored: String = row.try_get("name")?;
                let name =
                    Name::from_ascii(&stored).map_err(|_| invalid_zone(origin, "cut name"))?;
                let cut = LowerName::from(name);
                // Lookups bind `LowerName`, so a row that is not already lowercase and
                // dot-terminated can never match: the cut would be silently ignored.
                // The schema CHECK rejects such a row, but this defense covers a
                // database built without it; a data error must not retry forever.
                if stored != cut.to_ascii() {
                    return Err(invalid_zone(origin, "cut name"));
                }
                cuts.entry(view).or_default().insert(cut);
            }
            Ok(cuts)
        }

        pub(crate) async fn zone_has_dnssec(&mut self, zone_id: i64) -> Result<bool> {
            let sql = if DB::NUMBERED_PLACEHOLDERS {
                DNSSEC_SQL_NUMBERED.as_str()
            } else {
                DNSSEC_SQL.as_str()
            };
            let found = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql))
                .bind(zone_id)
                .fetch_optional(&mut *self.conn)
                .await?;
            Ok(found.is_some())
        }

        /// Read one whole zone, grouped by view. A signed zone is refused for the
        /// same reason a lazy load refuses one: it cannot be represented as an
        /// in-memory zone this phase serves. Every view keeps its own name set, cuts
        /// and RRsets; `default` answers whatever a selected view does not hold.
        pub(crate) async fn build_snapshot(
            &mut self,
            zone: ZoneRow,
            views: &ViewCatalog,
        ) -> Result<ZoneSnapshot> {
            let origin = zone.origin_lower.clone();
            if self.zone_has_dnssec(zone.id).await? {
                return Err(anyhow::Error::new(SignedZoneError {
                    origin: origin.clone(),
                }));
            }
            // A view the configuration does not declare is skipped on both reads,
            // and the first skipped row of each such name is logged once.
            let mut warned = HashSet::new();
            let mut bytes = 0usize;
            let mut per_view = self
                .load_snapshot_names(zone.id, &origin, views, &mut warned, &mut bytes)
                .await?;
            let mut rrset_builders =
                HashMap::<u32, HashMap<LowerName, Vec<SnapshotRrsetBuilder>>>::new();

            let mut skipped_soa = HashSet::new();
            let mut record_count = 0usize;
            let sql = render_sql::<DB>(&[
                "SELECT r.id, r.view, r.name, r.record_type, r.ttl, c.rdata, c.weight \
             FROM rrsets r JOIN records c ON c.rrset_id = r.id \
             WHERE r.zone_id = ",
                " ORDER BY r.id, c.ordinal",
            ]);
            let mut rows = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(zone.id)
                .fetch(&mut *self.conn);
            while let Some(row) = rows.try_next().await? {
                let rrset_id: i64 = row.try_get("id")?;
                let stored_view: String = row.try_get("view")?;
                let Some(view_id) = stored_view_id(views, &origin, &stored_view, &mut warned)
                else {
                    continue;
                };
                let stored: String = row.try_get("name")?;
                let name = snapshot_name(&origin, &stored, "rrset name")?;
                let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
                    .map_err(|_| invalid_zone(&origin, "rrset type"))?;
                let record_type = RecordType::from(code);
                if record_type == RecordType::SOA {
                    if skipped_soa.insert(rrset_id) {
                        warn!(
                            zone = %origin,
                            name = %name,
                            "ignoring a stored SOA rrset; the zones row is the source"
                        );
                    }
                    continue;
                }
                let ttl = u32::try_from(row.try_get::<i64, _>("ttl")?)
                    .map_err(|_| invalid_zone(&origin, "rrset ttl"))?;
                let blob: Vec<u8> = row.try_get("rdata")?;
                let collect_weight = matches!(record_type, RecordType::A | RecordType::AAAA);
                bytes = bytes.saturating_add(
                    stored.len() + blob.len() + 64 + if collect_weight { 4 } else { 0 },
                );
                let data = rdata::decode(record_type, &blob)
                    .map_err(|_| invalid_zone(&origin, "record rdata"))?;
                let weight = validate_record_weight(&origin, row.try_get::<i64, _>("weight")?)?;
                let sets = rrset_builders
                    .entry(view_id)
                    .or_default()
                    .entry(name.clone())
                    .or_insert_with(|| Vec::with_capacity(1));
                let record = Record::from_rdata(Name::from(name), ttl, data);
                // Numeric wire order is shared by typed lookup and full ANY.
                match sets.binary_search_by_key(&code, |set| u16::from(set.record_type)) {
                    Ok(i) => {
                        let records = &mut sets[i].records;
                        if records.len() >= MAX_RECORDS_PER_RRSET {
                            return Err(invalid_zone(&origin, "records per rrset"));
                        }
                        records.push(record);
                        if collect_weight {
                            sets[i].weights.push(weight);
                        }
                    }
                    Err(i) => {
                        if sets.len() >= MAX_RRSETS_PER_NAME {
                            return Err(invalid_zone(&origin, "rrsets per name"));
                        }
                        sets.insert(
                            i,
                            SnapshotRrsetBuilder {
                                record_type,
                                records: vec![record],
                                weights: if collect_weight {
                                    vec![weight]
                                } else {
                                    Vec::new()
                                },
                            },
                        );
                    }
                }
                record_count += 1;
            }
            for (view_id, sets_by_name) in rrset_builders {
                let view = per_view.entry(view_id).or_default();
                for (name, sets) in sets_by_name {
                    view.rrsets.insert(
                        name,
                        sets.into_iter()
                            .map(|builder| SnapshotRrset {
                                record_type: builder.record_type,
                                records: builder.records.into(),
                                weights: builder.weights.into(),
                            })
                            .collect(),
                    );
                }
            }
            Ok(ZoneSnapshot::assemble(zone, per_view, record_count, bytes))
        }

        /// Every `names` row of one zone, grouped by view into that view's whole
        /// name set and its delegation cuts. `bytes` accumulates the estimate the
        /// build reports; rows of an undeclared view are not counted because they
        /// never enter the snapshot.
        async fn load_snapshot_names(
            &mut self,
            zone_id: i64,
            origin: &LowerName,
            views: &ViewCatalog,
            warned: &mut HashSet<String>,
            bytes: &mut usize,
        ) -> Result<HashMap<u32, ViewData>> {
            let sql = if DB::NUMBERED_PLACEHOLDERS {
                LOAD_SNAPSHOT_NAMES_SQL_NUMBERED
            } else {
                LOAD_SNAPSHOT_NAMES_SQL
            };
            let mut rows = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql))
                .bind(zone_id)
                .fetch(&mut *self.conn);
            let mut per_view = HashMap::<u32, ViewData>::with_capacity(ESTIMATED_VIEWS);
            while let Some(row) = rows.try_next().await? {
                let stored_view: String = row.try_get("view")?;
                let Some(view_id) = stored_view_id(views, origin, &stored_view, warned) else {
                    continue;
                };
                let stored: String = row.try_get("name")?;
                let name = snapshot_name(origin, &stored, "name")?;
                *bytes = bytes.saturating_add(stored.len() + 48);
                let data = per_view.entry(view_id).or_default();
                if row.try_get::<i64, _>("is_cut")? != 0 {
                    data.cuts.insert(name.clone());
                }
                let weighted = match row.try_get::<i64, _>("weighted")? {
                    0 => false,
                    1 => true,
                    _ => return Err(invalid_zone(origin, "name weighted")),
                };
                if weighted {
                    data.weighted_names.insert(name.clone());
                }
                data.names.insert(name);
            }
            Ok(per_view)
        }
    }
);

/// The view id rows written under `stored` belong to. `default` is the implicit
/// baseline view — it is never declared, so the catalog does not know it — and
/// any other name must be declared. An undeclared view's rows are skipped, and
/// the first skip per name is logged once so a writer typo is visible without
/// flooding the log with one line per row.
fn stored_view_id(
    views: &ViewCatalog,
    origin: &LowerName,
    stored: &str,
    warned: &mut HashSet<String>,
) -> Option<u32> {
    if stored == DEFAULT_VIEW_NAME {
        return Some(DEFAULT_VIEW_ID);
    }
    let id = views.id(stored);
    if id.is_none() && warned.insert(stored.to_owned()) {
        warn!(
            zone = %origin,
            view = stored,
            "ignoring rows for a view not declared in the configuration"
        );
    }
    id
}

fn snapshot_name(origin: &LowerName, stored: &str, field: &'static str) -> Result<LowerName> {
    let name = Name::from_ascii(stored).map_err(|_| invalid_zone(origin, field))?;
    let lower = LowerName::from(name);
    if stored != lower.to_ascii() {
        return Err(invalid_zone(origin, field));
    }
    Ok(lower)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::render_sql;

    #[test]
    fn fixed_statements_match_render_sql() {
        let zone = [
            "SELECT id, authoritative, load_mode, soa_mname, soa_rname, soa_serial, \
             soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl FROM zones WHERE name = ",
            "",
        ];
        let cuts = [
            "SELECT view, name FROM names WHERE zone_id = ",
            " AND is_cut = 1",
        ];
        let snapshot_names = [
            "SELECT view, name, is_cut, weighted FROM names WHERE zone_id = ",
            "",
        ];
        assert_eq!(LOAD_ZONE_SQL, render_sql::<sqlx::Sqlite>(&zone));
        assert_eq!(LOAD_CUTS_SQL, render_sql::<sqlx::Sqlite>(&cuts));
        assert_eq!(
            LOAD_SNAPSHOT_NAMES_SQL,
            render_sql::<sqlx::Sqlite>(&snapshot_names)
        );
        let dnssec = ["SELECT 1 FROM rrsets WHERE zone_id = ", &dnssec_predicate()];
        assert_eq!(*DNSSEC_SQL, render_sql::<sqlx::Sqlite>(&dnssec));
        #[cfg(feature = "postgres")]
        {
            assert_eq!(LOAD_ZONE_SQL_NUMBERED, render_sql::<sqlx::Postgres>(&zone));
            assert_eq!(LOAD_CUTS_SQL_NUMBERED, render_sql::<sqlx::Postgres>(&cuts));
            assert_eq!(
                LOAD_SNAPSHOT_NAMES_SQL_NUMBERED,
                render_sql::<sqlx::Postgres>(&snapshot_names)
            );
            assert_eq!(*DNSSEC_SQL_NUMBERED, render_sql::<sqlx::Postgres>(&dnssec));
        }
    }
}
