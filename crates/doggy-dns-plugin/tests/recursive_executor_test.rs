#![allow(clippy::disallowed_methods)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::builtin::recursive::{PrimeState, RecursionExecutor, RecursionPool};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn dedicated_pool_runs_on_its_own_thread() {
    let pool = RecursionPool::new(2).expect("pool builds");
    let executor = RecursionExecutor::Dedicated(Arc::clone(&pool));
    let name = executor
        .spawn(async { std::thread::current().name().map(ToOwned::to_owned) })
        .await
        .expect("task joins");
    assert!(
        name.as_deref()
            .is_some_and(|name| name.starts_with("doggy-dns-recursive")),
        "unexpected worker name: {name:?}"
    );
}

#[tokio::test]
async fn shared_executor_runs_on_the_calling_runtime() {
    let executor = RecursionExecutor::Shared(tokio::runtime::Handle::current());
    let id = executor
        .spawn(async { std::thread::current().id() })
        .await
        .expect("task joins");
    assert_eq!(id, std::thread::current().id());
}

#[test]
fn dropping_a_pool_does_not_panic_from_an_async_context() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let pool = RecursionPool::new(1).expect("pool builds");
        drop(pool);
    });
}

#[tokio::test]
async fn a_parked_waiter_is_woken_by_a_generation_reset() {
    let state = Arc::new(PrimeState::default());
    // Seed a probed recursor so the post-reset assertions are real transitions.
    assert!(state.mark_success(state.generation()));
    assert!(state.primed(), "seed: the recursor starts probed");
    let seen = state.generation();

    let waiter_state = Arc::clone(&state);
    let waiter = tokio::spawn(async move { waiter_state.wait_for_generation_after(seen).await });
    // Let the spawned task reach `notified().await` before the reset lands, so
    // this covers the already-registered waiter.
    tokio::task::yield_now().await;

    state.reset_for_new_generation();

    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("a parked waiter wakes up after the generation reset")
        .expect("waiter task joins");
    assert_eq!(state.generation(), seen + 1, "one reset is one generation");
    assert!(!state.primed(), "a reset leaves the recursor unprobed");
    assert!(
        state.last_error().is_none(),
        "a reset clears the previous error"
    );
}

#[test]
fn a_stale_outcome_cannot_mark_a_new_generation() {
    let state = PrimeState::default();
    let probed = state.generation();
    state.reset_for_new_generation();

    assert!(!state.mark_success(probed), "a stale success is discarded");
    assert!(
        !state.mark_error(probed, String::from("stale")),
        "a stale error is discarded"
    );
    assert!(!state.primed());
    assert!(state.last_error().is_none());
}

#[tokio::test]
async fn a_reset_before_the_waiter_polls_is_not_lost() {
    let state = Arc::new(PrimeState::default());
    let seen = state.generation();

    let waiter = state.wait_for_generation_after(seen);
    state.reset_for_new_generation();

    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("a generation bump observed before the first poll is not lost");
}
