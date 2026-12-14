use anyhow::{Context, Result};
use hickory_proto::rr::{Name, RecordSet};
use hickory_proto::serialize::txt::Parser;
use std::net::IpAddr;
use std::path::Path;

/// Read the IANA root hints file and return every A/AAAA address. Only the
/// addresses bootstrap resolution; later ones are learned from the roots.
pub fn parse_roots(path: &Path) -> Result<Vec<IpAddr>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading roots file {}", path.display()))?;
    let (_zone, records) = Parser::new(text, Some(path.to_path_buf()), Some(Name::root()))
        .parse()
        .map_err(|error| anyhow::anyhow!("failed to parse roots {}: {error}", path.display()))?;
    let roots: Vec<IpAddr> = records
        .values()
        .flat_map(RecordSet::records_without_rrsigs)
        .filter_map(|record| record.data.ip_addr())
        .collect();
    anyhow::ensure!(
        !roots.is_empty(),
        "roots file {} contains no A/AAAA address",
        path.display()
    );
    Ok(roots)
}
