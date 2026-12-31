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
