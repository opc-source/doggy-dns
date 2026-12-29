//! Classification shared by lazy and snapshot read-only explain probes.

use doggy_dns_plugin::explain::ResultExplain;
use doggy_dns_plugin::naming::response_status_name;
use doggy_dns_plugin::response::AuthorityResponse;

/// Map one SQL response to the explain result fields. An overlay negative is
/// not final (the chain skips it), so `result` stays `None` with a reason.
pub(crate) fn classify_response(
    response: &AuthorityResponse,
    authoritative: bool,
) -> (Option<ResultExplain>, Option<&'static str>) {
    match response {
        AuthorityResponse::Answer { .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: authoritative,
                ra: !authoritative,
            }),
            None,
        ),
        AuthorityResponse::Negative { response_code, .. } => {
            if !authoritative {
                return (None, Some("overlay_negative_skip"));
            }
            (
                Some(ResultExplain {
                    status: response_status_name(*response_code, false).into_owned(),
                    aa: true,
                    ra: false,
                }),
                None,
            )
        }
        AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            ..
        } => {
            if !authoritative {
                return (None, Some("overlay_negative_skip"));
            }
            (
                Some(ResultExplain {
                    status: response_status_name(*response_code, !answers.is_empty()).into_owned(),
                    aa: true,
                    ra: false,
                }),
                None,
            )
        }
        AuthorityResponse::Referral { .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: false,
                ra: false,
            }),
            None,
        ),
        AuthorityResponse::Overlay { .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: false,
                ra: true,
            }),
            None,
        ),
        AuthorityResponse::Weighted { overlay, .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: authoritative && !*overlay,
                ra: !authoritative || *overlay,
            }),
            None,
        ),
        AuthorityResponse::External(_) => (None, Some("lookup_error")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::Record;
    use std::sync::Arc;

    fn weighted(overlay: bool) -> AuthorityResponse {
        AuthorityResponse::Weighted {
            answers: Arc::<[Record]>::from([]),
            additionals: Arc::<[Record]>::from([]),
            start: 0,
            weights: Arc::<[u32]>::from([]),
            overlay,
        }
    }

    #[test]
    fn weighted_explain_matches_authoritative_and_overlay_classes() {
        let (result, reason) = classify_response(&weighted(false), true);
        assert_eq!(reason, None);
        let result = result.expect("authoritative weighted explain");
        assert_eq!(result.status, "NOERROR");
        assert!(result.aa);
        assert!(!result.ra);

        let (result, reason) = classify_response(&weighted(true), false);
        assert_eq!(reason, None);
        let result = result.expect("overlay weighted explain");
        assert_eq!(result.status, "NOERROR");
        assert!(!result.aa);
        assert!(result.ra);
    }
}
