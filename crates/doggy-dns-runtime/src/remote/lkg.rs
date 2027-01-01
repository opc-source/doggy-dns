//! One writer per instance. A pending revision supersedes failed older writes.
use anyhow::{Context, Result, ensure};
use doggy_dns_basic::Source;
use doggy_dns_basic::remote::{LKG_FILE_NAME, MAX_RUNTIME_BYTES, NacosConfig};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::fs::{DirBuilder, File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

pub(super) fn source_id(config: &NacosConfig) -> String {
    let mut hash = Sha256::new();
    for part in [
        Source::Nacos.as_str(),
        &config.namespace,
        &config.group,
        &config.data_id,
        &config.server_addr,
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hex_lower(hash.finalize().as_slice())
}

const RECORD_MARKER: &str = "---";
const MAX_HEADER_BYTES: u64 = 512;

fn malformed() -> anyhow::Error {
    anyhow::anyhow!("malformed LKG")
}

fn parse_field<'a>(line: Option<&'a str>, key: &str) -> Result<&'a str> {
    let line = line.ok_or_else(malformed)?;
    let (found, value) = line.split_once('=').ok_or_else(malformed)?;
    ensure!(found == key, "malformed LKG");
    Ok(value)
}

#[derive(Clone)]
pub(super) struct Store {
    root: PathBuf,
    id: String,
}

fn temp_path(dir: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        ".{LKG_FILE_NAME}.{}-{nanos}-{sequence}.tmp",
        std::process::id()
    ))
}

impl Store {
    pub(super) fn new(root: &Path, id: String) -> Self {
        Self {
            root: root.to_owned(),
            id,
        }
    }

    fn directory(&self) -> PathBuf {
        self.root.join(&self.id)
    }

    #[cfg(test)]
    pub(super) async fn read(&self) -> Result<String> {
        Ok(self.read_with_applied_at().await?.0)
    }

    pub(super) async fn read_with_applied_at(&self) -> Result<(String, u64)> {
        let path = self.directory().join(LKG_FILE_NAME);
        let link = tokio::fs::symlink_metadata(&path).await?;
        ensure!(link.is_file(), "unsafe LKG file");
        let max_record_bytes = MAX_RUNTIME_BYTES as u64 + MAX_HEADER_BYTES;
        ensure!(link.len() <= max_record_bytes, "oversized LKG record");
        let bytes = tokio::fs::read(&path).await?;
        ensure!(
            bytes.len() as u64 <= max_record_bytes,
            "oversized LKG record"
        );
        let text = std::str::from_utf8(&bytes).map_err(|_| malformed())?;
        let mut lines = text.splitn(6, '\n');
        let version: u32 = parse_field(lines.next(), "format_version")?
            .parse()
            .map_err(|_| malformed())?;
        let source_id = parse_field(lines.next(), "source_id")?;
        let applied_at: u64 = parse_field(lines.next(), "applied_at")?
            .parse()
            .map_err(|_| malformed())?;
        let content_hash = parse_field(lines.next(), "content_hash")?;
        ensure!(lines.next() == Some(RECORD_MARKER), "malformed LKG");
        let content = lines.next().ok_or_else(malformed)?;
        ensure!(content.len() <= MAX_RUNTIME_BYTES, "oversized LKG content");
        ensure!(version == 1, "unsupported LKG version");
        ensure!(source_id == self.id, "LKG source mismatch");
        ensure!(
            content_hash == hex_lower(Sha256::digest(content.as_bytes()).as_slice()),
            "corrupt LKG content"
        );
        Ok((content.to_owned(), applied_at))
    }

    async fn write(&self, pending: &Pending) -> Result<()> {
        let dir = self.directory();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .await?;
        let applied_at = pending.at.duration_since(UNIX_EPOCH)?.as_secs();
        let content_hash = hex_lower(Sha256::digest(pending.content.as_bytes()).as_slice());
        let header = format!(
            "format_version=1\nsource_id={}\napplied_at={applied_at}\ncontent_hash={content_hash}\n{RECORD_MARKER}\n",
            self.id
        );
        let temp = temp_path(&dir);
        let result = async {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)
                .await?;
            file.write_all(header.as_bytes()).await?;
            file.write_all(pending.content.as_bytes()).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&temp, dir.join(LKG_FILE_NAME))
                .await
                .context("replacing LKG")?;
            File::open(&dir).await?.sync_all().await?;
            File::open(&self.root).await?.sync_all().await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&temp).await;
        }
        result
    }
}

#[derive(Clone)]
struct Pending {
    revision: u64,
    at: SystemTime,
    content: Arc<str>,
}

pub(super) struct Writer {
    sender: watch::Sender<Option<Pending>>,
    pub(super) persisted: Arc<AtomicU64>,
}

