use anyhow::Result;
use std::future::Future;
use std::sync::Arc;
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;

/// Where a recursion future runs. `Shared` is the DNS worker runtime;
/// `Dedicated` is the plugin's own pool. One `Recursor` instance is only ever
/// driven through one of these handles: connections and background tasks
/// follow the ambient runtime at call time.
pub enum RecursionExecutor {
    Shared(Handle),
    Dedicated(Arc<RecursionPool>),
}

impl RecursionExecutor {
    fn handle(&self) -> &Handle {
        match self {
            Self::Shared(handle) => handle,
            Self::Dedicated(pool) => pool.handle(),
        }
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle().spawn(future)
    }
}

/// A dedicated recursion runtime. Dropping it must not panic inside an async
/// context, so the runtime is consumed through `shutdown_background`.
pub struct RecursionPool {
    runtime: Option<Runtime>,
    handle: Handle,
    worker_threads: usize,
}

impl RecursionPool {
    pub fn new(worker_threads: usize) -> Result<Arc<Self>> {
        anyhow::ensure!(
            worker_threads > 0,
            "recursion pool needs at least one worker"
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads)
            .thread_name("doggy-dns-recursive")
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();
        Ok(Arc::new(Self {
            runtime: Some(runtime),
            handle,
            worker_threads,
        }))
    }

    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    pub fn worker_threads(&self) -> usize {
        self.worker_threads
    }
}

impl Drop for RecursionPool {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
