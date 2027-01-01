//! The public, backend-erased entry point over [`Inner`].

use super::{Inner, PreparedViews, SqlSnapshot};
use crate::SourceHealth;
use crate::backend::Backend;
use crate::lazy::LazyZoneConfig;
use crate::source::{SourceInner, SqlZoneSource};
use doggy_dns_basic::view::{ViewCatalog, ViewPolicy};
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::explain::AuthorityExplain;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::sync::Arc;
use std::time::Duration;

/// One plugin's SQL zones, opaque over the backend its source read from. The
/// backend is chosen once, at [`SqlZoneSource::connect`]; every caller above
/// this type sees the same [`AuthorityHandler`] contract.
pub struct SqlAuthority {
    inner: AuthorityInner,
}

enum AuthorityInner {
    Sqlite(Arc<Inner<sqlx::Sqlite>>),
    #[cfg(feature = "postgres")]
    Postgres(Arc<Inner<sqlx::Postgres>>),
    #[cfg(feature = "mysql")]
    MySql(Arc<Inner<sqlx::MySql>>),
}

/// Run one expression against whichever backend's [`Inner`] this authority owns.
///
/// A plain `match` cannot return the reference: the variants are `Inner<DB>` of
/// different `DB`. Expanding the body inside each arm keeps the call site
/// backend-neutral while every arm type-checks against its own backend.
macro_rules! on_inner {
    ($self:expr, $inner:ident => $body:expr) => {
        match &$self.inner {
            AuthorityInner::Sqlite($inner) => $body,
            #[cfg(feature = "postgres")]
            AuthorityInner::Postgres($inner) => $body,
            #[cfg(feature = "mysql")]
            AuthorityInner::MySql($inner) => $body,
        }
    };
}

/// Build the backend-typed [`Inner`] for one arm of [`SqlAuthority::build`].
///
/// Each arm names the backend, the sqlx driver whose `Inner` it builds and the
/// build's values, so the source's own backend selects the `Inner` it can
/// serve. A source of another backend is reported as an error rather than
/// panicking; the two enums are built together, so it cannot happen.
macro_rules! build_inner {
    ($source:expr, $backend:ident, $driver:ty, $origins:expr, $config:expr, $views:expr, $health:expr, $default:expr) => {{
        let backend_source = match &$source.inner {
            SourceInner::$backend(generic) => Arc::clone(generic),
            #[allow(unreachable_patterns)]
            _ => anyhow::bail!(concat!(
                "the source is not a ",
                stringify!($backend),
                " source"
            )),
        };
        let inner =
            Inner::<$driver>::build(backend_source, $origins, $config, $views, $health, $default)
                .await?;
        Ok(Self {
            inner: AuthorityInner::$backend(Arc::new(inner)),
        })
    }};
}

impl SqlAuthority {
    /// Load every configured zone's metadata through the source's backend: the
    /// source's arm is destructured inside [`build_inner!`], so the `Inner` that
    /// is built is always the one its backend-typed `GenericSource` needs.
    pub async fn build(
        source: Arc<SqlZoneSource>,
        origins: Vec<LowerName>,
        config: LazyZoneConfig,
        views: Arc<ViewCatalog>,
        source_health: Arc<SourceHealth>,
        default_authoritative: bool,
    ) -> anyhow::Result<Self> {
        Self::build_with_policy(
            source,
            origins,
            config,
            ViewPolicy::new(views),
            source_health,
            default_authoritative,
        )
        .await
    }

    pub async fn build_with_policy(
        source: Arc<SqlZoneSource>,
        origins: Vec<LowerName>,
        config: LazyZoneConfig,
        views: ViewPolicy,
        source_health: Arc<SourceHealth>,
        default_authoritative: bool,
    ) -> anyhow::Result<Self> {
        match source.backend() {
            Backend::Sqlite => build_inner!(
                source,
                Sqlite,
                sqlx::Sqlite,
                origins,
                config,
                views,
                source_health,
                default_authoritative
            ),
            #[cfg(feature = "postgres")]
            Backend::Postgres => build_inner!(
                source,
                Postgres,
                sqlx::Postgres,
                origins,
                config,
                views,
                source_health,
                default_authoritative
            ),
            #[cfg(not(feature = "postgres"))]
            Backend::Postgres => {
                anyhow::bail!(
                    "the postgres backend requires the `postgres` cargo feature; enable `sql-postgres` in the binary"
                )
            }
            #[cfg(feature = "mysql")]
            Backend::MySql => build_inner!(
                source,
                MySql,
                sqlx::MySql,
                origins,
                config,
                views,
                source_health,
                default_authoritative
            ),
            #[cfg(not(feature = "mysql"))]
            Backend::MySql => {
                anyhow::bail!(
                    "the mysql backend requires the `mysql` cargo feature; enable `sql-mysql` in the binary"
                )
            }
        }
    }

