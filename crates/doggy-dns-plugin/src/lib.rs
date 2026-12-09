pub mod authority;
pub mod authority_chain;
pub mod builtin;
pub mod cache_purge;
pub mod naming;
pub mod plugin;
pub mod registry;
pub mod response;
pub mod zone_handler;

pub use authority::{AuthorityHandler, ZoneAuthority};
pub use cache_purge::CachePurge;
pub use plugin::{
    Middleware, MiddlewareAction, RequestOutcome, RrlAction, RrlCategory, RrlLimited,
};
pub use response::AuthorityResponse;

pub const APP_NAME: &str = "doggy-dns";
