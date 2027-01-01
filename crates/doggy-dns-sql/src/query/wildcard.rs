//! Wildcard synthesis shared by exact-name misses and CNAME chases.

use super::{
    AnswerChoice, SqlSourceConfig, ZoneStore, answer_choice, cname_target_of, is_weighted_type,
    minimal_any_record,
};
use crate::zone::ZoneRow;
use anyhow::{Context, Result};
use doggy_dns_basic::AnyPolicy;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use std::sync::Arc;

/// The records a wildcard synthesizes at a qname: every owner is the qname, not
/// the `*` label, and `cname_target` is set when the synthesized RRset is a
/// CNAME so the caller can chase it. `None` means no wildcard matched, so the
/// name is NXDOMAIN; empty `answers` mean the wildcard exists without the
/// queried type, which is NODATA — the name was syntactically answered, so it is
/// not "not found".
pub(super) struct WildcardMatch {
    pub(super) answers: Vec<Record>,
    pub(super) weights: Option<Arc<[u32]>>,
    pub(super) cname_target: Option<LowerName>,
}

/// Synthesizes the wildcard answer for `qname`, shared by the exact-name-absent
/// path and a CNAME chase whose target has no `names` row of its own (RFC 4592:
/// the wildcard applies wherever the name does not exist).
pub(super) async fn wildcard_synthesis<S: ZoneStore>(
    config: &SqlSourceConfig,
    store: &mut S,
    zone: &ZoneRow,
    qname: &LowerName,
    qtype: RecordType,
) -> Result<Option<WildcardMatch>> {
    // The qname does not exist, so the search starts at its parent and walks up
    // to the closest encloser. The apex is the encloser of last resort even when
    // it has no `names` row of its own (a zone's apex always exists).
    let encloser = store
        .closest_existing_encloser(qname, &zone.origin_lower)
        .await?;
    if encloser.num_labels() == 0 {
        return Ok(None);
    }
    let wildcard = wildcard_name(&encloser)?;
    if !store.names_has(&wildcard).await? {
        return Ok(None);
    }
    if qtype == RecordType::ANY {
        if config.any == AnyPolicy::Minimal {
            // Same CNAME carve-out as the exact-name path: the wildcard's CNAME
            // is synthesized at the qname instead of the HINFO, and not chased
            // (the full-`ANY` answer never chases either).
            let answers = match store.rrset(&wildcard, qname, RecordType::CNAME).await? {
                Some(cname) => cname.into_vec(),
                None => vec![minimal_any_record(qname)],
            };
            return Ok(Some(WildcardMatch {
                answers,
                weights: None,
                cname_target: None,
            }));
        }
        let answers = store.all_rrsets(&wildcard, qname).await?;
        return Ok(Some(WildcardMatch {
            answers,
            weights: None,
            cname_target: None,
        }));
    }
    // A wildcard node holding a CNAME cannot hold anything else, so the CNAME is
    // synthesized for every qtype but CNAME itself (which answers the link alone).
    if qtype != RecordType::CNAME
        && let Some(answers) = store.rrset(&wildcard, qname, RecordType::CNAME).await?
    {
        // The CNAME read carries no weights, so validate the stored owner's
        // switch here: a corrupt `names.weighted` must still fail closed for
        // the address query that will follow the chain.
        if is_weighted_type(qtype) {
            store.check_weighted_switch(&wildcard).await?;
        }
        let target = cname_target_of(answers.as_slice())?;
        return Ok(Some(WildcardMatch {
            answers: answers.into_vec(),
            weights: None,
            cname_target: Some(target),
        }));
    }
    if let Some(answers) = store.rrset(&wildcard, qname, qtype).await? {
        // `rrset` stamps the owner, so the records already carry the qname; the
        // `*` label itself never reaches the wire.
        return Ok(Some(match answer_choice(qtype, answers) {
            AnswerChoice::Plain(records) => WildcardMatch {
                answers: records.into_vec(),
                weights: None,
                cname_target: None,
            },
            AnswerChoice::Weighted(records) => {
                let (answers, weights) = records.into_vec_and_weights();
                WildcardMatch {
                    answers,
                    weights: Some(weights),
                    cname_target: None,
                }
            }
            AnswerChoice::Empty => WildcardMatch {
                answers: Vec::new(),
                weights: None,
                cname_target: None,
            },
        }));
    }
    if is_weighted_type(qtype) {
        store.check_weighted_switch(&wildcard).await?;
    }
    Ok(Some(WildcardMatch {
        answers: Vec::new(),
        weights: None,
        cname_target: None,
    }))
}

fn wildcard_name(encloser: &LowerName) -> Result<LowerName> {
    // Build the label structurally: formatting the name and re-parsing it can
    // fail for a label the display has to escape (`$`, a space, a backslash),
    // and a stored zone may hold one. An over-long name is an error here, not a
    // panic in the DNS worker.
    Name::from(encloser.clone())
        .prepend_label("*")
        .map(LowerName::from)
        .with_context(|| format!("wildcard name for {encloser}"))
}