    /// Lock a reload holds while reading view data or publishing a catalog
    /// swap, so metadata poll rounds cannot interleave with either.
    pub fn reload_barrier(&self) -> Arc<tokio::sync::Mutex<()>> {
        on_inner!(self, inner => Arc::clone(&inner.reload_barrier))
    }

    /// Changes whenever a metadata round or snapshot install acquires the
    /// reload barrier; a reload compares it under the barrier before commit.
    pub fn reload_epoch(&self) -> u64 {
        on_inner!(self, inner => inner.reload_epoch.load(std::sync::atomic::Ordering::Acquire))
    }

    pub async fn prepare_views(&self, views: &ViewCatalog) -> anyhow::Result<PreparedViews> {
        match &self.inner {
            AuthorityInner::Sqlite(inner) => inner.prepare_views(views).await,
            #[cfg(feature = "postgres")]
            AuthorityInner::Postgres(inner) => inner.prepare_views(views).await,
            #[cfg(feature = "mysql")]
            AuthorityInner::MySql(inner) => inner.prepare_views(views).await,
        }
    }

    pub fn clear_build_retries(&self, origins: &[LowerName]) {
        on_inner!(self, inner => inner.clear_build_retries(origins));
    }

    pub fn snapshot(&self) -> SqlSnapshot {
        on_inner!(self, inner => inner.snapshot())
    }

    pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
        on_inner!(self, inner => inner.spawn_refresh(interval))
    }

    /// Reschedule the next probe without interrupting a transaction or
    /// discarding the dedicated connection's change signal.
    pub fn set_refresh_interval_secs(&self, seconds: std::num::NonZeroU32) {
        let interval = Duration::from_secs(seconds.get().into());
        on_inner!(self, inner => inner.poll_interval.send_replace(interval));
    }

    /// The SQLite-only refresh helper used by the SQLite suites.
    pub async fn refresh_metadata_sqlite(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> anyhow::Result<()> {
        match &self.inner {
            AuthorityInner::Sqlite(inner) => inner.refresh_metadata(conn).await,
            #[allow(unreachable_patterns)]
            _ => anyhow::bail!("not a sqlite authority"),
        }
    }

    /// The PostgreSQL equivalent of [`Self::refresh_metadata_sqlite`]: one
    /// metadata round on the caller's connection, without the poller's budgets.
    #[cfg(feature = "postgres")]
    pub async fn refresh_metadata_postgres(
        &self,
        conn: &mut sqlx::postgres::PgConnection,
    ) -> anyhow::Result<()> {
        match &self.inner {
            #[cfg(feature = "postgres")]
            AuthorityInner::Postgres(inner) => inner.refresh_metadata(conn).await,
            _ => anyhow::bail!("not a postgres authority"),
        }
    }

    /// The MySQL equivalent of [`Self::refresh_metadata_sqlite`]: one metadata
    /// round on the caller's connection, without the poller's budgets.
    #[cfg(feature = "mysql")]
    pub async fn refresh_metadata_mysql(
        &self,
        conn: &mut sqlx::MySqlConnection,
    ) -> anyhow::Result<()> {
        match &self.inner {
            #[cfg(feature = "mysql")]
            AuthorityInner::MySql(inner) => inner.refresh_metadata(conn).await,
            _ => anyhow::bail!("not a mysql authority"),
        }
    }
}

#[async_trait::async_trait]
impl AuthorityHandler for SqlAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        on_inner!(self, inner => inner
            .lookup(name, record_type, request_info, options, view)
            .await)
    }

    fn is_authoritative(&self) -> bool {
        on_inner!(self, inner => inner.is_authoritative())
    }

    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        on_inner!(self, inner => inner.is_authoritative_for(name))
    }

    async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        on_inner!(self, inner => inner.explain_route(name, record_type, view).await)
    }
}

impl CachePurge for SqlAuthority {
    fn clear_before_refresh(&self) -> bool {
        false
    }

    fn clear_all(&self) {
        on_inner!(self, inner => inner.clear_all())
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        on_inner!(self, inner => inner.clear_name(name, record_types))
    }
}
