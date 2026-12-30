#![cfg(feature = "nacos")]
#![allow(clippy::disallowed_methods)]

//! End-to-end tests for the live Nacos path: `NacosServiceWatcher` -> the Nacos
//! client's naming cache -> `NacosAuthority` -> DNS answer.
//!
//! Every case needs a running Nacos server, so they are `#[ignore]`d and never
//! join `cargo test --workspace`. CI runs them in `.github/workflows/nacos-ci.yml`.
//!
//! Locally (Podman; the image comes from `scripts/e2e-images.env`, override it
//! there when Docker Hub is not reachable):
//!
//! ```text
//! set -a; . scripts/e2e-images.env; set +a
//! podman run -d --name doggy-nacos \
//!   -e MODE=standalone -e NACOS_AUTH_ENABLE=false \
//!   -e JVM_XMS=512m -e JVM_XMX=512m \
//!   -p 8848:8848 -p 9848:9848 "$NACOS_IMAGE"
//! cargo test --test nacos_e2e_test -- --ignored --nocapture
//! ```
//!
//! `DOGGY_NACOS_ADDR` overrides the server address (default `127.0.0.1:8848`).
//!
//! Instances are registered with the Nacos SDK over gRPC and stay owned by this
//! test process: ephemeral instances disappear once the client connection is
//! dropped, so the `NacosClient` handle must outlive the queries below.

use doggy_dns_nacos::watcher::{NACOS_FAILURE_THRESHOLD, NACOS_LOOKUP_TIMEOUT};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};
use nacos_sdk::api::naming::{NamingService, NamingServiceBuilder, ServiceInstance};
use nacos_sdk::api::props::ClientProps;
use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

const CONFIG_PATH: &str = "config/doggy-dns-nacos-e2e.toml";
const ZONE: &str = "nacos.e2e.test";
const GROUP: &str = "DEFAULT_GROUP";
const NAMESPACE: &str = "public";
const RECORD_TTL: u32 = 6;

/// Nacos answers and pushes are network round trips; the first subscribe after
/// a cold server start can take a few seconds, so wait generously rather than
/// turning CI jitter into a failure.
const DEADLINE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(300);

/// Longer than the watcher's three-second Nacos bound: a SERVFAIL for an
/// unreachable backend arrives just after that bound, so the client must not
/// give up at the same instant.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// How fast a query the backoff window refuses must answer. An unsubscribed name
/// is refused without reading the client cache or waiting on the registry, so
/// anything near [`NACOS_LOOKUP_TIMEOUT`] means it waited on the registry
/// instead; the slack is scheduling jitter, not waiting.
const REFUSAL_BOUND: Duration = Duration::from_millis(1_500);

fn nacos_addr() -> String {
    std::env::var("DOGGY_NACOS_ADDR").unwrap_or_else(|_| "127.0.0.1:8848".to_string())
}

/// A local address pair that forwards to the Nacos server and can be taken
/// down without stopping the shared server.
///
/// The SDK scopes its on-disk naming cache by the configured server address, so
/// "same configuration, registry unreachable" needs the address to stay put
/// while the registry stops answering. Stopping the forwarder closes its
/// listeners and established streams; the configured address then refuses
/// connections exactly as an outage would.
struct Forwarder {
    addr: String,
    tasks: Vec<JoinHandle<()>>,
    connections: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
}

impl Forwarder {
    /// Forward the Nacos HTTP port and its gRPC port (`+1000`, the one the SDK
    /// dials) from a fresh local port pair.
    async fn start(target: SocketAddr) -> Self {
        let grpc_target = SocketAddr::new(
            target.ip(),
            target
                .port()
                .checked_add(1000)
                .expect("nacos address with room for the gRPC port"),
        );
        loop {
            let http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind forwarder HTTP listener");
            let port = http.local_addr().expect("forwarder address").port();
            if port > u16::MAX - 1000 {
                continue;
            }
            let Ok(grpc) = TcpListener::bind((Ipv4Addr::LOCALHOST, port + 1000)).await else {
                continue;
            };
            let connections = Arc::new(std::sync::Mutex::new(Vec::new()));
            return Self {
                addr: format!("127.0.0.1:{port}"),
                tasks: vec![
                    spawn_forward(http, target, Arc::clone(&connections)),
                    spawn_forward(grpc, grpc_target, Arc::clone(&connections)),
                ],
                connections,
            };
        }
    }

