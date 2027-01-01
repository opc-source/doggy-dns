//! Shared Nacos SDK client setup.

use crate::bounded::{CallFailure, bounded_call};
use nacos_sdk::api::props::ClientProps;
use std::future::Future;
use std::time::Duration;

/// How long constructing an SDK client may take before startup or subscription
/// setup fails. The SDK retries a dead server in the background; construction
/// itself must not hold a caller indefinitely.
pub(crate) const NACOS_CLIENT_BUILD_TIMEOUT: Duration = Duration::from_secs(10);

/// The common connection properties and whether HTTP login auth is enabled.
pub(crate) fn client_props(
    server_addr: &str,
    namespace: &str,
    auth: Option<(&str, &str)>,
) -> (ClientProps, bool) {
    let props = ClientProps::new()
        .server_addr(server_addr)
        .namespace(namespace)
        .app_name(doggy_dns_plugin::APP_NAME);
    let props = match auth {
        Some((username, password)) => props.auth_username(username).auth_password(password),
        None => props,
    };
    (props, auth.is_some())
}

pub(crate) async fn build_with_timeout<T, E, F>(
    bound: Duration,
    what: &str,
    build: F,
) -> anyhow::Result<T>
where
    F: Future<Output = Result<T, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    match bounded_call(bound, build).await {
        Ok(value) => Ok(value),
        Err(CallFailure::Timeout) => {
            anyhow::bail!("{what} timed out after {}s", bound.as_secs_f64())
        }
        Err(CallFailure::Sdk(error)) => Err(anyhow::Error::new(error).context(what.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::task::{Context, Poll};

    struct Pending;

    impl Future for Pending {
        type Output = Result<(), std::io::Error>;

        fn poll(self: std::pin::Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn a_pending_build_times_out() {
        let mut pending = pin!(Pending);
        let result =
            build_with_timeout(Duration::from_millis(10), "client build", &mut pending).await;
        let error = result.expect_err("pending build must time out");
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    #[tokio::test]
    async fn an_sdk_error_names_the_failed_build_and_keeps_its_source() {
        let result = build_with_timeout(Duration::from_secs(1), "client build", async {
            Err::<(), _>(std::io::Error::other("bad props"))
        })
        .await;
        let error = result.expect_err("sdk error must propagate");
        assert!(error.to_string().contains("client build"), "{error}");
        assert!(format!("{error:#}").contains("bad props"), "{error:#}");
    }
}
