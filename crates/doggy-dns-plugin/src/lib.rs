pub mod authority;
pub mod authority_chain;
pub mod builtin;
pub mod cache_purge;
pub mod explain;
pub mod naming;
pub mod plugin;
pub mod response;
mod weight;
pub mod xdp;
pub mod zone_handler;
pub mod zone_scope;

pub use authority::{AuthorityHandler, ZoneAuthority};
pub use cache_purge::CachePurge;
pub use plugin::{
    Middleware, MiddlewareAction, RequestOutcome, RrlAction, RrlCategory, RrlLimited,
};
pub use response::AuthorityResponse;
pub use xdp::{
    MAX_RESPONSE_SIZE, XdpAdmission, XdpCacheAdmission, XdpCacheShape, xdp_cache_admission,
    xdp_cache_shape,
};
pub use zone_scope::ZoneSet;

pub const APP_NAME: &str = "doggy-dns";
