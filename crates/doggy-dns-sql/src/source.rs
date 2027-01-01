//! Read-only SQL zone source.
//!
//! Every read runs on a read-only connection; the zone row, its cuts and the
//! answer come from one read transaction, so the serial returned with an answer
//! is the snapshot that answer was derived from.

use crate::backend::{Backend, SqlBackend, sql_read_impl};
use crate::query::{answer, route_cut};
use crate::store::SqlStore;
use crate::zone::Reads;
use crate::{LoadMode, LookupResult, ZoneMetadata, ZoneSource};
use anyhow::Result;
use async_trait::async_trait;
use doggy_dns_basic::view::{ViewCatalog, ViewPolicy};
use hickory_proto::rr::{LowerName, RecordType};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, Pool};
use std::sync::Arc;
use std::time::Duration;

pub use crate::error::{
    InvalidZoneError, SignedZoneError, is_invalid_zone, is_permanent_zone_error, is_signed_zone,
};
pub use crate::query::SqlSourceConfig;
pub use crate::snapshot::ZoneSnapshot;

/// What startup read for one configured zone, selected by its `load_mode`.
pub(crate) enum LoadedZone {
    Lazy(Box<ZoneMetadata>),
    Snapshot(Box<ZoneSnapshot>),
}

/// One backend's read side: the pool, the connect options and the limits every
/// read shares.
///
/// The `where` block on the impl states the sqlx bounds `SqlBackend` does not
/// imply — `&mut` of the backend's connection is an executor, its argument
/// buffer is bindable, and the values bound and decoded here are encodable,
/// decodable and indexable on that backend (see `zone.rs`). One block for every
/// read below, because each method needs a slice of it.
pub(crate) struct GenericSource<DB: SqlBackend> {
    pool: Pool<DB>,
    options: <DB::Connection as Connection>::Options,
    max_connections: usize,
    config: SqlSourceConfig,
    /// The process-wide view policy. A lookup's view id is mapped to the view
    /// name the rows are written under; an unknown id is `default`.
    views: ViewPolicy,
}

impl<DB: SqlBackend> GenericSource<DB> {
    pub(crate) fn max_connections(&self) -> usize {
        self.max_connections.max(1)
    }

    pub(crate) fn source_config(&self) -> SqlSourceConfig {
        self.config
    }
}

