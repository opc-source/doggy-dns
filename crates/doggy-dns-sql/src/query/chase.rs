//! CNAME chain chasing for exact and wildcard answers.

use super::answer::{positive_answer, positive_weighted_answer};
use super::wildcard::{WildcardMatch, wildcard_synthesis};
use super::{
    AnswerChoice, SqlSourceConfig, ZoneStore, answer_choice, apex_soa, cname_target_of,
    is_weighted_type,
};
use crate::limits::{MAX_CNAME_LINKS, MAX_CNAME_RECORDS};
use crate::zone::ZoneRow;
use anyhow::Result;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Record, RecordType};
use tracing::warn;

/// Both exact and wildcard lookups supply the first link. Only targets inside
/// this zone and above delegation cuts can produce an authoritative negative.
pub(super) async fn chase_chain<S: ZoneStore>(
    config: &SqlSourceConfig,
    store: &mut S,
    zone: &ZoneRow,
    start: &LowerName,
    mut answers: Vec<Record>,
    mut current: LowerName,
    qtype: RecordType,
) -> Result<AuthorityResponse> {
    if answers.len() > MAX_CNAME_RECORDS {
        anyhow::bail!("CNAME chain from {start} exceeds {MAX_CNAME_RECORDS} records");
    }
    // The chain is bounded by MAX_CNAME_LINKS, so a small vector beats a set
    // allocation on every CNAME answer.
    let mut seen = Vec::with_capacity(4);
    seen.push(start.clone());
    let mut links = 1;
    let response_code = loop {
        if seen.iter().any(|seen| seen == &current) {
            warn!(zone = %zone.origin_lower, "CNAME loop while chasing {start}");
            anyhow::bail!("CNAME loop at {current}");
        }
        seen.push(current.clone());
        if !zone.origin_lower.zone_of(&current)
            || store.any_cut_between(&zone.origin_lower, &current).await?
        {
            return positive_answer(store, zone, answers).await;
        }
        let at_apex = current == zone.origin_lower;
        if at_apex && qtype == RecordType::SOA {
            append_chain_answers(&mut answers, vec![apex_soa(zone)])?;
            return positive_answer(store, zone, answers).await;
        }
        if at_apex || store.names_has(&current).await? {
            if let Some(records) = store.rrset(&current, &current, qtype).await? {
                match answer_choice(qtype, records) {
                    AnswerChoice::Plain(records) => {
                        append_chain_answers(&mut answers, records.into_vec())?;
                        return positive_answer(store, zone, answers).await;
                    }
                    AnswerChoice::Weighted(records) => {
                        let (weighted, weights) = records.into_vec_and_weights();
                        let start = answers.len();
                        append_chain_answers(&mut answers, weighted)?;
                        return positive_weighted_answer(store, zone, answers, start, weights)
                            .await;
                    }
                    // `load_records` already validated the stored owner's switch
                    // when it read the RRset, so an all-zero set ends the chain as
                    // NODATA without a second switch query or CNAME probe.
                    AnswerChoice::Empty => break ResponseCode::NoError,
                }
            }
            if is_weighted_type(qtype) {
                store.check_weighted_switch(&current).await?;
            }
            let Some(chain) = store.rrset(&current, &current, RecordType::CNAME).await? else {
                break ResponseCode::NoError;
            };
            current = cname_target_of(chain.as_slice())?;
            append_chain_answers(&mut answers, chain.into_vec())?;
        } else {
            let Some(WildcardMatch {
                answers: synthesized_answers,
                weights,
                cname_target,
            }) = wildcard_synthesis(config, store, zone, &current, qtype).await?
            else {
                break ResponseCode::NXDomain;
            };
            if synthesized_answers.is_empty() {
                break ResponseCode::NoError;
            }
            let start = answers.len();
            append_chain_answers(&mut answers, synthesized_answers)?;
            match (weights, cname_target) {
                (Some(weights), None) => {
                    return positive_weighted_answer(store, zone, answers, start, weights).await;
                }
                (_, Some(next)) => current = next,
                (None, None) => return positive_answer(store, zone, answers).await,
            }
        }
        links += 1;
        if links > MAX_CNAME_LINKS {
            warn!(zone = %zone.origin_lower, "CNAME chain from {start} exceeds {MAX_CNAME_LINKS} links");
            anyhow::bail!("CNAME chain exceeds {MAX_CNAME_LINKS} links");
        }
    };
    Ok(AuthorityResponse::ChainedNegative {
        response_code,
        answers: answers.into(),
        soa: store.negative_soa(config, zone),
    })
}

fn append_chain_answers(answers: &mut Vec<Record>, records: Vec<Record>) -> Result<()> {
    if answers.len().saturating_add(records.len()) > MAX_CNAME_RECORDS {
        anyhow::bail!("CNAME chain exceeds {MAX_CNAME_RECORDS} records");
    }
    answers.extend(records);
    Ok(())
}
