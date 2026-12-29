//! Bounds on one lookup or one snapshot, so a hostile or accidental row count
//! cannot turn a query into unbounded reads or memory.

pub(crate) const MAX_ADDITIONAL_TARGETS: usize = 32;
pub(crate) const MAX_ADDITIONAL_RECORDS: usize = 4096;
pub(crate) const MAX_RRSETS_PER_NAME: usize = 128;
pub(crate) const MAX_RECORDS_PER_RRSET: usize = 1024;
pub(crate) const MAX_ANY_RECORDS: usize = 4096;
pub(crate) const MAX_CNAME_LINKS: usize = 8;
pub(crate) const MAX_CNAME_RECORDS: usize = 4096;
pub(crate) const MAX_RECORD_WEIGHT: u32 = 100;
