//! One publication point for DNS requests and the query-facing MCP tools.

mod coordinator;
mod plan;
mod report;
#[cfg(test)]
mod tests;

pub(crate) use coordinator::{Coordinator, Factory, ReloadError, Runtime};
