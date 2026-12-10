//! Cache stages: the tail-call targets that serve cached replies.
//!
//! `v4` and `v6` each own one address family's parse and header rewrite.
//! Everything from the DNS header onwards — the gates, the lookup, the TTL and
//! lease handling and the RRL charge — lives in `lookup` and is shared. The ACL
//! stage is a separate program, so its verifier budget does not count against
//! these. The two families share one cache map: a cached reply is DNS bytes,
//! and the addresses and ports are rebuilt from the live query.

mod lookup;
mod rrl;
mod v4;
mod v6;

pub(crate) use v4::{finalize_headers_v4, run_v4};
pub(crate) use v6::{finalize_headers_v6, finish_v6, run_v6};
