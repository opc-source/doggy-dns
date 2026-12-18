//! Load and validate doggy-dns configuration from a TOML file.

use crate::DoggyDnsConfig;

use std::path::PathBuf;

/// One read of a local file. Keep its original path (including symlinks)
/// so an atomic file replacement is visible on the next SIGHUP.
/// Neither the unexpanded TOML nor the parsed credentials belong in Debug.
pub struct LoadedConfig {
    pub path: PathBuf,
    pub config: DoggyDnsConfig,
    pub raw: String,
}

pub fn load_config(path: impl Into<PathBuf>) -> anyhow::Result<LoadedConfig> {
    let path = path.into();
    let raw = std::fs::read_to_string(&path)?;
    let config = parse_config(&raw)?;
    Ok(LoadedConfig { path, config, raw })
}

/// Parse, expand `${ENV_VAR}` references, and validate TOML content.
fn parse_config(content: &str) -> anyhow::Result<DoggyDnsConfig> {
    let mut document: toml::Value = toml::from_str(content)?;
    crate::env::expand_env_in_value(&mut document, &|name| std::env::var(name).ok())?;
    let config: DoggyDnsConfig = document.try_into()?;
    crate::validate::validate_config(&config)?;
    Ok(config)
}
