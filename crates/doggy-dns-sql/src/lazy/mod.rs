//! Lazy single-zone authority backed by a [`ZoneSource`](crate::ZoneSource).

mod cache;
mod config;
mod flight;
mod handler;

pub use config::LazyZoneConfig;
pub use handler::LazyZoneHandler;
pub(crate) use handler::SerialOrder;