    /// Close both listeners and established streams, and wait for every task to
    /// end, so the configured address is refused before the next query. `Drop`
    /// only aborts; it cannot await.
    async fn stop(mut self) {
        let tasks = std::mem::take(&mut self.tasks);
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        // Accept loops are joined before this snapshot, so none can add another
        // connection after it. Aborting the copy tasks drops the established gRPC
        // stream as well as refusing new ones.
        let connections = std::mem::take(&mut *self.connections.lock().expect("forwarder locks"));
        for task in &connections {
            task.abort();
        }
        for task in connections {
            let _ = task.await;
        }
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        if let Ok(connections) = self.connections.lock() {
            for task in connections.iter() {
                task.abort();
            }
        }
    }
}

/// A local endpoint that accepts both Nacos ports but never speaks either protocol.
/// Holding accepted streams open reproduces the issue #36 black hole; accepting and
/// closing them would simulate connection failure instead.
struct Blackhole {
    addr: String,
    tasks: Vec<JoinHandle<()>>,
}

impl Blackhole {
    async fn start() -> Self {
        loop {
            let http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind black-hole HTTP listener");
            let port = http.local_addr().expect("black-hole address").port();
            if port > u16::MAX - 1000 {
                continue;
            }
            let Ok(grpc) = TcpListener::bind((Ipv4Addr::LOCALHOST, port + 1000)).await else {
                continue;
            };
            return Self {
                addr: format!("127.0.0.1:{port}"),
                tasks: vec![hold_open(http), hold_open(grpc)],
            };
        }
    }
}

impl Drop for Blackhole {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn hold_open(listener: TcpListener) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    })
}

fn spawn_forward(
    listener: TcpListener,
    target: SocketAddr,
    connections: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((mut inbound, _)) = listener.accept().await else {
                break;
            };
            let connections = Arc::clone(&connections);
            let task = tokio::spawn(async move {
                if let Ok(mut outbound) = TcpStream::connect(target).await {
                    let _ = copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
            connections.lock().expect("forwarder locks").push(task);
        }
    })
}

/// A Nacos naming client owned by the test; dropping it unregisters the
/// ephemeral instances registered through it.
struct NacosClient {
    naming: NamingService,
}

impl NacosClient {
    async fn connect() -> Self {
        let props = ClientProps::new()
            .server_addr(nacos_addr())
            .namespace(NAMESPACE)
            .app_name("doggy-dns-e2e");
        let naming = NamingServiceBuilder::new(props)
            .build()
            .await
            .expect("failed to build a Nacos naming client; is the server running?");
        Self { naming }
    }

    /// Register the full instance list of `service`.
    ///
    /// Nacos treats a batch registration as a replacement, so every call must
    /// carry all instances the service should have; they live only as long as
    /// this client's connection does (ephemeral).
    async fn register(&self, service: &str, instances: &[(&str, i32)]) {
        let instances = instances
            .iter()
            .map(|(ip, port)| test_instance(ip, *port))
            .collect();
        self.register_instances(service, instances).await;
    }

    async fn register_instances(&self, service: &str, instances: Vec<ServiceInstance>) {
        self.naming
            .batch_register_instance(service, Some(GROUP.to_string()), instances)
            .await
            .expect("failed to register instances with Nacos");
    }

    /// Remove one ephemeral instance; the last removal empties the service.
    async fn deregister(&self, service: &str, ip: &str, port: i32) {
        self.naming
            .deregister_instance(service, Some(GROUP.to_string()), test_instance(ip, port))
            .await
            .expect("failed to deregister an instance with Nacos");
    }

    /// The server's own list for `service`, with no client cache in the way.
    ///
    /// `subscribe = false` reads through to the server, so this says what the
    /// registry actually holds rather than what some client last remembered.
    async fn server_ips(&self, service: &str) -> HashSet<String> {
        self.naming
            .get_all_instances(service, Some(GROUP.to_string()), vec![], false)
            .await
            .unwrap_or_default()
            .iter()
            .map(|instance| instance.ip().to_owned())
            .collect()
    }