sql_read_impl!(
    impl<DB> GenericSource<DB> {
        pub(crate) fn connect(
            url: &str,
            max_connections: u32,
            config: SqlSourceConfig,
            views: impl Into<ViewPolicy>,
        ) -> Result<Self> {
            let options = DB::connect_options(url)?;
            // Lazy pool: a temporarily unreachable database must not abort startup;
            // the first metadata/lookup call reports the error and the refresh task
            // installs the zones once the database returns.
            let pool = DB::pool_options()
                .max_connections(max_connections)
                .connect_lazy_with(options.clone());
            Ok(Self {
                pool,
                options,
                max_connections: max_connections as usize,
                config,
                views: views.into(),
            })
        }

        pub(crate) fn options(&self) -> &<DB::Connection as Connection>::Options {
            &self.options
        }

        /// Whether the sessions this source hands out are read-only, measured on a
        /// pooled connection and on a dedicated one opened through the same path
        /// the poller uses. The connect options and the pool's `after_connect` are
        /// the request; this is what the server reports back, so a pool setup step
        /// that never ran — or a dedicated connection that skipped the setup —
        /// shows up here.
        pub(crate) async fn session_read_only(&self) -> Result<bool> {
            let mut pooled = self.pool.acquire().await?;
            if !DB::session_read_only(&mut pooled).await? {
                return Ok(false);
            }
            drop(pooled);
            let mut dedicated = DB::connect_dedicated(&self.options).await?;
            DB::session_read_only(&mut dedicated).await
        }

        pub(crate) async fn metadata_on(
            &self,
            conn: &mut DB::Connection,
            origin: &LowerName,
        ) -> Result<Option<ZoneMetadata>> {
            // The zone row supplies the SOA, the serial and the zone's mode
            // (`authoritative`); the cuts come with it from the same snapshot.
            let views = self.views.load();
            Reads::new(conn).metadata(origin, &views).await
        }

        /// Every zone origin the database holds, read on the caller's connection so
        /// a refresh round sees one snapshot of the zone list and its metadata.
        pub(crate) async fn zone_names_on(&self, conn: &mut DB::Connection) -> Result<Vec<String>> {
            Reads::new(conn).zone_names().await
        }

        /// Every zone origin the database holds, in its own read transaction.
        pub(crate) async fn zone_names(&self) -> Result<Vec<String>> {
            let mut conn = self.pool.acquire().await?;
            Reads::new(&mut *conn).zone_names().await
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
            let mut tx = tokio::time::timeout(metadata_timeout, conn.begin()).await??;
            let zone = match tokio::time::timeout(
                metadata_timeout,
                Reads::new(&mut *tx).load_zone(origin),
            )
            .await
            {
                Ok(zone) => zone?,
                Err(_) => anyhow::bail!("zone row read timed out"),
            };
            let Some(zone) = zone else {
                return Ok(None);
            };
            let views = self.views.load();
            let loaded = match zone.load_mode {
                LoadMode::Lazy => {
                    let metadata = tokio::time::timeout(
                        metadata_timeout,
                        Reads::new(&mut *tx).metadata_for(origin, zone, &views),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("zone metadata read timed out"))??;
                    LoadedZone::Lazy(Box::new(metadata))
                }
                LoadMode::Snapshot => {
                    let snapshot = tokio::time::timeout(
                        build_timeout,
                        Reads::new(&mut *tx).build_snapshot(zone, &views),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("zone snapshot build timed out"))??;
                    LoadedZone::Snapshot(Box::new(snapshot))
                }
            };
            tokio::time::timeout(metadata_timeout, tx.commit()).await??;
            Ok(Some(loaded))
        }

        /// One zone's metadata under a candidate view catalog, in its own read
        /// transaction. Used by view reload preparation; startup and refresh read
        /// through [`Self::load`] and [`Self::metadata_on`] instead, because a
        /// snapshot zone needs its row and data from one transaction.
        pub(crate) async fn metadata_for_views(
            &self,
            origin: &LowerName,
            views: &ViewCatalog,
        ) -> Result<Option<ZoneMetadata>> {
            let mut conn = self.pool.acquire().await?;
            let mut tx = conn.begin().await?;
            let metadata = Reads::new(&mut *tx).metadata(origin, views).await?;
            tx.commit().await?;
            Ok(metadata)
        }

        pub(crate) async fn snapshot_for_views(
            &self,
            origin: &LowerName,
            views: &ViewCatalog,
        ) -> Result<Option<ZoneSnapshot>> {
            let mut conn = self.pool.acquire().await?;
            let mut tx = conn.begin().await?;
            let snapshot = self.snapshot_on_with(&mut tx, origin, views).await?;
            tx.commit().await?;
            Ok(snapshot)
        }

        pub(crate) async fn metadata(&self, origin: &LowerName) -> Result<Option<ZoneMetadata>> {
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
        pub(crate) async fn snapshot(&self, origin: &LowerName) -> Result<Option<ZoneSnapshot>> {
            let mut conn = self.pool.acquire().await?;
            let mut tx = conn.begin().await?;
            let snapshot = self.snapshot_on(&mut tx, origin).await?;
            tx.commit().await?;
            Ok(snapshot)
        }

        /// The same load on a caller's transaction, so a refresh round sees one
        /// database snapshot across its zones.
        pub(crate) async fn snapshot_on(
            &self,
            conn: &mut DB::Connection,
            origin: &LowerName,
        ) -> Result<Option<ZoneSnapshot>> {
            let views = self.views.load();
            self.snapshot_on_with(conn, origin, &views).await
        }

        /// Load one snapshot together with the view data generation its rows were
        /// filtered under, so a build can detect a declaration-changing reload
        /// before it installs stale view data.
        pub(crate) async fn snapshot_on_versioned(
            &self,
            conn: &mut DB::Connection,
            origin: &LowerName,
        ) -> Result<(Option<ZoneSnapshot>, u64)> {
            let (views, generation) = self.views.load_versioned();
            let snapshot = self.snapshot_on_with(conn, origin, &views).await?;
            Ok((snapshot, generation))
        }

        pub(crate) fn views_generation(&self) -> u64 {
            self.views.data_generation()
        }

        async fn snapshot_on_with(
            &self,
            conn: &mut DB::Connection,
            origin: &LowerName,
            views: &ViewCatalog,
        ) -> Result<Option<ZoneSnapshot>> {
            let mut reads = Reads::new(conn);
            let Some(zone) = reads.load_zone(origin).await? else {
                return Ok(None);
            };
            Ok(Some(reads.build_snapshot(zone, views).await?))
        }
    }
);

sql_read_impl!(#[async_trait::async_trait] trait ZoneSource, impl<DB> GenericSource<DB> {
    async fn lookup(
        &self,
        origin: &LowerName,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<LookupResult> {
        self.lookup_routed(origin, view, name, record_type, None)
            .await
    }

    async fn lookup_routed(
        &self,
        origin: &LowerName,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
        route: Option<(u32, bool, bool)>,
    ) -> anyhow::Result<LookupResult> {
        let views = self.views.load();
        let view_name = views.data_view_name(view);
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let Some(zone) = Reads::new(&mut *tx).load_zone(origin).await? else {
            anyhow::bail!("zone {origin} not found");
        };
        let serial = zone.serial;
        let has_cuts = route.is_none_or(|(_, _, has_cuts)| has_cuts);
        let response = {
            let mut store =
                SqlStore::new(&mut *tx, zone.id, &zone.origin_lower, view_name, has_cuts);
            // A commit can introduce a delegation before the next metadata poll.
            // Only a changed serial pays for a walk of the merged view's cuts.
            let mut cut = None;
            if let Some((previous, authoritative, _)) = route {
                anyhow::ensure!(
                    zone.authoritative == authoritative,
                    "zone authority changed before refresh"
                );
                if previous != serial && origin.zone_of(name) {
                    store.enable_cut_probes();
                    cut = store.deepest_cut(&zone.origin_lower, name).await?;
                }
            }
            if let Some(cut) = cut {
                route_cut(&self.config, &zone, &mut store, &cut, name, record_type).await?
            } else {
                answer(&self.config, &zone, &mut store, name, record_type).await?
            }
        };
        tx.commit().await?;
        Ok(LookupResult { serial, response })
    }
});

/// One configured SQL source, opaque over the backend it reads from. The
/// backend is chosen from the URL once, at [`SqlZoneSource::connect`]; every
/// caller above this type sees the same `ZoneSource` contract.
pub struct SqlZoneSource {
    pub(crate) inner: SourceInner,
}

pub(crate) enum SourceInner {
    Sqlite(Arc<GenericSource<sqlx::Sqlite>>),
    #[cfg(feature = "postgres")]
    Postgres(Arc<GenericSource<sqlx::Postgres>>),
    #[cfg(feature = "mysql")]
    MySql(Arc<GenericSource<sqlx::MySql>>),
}

/// Run one expression against whichever backend's source this value owns.
///
/// A plain `match` cannot return the reference: the variants are
/// `GenericSource<DB>` of different `DB`. Expanding the body inside each arm
/// keeps the call site backend-neutral while every arm type-checks against its
/// own backend.
macro_rules! on_source {
    ($self:expr, $inner:ident => $body:expr) => {
        match &$self.inner {
            SourceInner::Sqlite($inner) => $body,
            #[cfg(feature = "postgres")]
            SourceInner::Postgres($inner) => $body,
            #[cfg(feature = "mysql")]
            SourceInner::MySql($inner) => $body,
        }
    };
}

/// Build the backend-typed [`GenericSource`] for one arm of
/// [`SqlZoneSource::connect`]. The enum variant and the sqlx driver are named
/// together in the same expansion, so the source and its backend cannot drift.
macro_rules! connect_inner {
    ($url:expr, $max_connections:expr, $config:expr, $views:expr, $backend:ident, $driver:ty) => {
        Ok(SqlZoneSource {
            inner: SourceInner::$backend(Arc::new(GenericSource::<$driver>::connect(
                $url,
                $max_connections,
                $config,
                $views,
            )?)),
        })
    };
}

impl SqlZoneSource {
    pub fn connect(
        url: &str,
        max_connections: u32,
        config: SqlSourceConfig,
        views: Arc<ViewCatalog>,
    ) -> Result<Self> {
        Self::connect_with_policy(url, max_connections, config, ViewPolicy::new(views))
    }

    pub fn connect_with_policy(
        url: &str,
        max_connections: u32,
        config: SqlSourceConfig,
        views: impl Into<ViewPolicy>,
    ) -> Result<Self> {
        match Backend::from_url(url)? {
            Backend::Sqlite => {
                connect_inner!(url, max_connections, config, views, Sqlite, sqlx::Sqlite)
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres => connect_inner!(
                url,
                max_connections,
                config,
                views,
                Postgres,
                sqlx::Postgres
            ),
            #[cfg(not(feature = "postgres"))]
            Backend::Postgres => {
                anyhow::bail!(
                    "the postgres backend requires the `postgres` cargo feature; enable `sql-postgres` in the binary"
                )
            }
            #[cfg(feature = "mysql")]
            Backend::MySql => {
                connect_inner!(url, max_connections, config, views, MySql, sqlx::MySql)
            }
            #[cfg(not(feature = "mysql"))]
            Backend::MySql => {
                anyhow::bail!(
                    "the mysql backend requires the `mysql` cargo feature; enable `sql-mysql` in the binary"
                )
            }
        }
    }

    pub fn backend(&self) -> Backend {
        match &self.inner {
            SourceInner::Sqlite(_) => Backend::Sqlite,
            #[cfg(feature = "postgres")]
            SourceInner::Postgres(_) => Backend::Postgres,
            #[cfg(feature = "mysql")]
            SourceInner::MySql(_) => Backend::MySql,
        }
    }

    /// Direct metadata read, for tests and benchmarks. Production drives the
    /// generic source inside [`crate::authority::SqlAuthority`].
    #[doc(hidden)]
    pub async fn metadata(&self, origin: &LowerName) -> Result<Option<ZoneMetadata>> {
        on_source!(self, inner => inner.metadata(origin).await)
    }

    /// Direct snapshot build, for tests and benchmarks.
    #[doc(hidden)]
    pub async fn snapshot(&self, origin: &LowerName) -> Result<Option<ZoneSnapshot>> {
        on_source!(self, inner => inner.snapshot(origin).await)
    }

    /// Every zone origin the database holds, for tests and benchmarks.
    #[doc(hidden)]
    pub async fn zone_names(&self) -> Result<Vec<String>> {
        on_source!(self, inner => inner.zone_names().await)
    }

    /// The SQLite connect options, for the SQLite-only contract tests. Another
    /// backend's options are a different type, so this reports `None` for it.
    #[doc(hidden)]
    pub fn sqlite_options(&self) -> Option<&SqliteConnectOptions> {
        match &self.inner {
            SourceInner::Sqlite(inner) => Some(inner.options()),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// Whether the sessions this source hands out are read-only, measured on a
    /// pooled connection and on a dedicated one opened through the same path
    /// the poller uses. Every backend asks its own server; SQLite reports the
    /// interpreter-level `query_only` guard, PostgreSQL the session's
    /// `transaction_read_only` default and MySQL its per-session setting.
    pub async fn session_read_only(&self) -> Result<bool> {
        on_source!(self, inner => inner.session_read_only().await)
    }
}

#[async_trait]
impl ZoneSource for SqlZoneSource {
    async fn lookup_routed(
        &self,
        origin: &LowerName,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
        route: Option<(u32, bool, bool)>,
    ) -> anyhow::Result<LookupResult> {
        on_source!(self, inner => inner.lookup_routed(origin, view, name, record_type, route).await)
    }

    async fn lookup(
        &self,
        origin: &LowerName,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<LookupResult> {
        on_source!(self, inner => ZoneSource::lookup(
            inner.as_ref(),
            origin,
            view,
            name,
            record_type
        )
        .await)
    }
}
