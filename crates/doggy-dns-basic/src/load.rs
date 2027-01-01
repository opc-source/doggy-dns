//! Local files contain either a complete configuration or a fixed Nacos bootstrap.
use crate::validate::CompiledRuntime;
use crate::{DoggyDnsConfig, NacosConfig};
use anyhow::{Result, ensure};
use std::path::PathBuf;

/// Keep the original path, including symlinks, across atomic replacements.
/// Neither the unexpanded TOML nor parsed credentials belong in Debug.
pub struct LoadedConfig {
    pub path: PathBuf,
    pub config: DoggyDnsConfig,
    pub raw: String,
    /// Policies compiled while validating [`Self::config`].
    pub runtime: CompiledRuntime,
}

pub struct Bootstrap {
    path: PathBuf,
    document: toml::Table,
    pub nacos: NacosConfig,
    config: DoggyDnsConfig,
}

pub enum StartupFile {
    Local(Box<LoadedConfig>),
    Nacos(Box<Bootstrap>),
}

/// A local process found a Nacos bootstrap on reload, which is a source change
/// that requires a restart rather than a candidate validation error.
#[derive(Debug, Clone, Copy)]
pub struct SourceChangeRequiresRestart;

impl std::fmt::Display for SourceChangeRequiresRestart {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("changing configuration source requires restart")
    }
}

impl std::error::Error for SourceChangeRequiresRestart {}

pub fn read_startup(path: impl Into<PathBuf>) -> Result<StartupFile> {
    let path = path.into();
    let raw = std::fs::read_to_string(&path)?;
    let document: toml::Table = toml::from_str(&raw)?;
    let config = expand(document.clone())?;
    crate::validate::validate_bootstrap(&config)?;
    if let Some(nacos) = config.delivery.nacos.clone() {
        for key in document.keys() {
            ensure!(
                matches!(
                    key.as_str(),
                    "config" | "server" | "control" | "observability" | "xdp"
                ),
                "runtime field {key} is forbidden in a Nacos bootstrap"
            );
        }
        return Ok(StartupFile::Nacos(Box::new(Bootstrap {
            path,
            document,
            nacos,
            config,
        })));
    }
    let runtime = crate::validate::validate_runtime(&config)?;
    Ok(StartupFile::Local(Box::new(LoadedConfig {
        path,
        config,
        raw,
        runtime,
    })))
}

pub fn load_config(path: impl Into<PathBuf>) -> Result<LoadedConfig> {
    match read_startup(path)? {
        StartupFile::Local(loaded) => Ok(*loaded),
        StartupFile::Nacos(_) => Err(anyhow::Error::new(SourceChangeRequiresRestart)),
    }
}

impl Bootstrap {
    /// The validated local bootstrap settings, available before the runtime
    /// document is fetched from Nacos.
    pub fn base_config(&self) -> &DoggyDnsConfig {
        &self.config
    }

    pub fn compose(&self, runtime: &str) -> Result<LoadedConfig> {
        let mut document = self.document.clone();
        let runtime: toml::Table = toml::from_str(runtime)?;
        for (key, value) in runtime {
            ensure!(
                matches!(
                    key.as_str(),
                    "response" | "middleware" | "acl" | "rrl" | "views" | "plugins"
                ),
                "forbidden field in Nacos runtime document"
            );
            document.insert(key, value);
        }
        let raw = toml::to_string(&document)?;
        let config = expand(document)?;
        let runtime = crate::validate::validate_runtime(&config)?;
        Ok(LoadedConfig {
            path: self.path.clone(),
            config,
            raw,
            runtime,
        })
    }
}

fn expand(document: toml::Table) -> Result<DoggyDnsConfig> {
    let mut value = toml::Value::Table(document);
    crate::env::expand_env_in_value(&mut value, &|name| std::env::var(name).ok())?;
    Ok(value.try_into()?)
}