    /// Wait until the server's list for `service` is exactly `ips`.
    ///
    /// A registration is not queryable the instant the call returns; a case that
    /// asserts what a *later* process must read from the server has to wait for
    /// that state, or it measures the propagation instead of the behaviour.
    async fn await_server_has(&self, service: &str, ips: &[&str]) {
        let want: HashSet<String> = ips.iter().map(|ip| ip.to_string()).collect();
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            let seen = self.server_ips(service).await;
            if seen == want {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the server never served {service} as {want:?}; it says {seen:?}");
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

fn test_instance(ip: &str, port: i32) -> ServiceInstance {
    ServiceInstance {
        ip: ip.to_string(),
        port,
        healthy: true,
        enabled: true,
        ephemeral: true,
        ..Default::default()
    }
}

fn weighted_instance(ip: &str, port: i32, weight: f64, weighted: bool) -> ServiceInstance {
    let mut instance = test_instance(ip, port);
    instance.weight = weight;
    if weighted {
        instance
            .metadata
            .insert("dns.weighted".to_string(), "true".to_string());
    }
    instance
}

/// A `doggy-dns` process running the e2e configuration on `port`.
///
/// Instances are registered before this is constructed so a case never depends
/// on the first query's subscription racing the server's start-up.
struct DoggyDns {
    port: u16,
    child: Child,
}

impl DoggyDns {
    /// Copy the committed e2e configuration with its `port` line set to `port`.
    ///
    /// `${ENV_VAR}` expansion only reaches string values (see
    /// `crates/doggy-dns-basic/src/env.rs`), so the numeric port cannot come
    /// from the environment and is patched here instead.
    fn case_config(port: u16) -> PathBuf {
        let raw = std::fs::read_to_string(CONFIG_PATH).expect("failed to read the e2e config");
        let patched: Vec<String> = raw
            .lines()
            .map(|line| {
                if line.trim_start().starts_with("port = ") {
                    format!("port = {port}")
                } else {
                    line.to_string()
                }
            })
            .collect();

        let path =
            PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("nacos-e2e-{port}.toml"));
        std::fs::write(&path, patched.join("\n") + "\n").expect("failed to write the case config");
        path
    }

    async fn start(port: u16) -> Self {
        Self::start_with(port, &nacos_addr(), &Self::cache_dir(port)).await
    }

    async fn start_with_addr(port: u16, server_addr: &str) -> Self {
        Self::start_with(port, server_addr, &Self::cache_dir(port)).await
    }

    /// The Nacos client's naming cache directory for one case.
    ///
    /// `NACOS_CLIENT_CACHE_DIR` is read by the SDK (`env_first` is on by
    /// default), so pointing it under the test's temp dir keeps every case out of
    /// `~/nacos` — no run inherits another's cache, and a test cannot leave
    /// entries behind that change what a later start-up loads.
    fn cache_dir(port: u16) -> PathBuf {
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("nacos-cache-{port}"))
    }

    /// Start on `port` against `server_addr`, with the SDK's naming cache in
    /// `cache_dir`. Two processes sharing one `cache_dir` is how a case hands the
    /// first run's loaded cache to the second.
    async fn start_with(port: u16, server_addr: &str, cache_dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
            .arg(Self::case_config(port))
            .env("DOGGY_NACOS_ADDR", server_addr)
            .env("NACOS_CLIENT_CACHE_DIR", cache_dir)
            // Leave the output attached: `--nocapture` shows it in CI, and the
            // harness captures and replays it for a failing test.
            .kill_on_drop(true)
            .spawn()
            .expect("failed to spawn doggy-dns");

        // A rejected configuration exits immediately; fail here instead of
        // polling a dead listener until the deadline. Otherwise stop as soon as
        // the DNS port accepts TCP (or the short grace window ends).
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            if let Some(status) = child.try_wait().expect("failed to poll doggy-dns") {
                panic!("doggy-dns exited with {status} right after start-up");
            }
            if TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .is_ok()
                || tokio::time::Instant::now() >= deadline
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        Self { port, child }
    }

    /// Wait until the SDK has written `service`'s naming cache entry, carrying
    /// `ip`, to disk.
    ///
    /// The client persists a cache entry when a push or a refresh lands, not when a
    /// query reads it, and the save itself is a spawned task, so a case that needs
    /// the entry to survive the process has to watch the file's content: an earlier
    /// run's entry for the same service is already there, and a name that matches
    /// proves nothing about which addresses it holds.
    async fn await_cached_on_disk(cache_dir: &Path, service: &str, ip: &str) -> PathBuf {
        let root = cache_dir.join("naming");
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            if let Some(path) = Self::find_cache_entry(&root, service, ip) {
                return path;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the nacos client never wrote a disk cache entry for '{service}' with {ip}");
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Find a naming cache file for `service` whose content carries `ip`.
    ///
    /// The SDK nests entries under the server they were built for
    /// (`naming/<server>/<namespace>/<group>@@<service>` in 0.8.4; before that
    /// the server segment did not exist), so walk the tree instead of pinning
    /// one depth.
    fn find_cache_entry(root: &Path, service: &str, ip: &str) -> Option<PathBuf> {
        let suffix = format!("@@{service}");
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                if !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with(&suffix))
                {
                    continue;
                }
                if std::fs::read_to_string(&path).is_ok_and(|text| text.contains(ip)) {
                    return Some(path);
                }
            }
        }
        None
    }

