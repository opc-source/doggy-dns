use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// File inside each source-specific configuration cache directory.
pub const LKG_FILE_NAME: &str = "last-known-good.toml";
pub const MAX_RUNTIME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Local,
    Nacos,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Nacos => "nacos",
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
    #[serde(default)]
    pub source: Source,
    pub nacos: Option<NacosConfig>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NacosConfig {
    pub server_addr: String,
    pub namespace: String,
    pub group: String,
    pub data_id: String,
    pub cache_dir: PathBuf,
}

impl SourceConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        match (self.source, &self.nacos) {
            (Source::Local, None) => Ok(()),
            (Source::Local, Some(_)) => anyhow::bail!("config.nacos requires source = 'nacos'"),
            (Source::Nacos, None) => anyhow::bail!("config.nacos is required"),
            (Source::Nacos, Some(n)) => {
                for (field, value) in [
                    ("server_addr", &n.server_addr),
                    ("namespace", &n.namespace),
                    ("group", &n.group),
                    ("data_id", &n.data_id),
                ] {
                    anyhow::ensure!(
                        !value.trim().is_empty() && !value.contains(char::is_control),
                        "invalid config.nacos.{field}"
                    );
                    // The SDK joins these identifiers into one on-disk filename.
                    if field != "server_addr" {
                        anyhow::ensure!(
                            !value.contains(['/', '\\']) && !value.contains("+_+"),
                            "unsafe Nacos cache key in config.nacos.{field}"
                        );
                    }
                }
                anyhow::ensure!(
                    n.cache_dir.is_absolute(),
                    "config.nacos.cache_dir must be absolute"
                );
                Ok(())
            }
        }
    }
}