impl Writer {
    pub(super) fn start(
        store: Store,
        on_failure: Option<super::PersistFailureRecorder>,
    ) -> (Self, JoinHandle<()>) {
        let (sender, mut rx) = watch::channel::<Option<Pending>>(None);
        let persisted = Arc::new(AtomicU64::new(0));
        let done = persisted.clone();
        let task = tokio::spawn(async move {
            let mut delay = 1;
            while rx.changed().await.is_ok() {
                loop {
                    let Some(pending) = rx.borrow_and_update().clone() else {
                        return;
                    };
                    match store.write(&pending).await {
                        Ok(()) => {
                            done.store(pending.revision, Ordering::Release);
                            delay = 1;
                            break;
                        }
                        Err(error) => {
                            if let Some(record) = &on_failure {
                                record(1);
                            }
                            tracing::warn!(%error, "failed to persist Nacos configuration");
                            tokio::select! {
                                changed = rx.changed() => {
                                    if changed.is_err() {
                                        return;
                                    }
                                    delay = 1;
                                }
                                _ = tokio::time::sleep(Duration::from_secs(delay)) => {
                                    delay = (delay * 2).min(60);
                                }
                            }
                        }
                    }
                }
            }
        });
        (Self { sender, persisted }, task)
    }

    pub(super) fn submit(&self, revision: u64, content: Arc<str>) {
        self.sender.send_replace(Some(Pending {
            revision,
            content,
            at: SystemTime::now(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doggy_dns_testutil::TempDir;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn lkg_identity_uses_exact_bootstrap_server_addr() {
        let mut config = NacosConfig {
            server_addr: "a:8848,b:8848".into(),
            namespace: "public".into(),
            group: "DNS".into(),
            data_id: "runtime".into(),
            cache_dir: "/var/lib/doggy-dns".into(),
            username: None,
            password: None,
        };
        let original = source_id(&config);
        for addr in [
            "b:8848,a:8848",
            "A:8848,b:8848",
            "a:8848, b:8848",
            "a:8848,b:8848,b:8848",
        ] {
            config.server_addr = addr.into();
            assert_ne!(source_id(&config), original, "{addr}");
        }
    }

    #[tokio::test]
    async fn no_age_limit_but_check_identity_integrity_version_and_symlinks() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("cache");
        let store = Store::new(&root, "source".into());
        let content = "password = '${SECRET}'";
        store
            .write(&Pending {
                revision: 1,
                at: UNIX_EPOCH,
                content: content.into(),
            })
            .await?;
        assert_eq!(store.read().await?, content);
        let file = root.join("source").join(LKG_FILE_NAME);
        let saved = fs::read_to_string(&file)?;
        for broken in [
            saved.replacen("source_id=source", "source_id=other", 1),
            saved.replacen("format_version=1", "format_version=2", 1),
            format!("{saved} "),
        ] {
            fs::write(&file, broken)?;
            assert!(store.read().await.is_err());
        }
        let target = tmp.path().join("copy");
        fs::rename(&file, &target)?;
        fs::write(&target, &saved)?;
        symlink(target, &file)?;
        assert!(store.read().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn read_preserves_the_stored_applied_timestamp() -> Result<()> {
        let tmp = TempDir::new()?;
        let store = Store::new(&tmp.path().join("cache"), "source".into());
        let applied_at = 1_700_000_000;
        store
            .write(&Pending {
                revision: 1,
                at: UNIX_EPOCH + Duration::from_secs(applied_at),
                content: "runtime".into(),
            })
            .await?;
        let (content, stored) = store.read_with_applied_at().await?;
        assert_eq!(content, "runtime");
        assert_eq!(stored, applied_at);
        Ok(())
    }

    #[tokio::test]
    async fn recovery_bounds_the_record_and_decoded_runtime_separately() -> Result<()> {
        let temp = TempDir::new()?;
        let store = Store::new(&temp.path().join("cache"), "id".into());
        let file = store.directory().join(LKG_FILE_NAME);
        let mut pending = Pending {
            revision: 1,
            at: UNIX_EPOCH,
            content: "x".repeat(MAX_RUNTIME_BYTES + 1).into(),
        };
        store.write(&pending).await?;
        assert_eq!(
            store
                .read()
                .await
                .expect_err("oversized content")
                .to_string(),
            "oversized LKG content"
        );
        pending.content = "valid".into();
        store.write(&pending).await?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(file)?
            .set_len(64 * 1024 * 1024)?;
        assert_eq!(
            store
                .read()
                .await
                .expect_err("oversized record")
                .to_string(),
            "oversized LKG record"
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_write_cannot_overwrite_a_newer_revision_on_shutdown() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("cache");
        let store = Store::new(&root, "id".into());
        fs::write(&root, "not a directory")?;
        let (writer, task) = Writer::start(store.clone(), None);
        writer.submit(1, "old".into());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(writer.persisted.load(Ordering::Acquire), 0);
        fs::remove_file(&root)?;
        writer.submit(2, "new".into());
        drop(writer);
        tokio::time::timeout(Duration::from_secs(3), task).await??;
        assert_eq!(store.read().await?, "new");
        Ok(())
    }

    #[tokio::test]
    async fn failed_write_calls_the_failure_recorder() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().join("cache");
        let store = Store::new(&root, "id".into());
        fs::write(&root, "not a directory")?;
        let failures = Arc::new(AtomicU64::new(0));
        let recorded = failures.clone();
        let (writer, task) = Writer::start(
            store.clone(),
            Some(Arc::new(move |delta| {
                recorded.fetch_add(delta, Ordering::Relaxed);
            })),
        );
        writer.submit(1, "old".into());
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(writer);
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        assert!(
            failures.load(Ordering::Relaxed) >= 1,
            "each failed persist must reach the recorder"
        );
        Ok(())
    }
}