    /// Send one A query, returning `None` while the server is not answering yet.
    async fn send(&self, qname: &str, rtype: RecordType) -> Option<Message> {
        let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("failed to bind the DNS client socket");
        socket
            .connect((Ipv4Addr::LOCALHOST, self.port))
            .await
            .ok()?;

        let query_name = Name::from_ascii(qname).expect("failed to build the query name");
        let mut message = Message::new(0xead0, MessageType::Query, OpCode::Query);
        message.add_query(Query::query(query_name, rtype));
        let bytes = message.to_vec().expect("failed to encode the DNS query");
        socket.send(&bytes).await.ok()?;

        let mut buffer = [0u8; 2048];
        let reply = tokio::time::timeout(REPLY_TIMEOUT, socket.recv(&mut buffer))
            .await
            .ok()?
            .ok()?;
        Message::from_vec(&buffer[..reply]).ok()
    }

    /// Poll until `predicate` accepts a response, and report what arrived.
    async fn poll_until(
        &self,
        qname: &str,
        rtype: RecordType,
        what: &str,
        predicate: impl Fn(&Message) -> bool,
    ) -> Message {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            if let Some(message) = self.send(qname, rtype).await
                && predicate(&message)
            {
                return message;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out after {DEADLINE:?} waiting for {what} on {qname}");
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Wait for exactly `want` answer records of `rtype`.
    async fn await_answers(&self, qname: &str, rtype: RecordType, want: usize) -> Message {
        self.poll_until(qname, rtype, &format!("{want} answers"), |message| {
            message.answers.len() == want && message.metadata.response_code == ResponseCode::NoError
        })
        .await
    }

    /// Wait for an A answer carrying exactly the addresses in `want`.
    async fn await_answer_ips(&self, qname: &str, want: &[&str]) -> Message {
        let want: HashSet<String> = want.iter().map(|ip| ip.to_string()).collect();
        self.poll_until(
            qname,
            RecordType::A,
            &format!("the answer {want:?}"),
            |message| {
                message.metadata.response_code == ResponseCode::NoError
                    && answer_ips(message) == want
            },
        )
        .await
    }

    /// Wait for a specific response code.
    async fn await_code(&self, qname: &str, rtype: RecordType, code: ResponseCode) -> Message {
        self.poll_until(
            qname,
            rtype,
            &format!("response code {code:?}"),
            |message| message.metadata.response_code == code,
        )
        .await
    }

    /// The first reply this process gives, and how long that query took.
    ///
    /// A query sent before the DNS port binds gets no reply: the socket is
    /// connected, so `recv` reports the refusal and `send` yields `None`. Those
    /// attempts are retried here and never measured, because the process never saw
    /// them.
    async fn await_first_reply(&self, qname: &str, rtype: RecordType) -> (Message, Duration) {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            let started = tokio::time::Instant::now();
            if let Some(message) = self.send(qname, rtype).await {
                return (message, started.elapsed());
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("no reply to {qname} within {DEADLINE:?}");
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

impl Drop for DoggyDns {
    fn drop(&mut self) {
        // `kill_on_drop` also covers the panic path; signalling here makes the
        // orderly shutdown explicit so a leaked process cannot hold the port.
        let _ = self.child.start_kill();
    }
}

/// `<service>.<zone>.` — group and namespace are client config, not labels.
fn service_qname(service: &str) -> String {
    format!("{service}.{ZONE}.")
}

fn answer_ips(message: &Message) -> HashSet<String> {
    message
        .answers
        .iter()
        .filter_map(|record| match &record.data {
            RData::A(address) => Some(address.0.to_string()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[ignore]
async fn e2e_boot_time_instances_resolve() {
    let nacos = NacosClient::connect().await;
    nacos
        .register("e2e-basic", &[("10.0.0.11", 8080), ("10.0.0.12", 8080)])
        .await;

    let server = DoggyDns::start(15411).await;
    let qname = service_qname("e2e-basic");
    let message = server.await_answers(&qname, RecordType::A, 2).await;

    assert_eq!(
        answer_ips(&message),
        HashSet::from(["10.0.0.11".to_string(), "10.0.0.12".to_string()]),
        "both instances registered before start-up must be served"
    );
    for record in &message.answers {
        assert_eq!(
            record.ttl, RECORD_TTL,
            "answers must carry the configured nacos plugin ttl"
        );
    }
}

#[tokio::test]
#[ignore]
async fn e2e_push_after_boot_adds_record() {
    let nacos = NacosClient::connect().await;
    nacos.register("e2e-push", &[("10.0.0.21", 8080)]).await;

    let server = DoggyDns::start(15412).await;
    let qname = service_qname("e2e-push");
    server.await_answers(&qname, RecordType::A, 1).await;

    // The point of running a real server: a change pushed over the subscription
    // must replace the cached instance list, not wait for a restart.
    nacos
        .register("e2e-push", &[("10.0.0.21", 8080), ("10.0.0.22", 8080)])
        .await;

    let message = server.await_answers(&qname, RecordType::A, 2).await;
    assert_eq!(
        answer_ips(&message),
        HashSet::from(["10.0.0.21".to_string(), "10.0.0.22".to_string()]),
        "the pushed instance must appear without a restart"
    );
}

#[tokio::test]
#[ignore]
async fn e2e_weighted_instance_metadata_returns_one_record_and_zero_weights_nodata() {
    let nacos = NacosClient::connect().await;
    nacos
        .register_instances(
            "e2e-weighted",
            vec![
                weighted_instance("10.0.0.71", 8080, 0.0, true),
                weighted_instance("10.0.0.72", 8080, 2.5, false),
            ],
        )
        .await;
    nacos
        .register_instances(
            "e2e-weighted-zero",
            vec![
                weighted_instance("10.0.0.73", 8080, 0.0, true),
                weighted_instance("10.0.0.74", 8080, 0.0, false),
            ],
        )
        .await;

    let server = DoggyDns::start(15425).await;
    let qname = service_qname("e2e-weighted");
    let message = server.await_answers(&qname, RecordType::A, 1).await;
    for _ in 0..20 {
        let reply = server.send(&qname, RecordType::A).await.expect("DNS reply");
        assert_eq!(
            answer_ips(&reply),
            HashSet::from(["10.0.0.72".to_string()]),
            "only the positive-weight instance may be selected"
        );
    }
    assert_eq!(
        answer_ips(&message),
        HashSet::from(["10.0.0.72".to_string()])
    );

    let zero = server
        .await_code(
            &service_qname("e2e-weighted-zero"),
            RecordType::A,
            ResponseCode::NoError,
        )
        .await;
    assert!(
        zero.answers.is_empty(),
        "an all-zero weighted family must answer NODATA"
    );
}

#[tokio::test]
#[ignore]
async fn e2e_unknown_service_in_zone_is_nxdomain() {
    let nacos = NacosClient::connect().await;
    nacos.register("e2e-known", &[("10.0.0.31", 8080)]).await;

    let server = DoggyDns::start(15413).await;
    // Prove the authority is answering before asserting the negative case.
    server
        .await_answers(&service_qname("e2e-known"), RecordType::A, 1)
        .await;

    let message = server
        .await_code(
            &service_qname("e2e-missing"),
            RecordType::A,
            ResponseCode::NXDomain,
        )
        .await;
    assert!(
        message.answers.is_empty(),
        "an in-zone miss must stay authoritative and never reach an upstream"
    );
}

#[tokio::test]
#[ignore]
async fn e2e_aaaa_for_ipv4_only_service_is_nodata() {
    let nacos = NacosClient::connect().await;
    nacos.register("e2e-v4only", &[("10.0.0.41", 8080)]).await;

    let server = DoggyDns::start(15414).await;
    let qname = service_qname("e2e-v4only");
    server.await_answers(&qname, RecordType::A, 1).await;

    // The service exists but has no IPv6 address: NOERROR with an empty answer.
    let message = server
        .await_code(&qname, RecordType::AAAA, ResponseCode::NoError)
        .await;
    assert!(
        message.answers.is_empty(),
        "an IPv4-only service must answer AAAA with NODATA"
    );
}

/// The built-in `service_pattern` rule subscribes bare application names only,
/// so a dotted registration is never pushed to this process and its name stays
/// an in-zone miss. Nacos accepts the dotted form (a Dubbo-style identifier),
/// which is exactly why the subscription list has to be narrowed.
#[tokio::test]
#[ignore]
async fn e2e_service_pattern_excludes_dotted_registration() {
    let nacos = NacosClient::connect().await;
    nacos.register("e2e-selected", &[("10.0.0.51", 8080)]).await;
    nacos.register("e2e.dotted", &[("10.0.0.52", 8080)]).await;

    let server = DoggyDns::start(15415).await;
    // The bare name proves the subscription path is live, so the dotted name's
    // answer below is the filter's doing rather than an empty cache or a
    // start-up race.
    server
        .await_answers(&service_qname("e2e-selected"), RecordType::A, 1)
        .await;

    let message = server
        .await_code(
            &service_qname("e2e.dotted"),
            RecordType::A,
            ResponseCode::NXDomain,
        )
        .await;
    assert!(
        message.answers.is_empty(),
        "a service the pattern rejected must not be subscribed, so it cannot be answered"
    );
}

/// Deleting the last instance must be observed. Reading the client's naming
/// cache per query is what makes this work: an empty push purges the entry (the
/// SDK runs with empty-push protection off), so the next query finds no
/// instance and answers `NXDOMAIN`.
#[tokio::test]
#[ignore]
async fn e2e_deregistered_last_instance_stops_resolving() {
    let nacos = NacosClient::connect().await;
    nacos.register("e2e-deleted", &[("10.0.0.61", 8080)]).await;

    let server = DoggyDns::start(15416).await;
    let qname = service_qname("e2e-deleted");
    server.await_answers(&qname, RecordType::A, 1).await;

    nacos.deregister("e2e-deleted", "10.0.0.61", 8080).await;

    server
        .await_code(&qname, RecordType::A, ResponseCode::NXDomain)
        .await;
}

/// An unreachable Nacos must answer SERVFAIL. The SDK retries a dead connection
/// in the background and leaves a request pending until it returns, so without
/// the watcher's bound this query would never answer at all; it must also not be
/// NXDOMAIN, which a client would negative-cache past the end of the outage.
#[tokio::test]
#[ignore]
async fn e2e_unreachable_nacos_answers_servfail() {
    // Nothing listens on port 1; the SDK dials the gRPC port (address + 1000).
    let server = DoggyDns::start_with_addr(15417, "127.0.0.1:1").await;

    let message = server
        .await_code(
            &service_qname("cold-outage"),
            RecordType::A,
            ResponseCode::ServFail,
        )
        .await;

    assert!(
        message.answers.is_empty(),
        "SERVFAIL must carry no answer records"
    );
}

/// An endpoint that accepts TCP but never answers must not hold startup before the
/// DNS port binds (issue #36). Once bound, the first lookup still has to answer
/// SERVFAIL within its own bound rather than hanging or claiming NXDOMAIN.
#[tokio::test]
#[ignore]
async fn e2e_nacos_black_hole_does_not_block_startup() {
    let blackhole = Blackhole::start().await;
    let server = DoggyDns::start_with_addr(15424, &blackhole.addr).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if TcpStream::connect((Ipv4Addr::LOCALHOST, server.port))
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the black-hole Nacos endpoint prevented the DNS port from binding"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let qname = service_qname("black-hole");
    let (message, _) = tokio::time::timeout(
        NACOS_LOOKUP_TIMEOUT + Duration::from_secs(1),
        server.await_first_reply(&qname, RecordType::A),
    )
    .await
    .expect("a lookup against the black hole must answer within its bound");
    assert_eq!(message.metadata.response_code, ResponseCode::ServFail);
    assert!(message.answers.is_empty());
}

/// A ledger entry does not imply that the SDK has cached a snapshot yet. An
/// unknown service is confirmed and subscribed successfully with no hosts, so it
/// leaves exactly that state without a deletion push manufacturing an empty
/// snapshot. If the registry then disappears, the subscribed read must preserve
/// the SDK's error instead of turning the cache miss into authoritative NXDOMAIN,
/// and those failures must open the backoff window for other names too.
#[tokio::test]
#[ignore]
async fn e2e_ledgered_cache_miss_preserves_error_and_opens_backoff() {
    let cache = DoggyDns::cache_dir(15423);
    let _ = std::fs::remove_dir_all(&cache);
    let target: SocketAddr = nacos_addr().parse().expect("nacos address");
    let forwarder = Forwarder::start(target).await;
    let addr = forwarder.addr.clone();
    let server = DoggyDns::start_with(15423, &addr, &cache).await;
    let qname = service_qname("e2e-ledgered-miss");

    server
        .await_code(&qname, RecordType::A, ResponseCode::NXDomain)
        .await;
    forwarder.stop().await;

    for _ in 0..NACOS_FAILURE_THRESHOLD {
        let message = server
            .await_code(&qname, RecordType::A, ResponseCode::ServFail)
            .await;
        assert!(message.answers.is_empty());
    }

    // The third ledgered failure must open the window for other names too. An
    // unledgered name then gets the short cache-only path, not a server-first
    // confirmation that can wait out the full lookup bound.
    let fresh = service_qname("e2e-ledgered-miss-fresh");
    let started = tokio::time::Instant::now();
    let message = server
        .await_code(&fresh, RecordType::A, ResponseCode::ServFail)
        .await;
    assert!(
        started.elapsed() < REFUSAL_BOUND,
        "the ledgered failures must open the backoff window for a fresh name; \
         the cache-only refusal took {:?}",
        started.elapsed()
    );
    assert!(message.answers.is_empty());
}

/// What the client's cache holds answers the process at boot, and the server's own
/// list takes it over as soon as the client refreshes.
///
/// `naming_load_cache_at_start(true)` makes the client load the previous run's
/// entries, and while no server reply has reached the process that cache is what
/// answers - the entry is served without waiting for a confirmation it cannot get
/// yet. The price is that one query may carry the previous run's address; what the
/// relaxation must never cost is staleness that lasts. A cache hit subscribes the
/// name, so the client's own refresh replaces the answer. Registered here by one
/// process and read back by the next: the disk entry carries the first address, the
/// server the second.
#[tokio::test]
#[ignore]
async fn e2e_boot_cache_is_served_then_converges_on_the_server() {
    let nacos = NacosClient::connect().await;
    nacos.register("e2e-stalehole", &[("10.9.9.3", 8080)]).await;

    let cache = DoggyDns::cache_dir(15418);
    let warm = DoggyDns::start_with(15418, &nacos_addr(), &cache).await;
    let qname = service_qname("e2e-stalehole");
    warm.await_answers(&qname, RecordType::A, 1).await;
    // Positive control, and the point the next process reads from: an entry
    // carrying the address the server held while this one was up. Waiting for that
    // content is what keeps an earlier run's entry from standing in for it.
    let entry = DoggyDns::await_cached_on_disk(&cache, "e2e-stalehole", "10.9.9.3").await;

    // The writer has to go first. A client still subscribed would take the push of
    // the new list and rewrite its own disk entry, leaving nothing stale to read.
    drop(warm);
    nacos.register("e2e-stalehole", &[("10.9.9.4", 8080)]).await;
    // The address below must be the server's, not this process's memory of the
    // registration call: a replacement is not queryable the instant it returns.
    nacos.await_server_has("e2e-stalehole", &["10.9.9.4"]).await;

    let server = DoggyDns::start_with(15419, &nacos_addr(), &cache).await;
    let (first, _) = server.await_first_reply(&qname, RecordType::A).await;

    // Which address arrives first is not pinned: the loaded entry answers unless
    // the client's first refresh landed before the query, and both are served
    // without a confirmation. What must hold is that the name answers at all.
    assert_eq!(
        first.metadata.response_code,
        ResponseCode::NoError,
        "a name with an entry loaded at {entry:?} must be answered at boot, not refused"
    );
    assert!(
        !first.answers.is_empty(),
        "a boot answer must carry an address, never an empty list read from the cache"
    );

    // The relaxation's bound: the process converges on the server's current list.
    server.await_answer_ips(&qname, &["10.9.9.4"]).await;
}

/// A start-up outage must still be answered from the client's cache.
///
/// One run registers the service and writes the client's cache; the next starts
/// with nothing listening at its configured address, and the name must answer
/// from the entry on disk. Since nacos-sdk's fail-fast naming subscribe change,
/// the initial subscribe fails fast while the connection is not ready and falls
/// back to the loaded entry, so the first query can answer without waiting for
/// readiness. The client's redo task restores the subscription after reconnect.
/// This case pins cache answers without the registry; it does not assert
/// first-query latency.
///
/// Attempts made before the DNS port binds get no reply at all and never reach the
/// watcher, so they cannot change the state the measured query is taken in. With
/// `emergency_start`, startup itself does not wait for registry readiness, whether the
/// address refuses connections or accepts TCP without answering.
#[tokio::test]
#[ignore]
async fn e2e_boot_outage_answers_from_the_client_cache() {
    let nacos = NacosClient::connect().await;
    nacos
        .register("e2e-bootcache", &[("10.9.9.21", 8080)])
        .await;

    // Start from an empty cache: the entry the outage answers from has to be the one
    // this case writes, not one an earlier run left behind.
    let cache = DoggyDns::cache_dir(15421);
    let _ = std::fs::remove_dir_all(&cache);
    // Both runs carry the same configured address: the SDK scopes the disk cache
    // by server, so an outage is that same cache with the registry gone, not the
    // same cache under a different address.
    let target: SocketAddr = nacos_addr().parse().expect("nacos address");
    let forwarder = Forwarder::start(target).await;
    let addr = forwarder.addr.clone();
    let warm = DoggyDns::start_with(15421, &addr, &cache).await;
    let qname = service_qname("e2e-bootcache");
    warm.await_answers(&qname, RecordType::A, 1).await;
    let entry = DoggyDns::await_cached_on_disk(&cache, "e2e-bootcache", "10.9.9.21").await;
    drop(warm);

    // Same address, listeners closed and joined: the gRPC port is refused along
    // with the HTTP one, so the entry loaded at `entry` is all the next process
    // has.
    forwarder.stop().await;
    let server = DoggyDns::start_with(15422, &addr, &cache).await;

    // Keep asking until the loaded entry answers; the SDK's fail-fast subscribe
    // should make that possible on the first query, but this is not a timing test.
    server
        .poll_until(
            &qname,
            RecordType::A,
            &format!("the answer from the entry loaded at {entry:?}"),
            |message| {
                message.metadata.response_code == ResponseCode::NoError
                    && answer_ips(message) == HashSet::from(["10.9.9.21".to_string()])
            },
        )
        .await;
}

/// Once the remote has failed enough to open the backoff window, a name the
/// client's cache does not hold is refused without waiting on anything.
///
/// The comparison is against the fastest of the three calls that opened the window,
/// not against [`NACOS_LOOKUP_TIMEOUT`]: a refused port is answered by the client in
/// well under that bound once the channel has failed, so an absolute timing claim
/// would hold even with no window at all. A refusal is local work - the watcher
/// sees no active subscription and gives up far short of a round trip, without
/// reading the client cache or arming the SDK's background retry - so it has to
/// beat even the fastest real dial.
#[tokio::test]
#[ignore]
async fn e2e_backoff_window_refuses_without_waiting() {
    // Nothing listens on port 1; every call dials the gRPC port (address + 1000)
    // and fails, which is what opens the window.
    let server = DoggyDns::start_with_addr(15420, "127.0.0.1:1").await;
    let qname = service_qname("e2e-backoff");

    let mut dials = Vec::new();
    for attempt in 1..=NACOS_FAILURE_THRESHOLD {
        let started = tokio::time::Instant::now();
        let message = server
            .await_code(&qname, RecordType::A, ResponseCode::ServFail)
            .await;
        dials.push(started.elapsed());
        assert!(
            message.answers.is_empty(),
            "failure {attempt} must answer SERVFAIL with no records"
        );
    }

    let started = tokio::time::Instant::now();
    let message = server
        .send(&qname, RecordType::A)
        .await
        .expect("no reply after the backoff window opened");
    let refused_in = started.elapsed();

    assert_eq!(
        message.metadata.response_code,
        ResponseCode::ServFail,
        "an unconfirmed name must stay SERVFAIL while the window is open"
    );
    let fastest_dial = *dials
        .iter()
        .min()
        .expect("the three threshold failures were measured");
    assert!(
        refused_in < REFUSAL_BOUND,
        "the window must answer without waiting on the registry: answered in {refused_in:?}, \
         whereas an unwindowed query waits up to the {NACOS_LOOKUP_TIMEOUT:?} bound"
    );
    assert!(
        refused_in * 2 < fastest_dial,
        "the refusal is local work: {refused_in:?} against the fastest of the three dials, \
         {fastest_dial:?} - they are too close, so this reply may have waited on the registry anyway"
    );
}
