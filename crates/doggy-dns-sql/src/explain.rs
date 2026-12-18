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
        AuthorityResponse::External(_) => (None, Some("lookup_error")),
    }
}
