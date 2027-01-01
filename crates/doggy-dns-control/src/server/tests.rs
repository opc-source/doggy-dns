use super::*;

struct Unserializable;

impl Serialize for Unserializable {
    fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        Err(<S::Error as serde::ser::Error>::custom("cannot serialize"))
    }
}

#[test]
fn json_text_maps_serialization_failure_to_internal_error() {
    let error = match json_text(&Unserializable) {
        Ok(_) => panic!("an unserializable body must fail"),
        Err(error) => error,
    };
    assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    assert!(
        error.message.contains("tool response is not serializable"),
        "{error:?}"
    );
    assert!(error.message.contains("cannot serialize"), "{error:?}");
}

#[tokio::test]
async fn override_task_times_out_with_a_clear_error() {
    let (_sender, receiver) = std::sync::mpsc::channel::<()>();
    let started = tokio::time::Instant::now();
    let error =
        run_override_task_with_timeout("ACL policy", Duration::from_millis(20), move |_cancel| {
            let _ = receiver.recv_timeout(Duration::from_millis(200));
            Ok::<(), crate::admin::AdminError>(())
        })
        .await
        .expect_err("a blocked override must time out");
    assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    assert!(
        error.message.contains("ACL policy") && error.message.contains("timed out"),
        "{error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(180),
        "timeout must return before the blocked task finishes"
    );
}

#[tokio::test]
async fn override_task_maps_admin_errors() {
    let error = run_override_task_with_timeout("RRL policy", Duration::from_secs(1), |_cancel| {
        Err::<(), crate::admin::AdminError>(crate::admin::AdminError::Invalid(
            "bad policy".to_string(),
        ))
    })
    .await
    .expect_err("invalid admin result must fail");
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(error.message.contains("bad policy"), "{error:?}");
}

#[tokio::test]
async fn override_task_timeout_does_not_report_an_in_flight_apply_as_cancelled() {
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let error =
        run_override_task_with_timeout("ACL policy", Duration::from_millis(200), move |cancel| {
            let _ = started_tx.send(());
            assert!(cancel.begin_apply(), "the task began applying");
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Ok::<(), crate::admin::AdminError>(())
        })
        .await
        .expect_err("a blocked override must time out");
    assert!(started_rx.recv_timeout(Duration::from_secs(1)).is_ok());
    assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    assert!(
        error.message.contains("timed out while being applied"),
        "{error:?}"
    );
    let _ = release_tx.send(());
}

#[test]
fn override_cancel_races_begin_apply_and_cancel() {
    let cancelled = OverrideCancel::new();
    assert!(!cancelled.cancel(), "nothing was applying");
    assert!(cancelled.is_cancelled());
    assert!(!cancelled.begin_apply(), "a cancelled task must not apply");

    let applying = OverrideCancel::new();
    assert!(!applying.is_cancelled());
    assert!(applying.begin_apply());
    assert!(
        applying.cancel(),
        "a task already applying may still complete"
    );
    assert!(!applying.is_cancelled());
    assert!(applying.begin_apply(), "an applying task keeps its slot");
}
