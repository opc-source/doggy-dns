use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub listen_addr: String,
    pub port: u16,
    #[serde(default = "default_tcp_timeout")]
    pub tcp_timeout: u64,
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout: u64,
    #[serde(default = "default_worker_threads")]
    pub worker_threads: usize,
    /// Number of UDP sockets to bind so the kernel load-balances incoming
    /// datagrams across them. Defaults to 1 (single receive path). Every
    /// socket, and the TCP listener too, is bound with `SO_REUSEPORT` on
    /// Linux, which is also what lets a restart overlap its predecessor; the
    /// count only decides how many receive paths there are. Above 1 is
    /// Linux-only, since no other platform can share one address.
    #[serde(default = "default_reuseport_listen_num")]
    pub reuseport_listen_num: u16,
    /// Pin each tokio worker thread to a specific CPU core. When set, the
    /// vector length should equal `worker_threads`; element `[i]` is the core
    /// ID assigned to worker `i`. Improves cache locality and reduces
    /// cross-core migration overhead.
    pub cpu_affinity: Option<Vec<usize>>,
    pub tls: Option<TlsConfig>,
    pub https: Option<HttpsConfig>,
}

impl ServerConfig {
    /// UDP, TCP and XDP must agree on a single DNS port before startup.
    pub fn validate_port(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.port != 0, "server.port must be greater than 0");
        Ok(())
    }
}

fn default_tcp_timeout() -> u64 {
    10
}

fn default_shutdown_timeout() -> u64 {
    5
}

fn default_worker_threads() -> usize {
    1
}

fn default_rotate_answers() -> bool {
    true
}

fn default_reuseport_listen_num() -> u16 {
    1
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tls_port")]
    pub port: u16,
    pub cert_path: String,
    pub key_path: String,
}

fn default_tls_port() -> u16 {
    853
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_https_port")]
    pub port: u16,
    pub cert_path: String,
    pub key_path: String,
}

fn default_https_port() -> u16 {
    443
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResponseConfig {
    /// Rotate the trailing `A`/`AAAA` answer records so DNS clients spread
    /// across instances. Off means answers keep the order the authority
    /// produced them in.
    #[serde(default = "default_rotate_answers")]
    pub rotate_answers: bool,
}

impl Default for ResponseConfig {
    fn default() -> Self {
        Self {
            rotate_answers: default_rotate_answers(),
        }
    }
}
