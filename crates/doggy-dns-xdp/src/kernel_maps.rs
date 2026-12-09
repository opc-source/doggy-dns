//! Shared handles for the kernel maps the userspace loader writes.

use anyhow::{Context as _, Result};
use aya::Pod;
use aya::maps::lpm_trie::LpmTrie;
use aya::maps::{Map, MapData};

/// Take ownership of one map from the loaded ELF, naming it on failure.
pub(crate) fn take(ebpf: &mut aya::Ebpf, name: &str) -> Result<Map> {
    ebpf.take_map(name)
        .with_context(|| format!("{name} map not found in ELF"))
}

/// Remove every key from one LPM trie. `label` names the map in the error.
///
/// A policy close to the trie's cap costs one syscall per rule, but the ACL and
/// RRL rebuilds that use this are rare control-plane calls.
pub(crate) fn clear_lpm<K: Pod, V: Pod>(
    trie: &mut LpmTrie<MapData, K, V>,
    label: &str,
) -> Result<(), String> {
    let keys = trie
        .keys()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("list {label} keys: {error}"))?;
    for key in keys {
        trie.remove(&key)
            .map_err(|error| format!("remove {label} key: {error}"))?;
    }
    Ok(())
}
