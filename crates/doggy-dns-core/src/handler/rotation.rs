//! Answer-record rotation for the trailing A/AAAA tail of a response.

use super::Records;
use hickory_proto::rr::{Record, RecordType};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Cycles the address records of a multi-record response, one step per rotated response.
///
/// A DNS client that takes the first record — which is what most resolvers and every
/// `getaddrinfo` caller effectively do — otherwise keeps landing on the same instance, because
/// the authority emits them in registration order.
/// Only the answer's trailing A/AAAA records rotate: records ahead of them stay put, because a
/// CNAME at the head of a chain is answer structure, and no other record type carries a set of
/// interchangeable instances to spread across. Address order is free to move — RFC 4034 §6.3
/// sorts an RRset canonically before signing — so rotating anything else would only reorder an
/// authority's output for no benefit.
/// The cursor is one counter for the whole handler, not one per name: every rotated response
/// moves it by one, whereas a per-name cursor would need a table that grows with the names seen
/// and an eviction policy to go with it. Traffic on other names only makes a given name's step
/// jump further ahead, which spreads no worse.
/// Rotation returns the start of the trailing address records and an offset into them, so the
/// emit path replays the records from there without moving or cloning them.
#[derive(Debug)]
pub struct AnswerRotation {
    enabled: bool,
    cursor: std::sync::Arc<AtomicUsize>,
}

impl AnswerRotation {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            cursor: Default::default(),
        }
    }

    /// Keep the process cursor when publishing a new response policy.
    pub fn with_enabled(&self, enabled: bool) -> Self {
        Self {
            enabled,
            cursor: self.cursor.clone(),
        }
    }

    /// Advances the cursor and returns the start of the rotating tail and the
    /// offset into it, so its first entry walks the instance list. Tails of one
    /// record and empty answers are left alone; one instance is the common case.
    ///
    /// The cursor always increments, even when the response is later suppressed
    /// or fails to send: it is only a round-robin counter, so a skipped step is
    /// harmless, and a strictly forward counter keeps concurrent responses on
    /// distinct offsets without a lock.
    pub(crate) fn turn(&self, answers: Records<'_>) -> (usize, usize) {
        if !self.enabled {
            return (0, 0);
        }
        let start = rotating_tail(answers);
        let tail_len = answers.len() - start;
        if tail_len < 2 {
            return (start, 0);
        }
        (
            start,
            self.cursor.fetch_add(1, Ordering::Relaxed) % tail_len,
        )
    }
}

/// Where the rotating tail begins: the last answer and every A/AAAA record before it. The scan
/// compares record types only, not owner names: a compliant answer holds one address RRset at
/// the question's final name, so an adjacent same-type run of another owner only appears in
/// non-compliant upstream data. A and AAAA are separate RRsets whose order carries no meaning
/// either way (RFC 4034 §6.3), so one RRset can end up split across the wrap point.
fn rotating_tail(answers: Records<'_>) -> usize {
    let len = answers.len();
    let mut backwards = answers.iter().rev();
    let Some(last) = backwards.next() else {
        return 0;
    };
    if !is_address(last.record_type()) {
        return len;
    }
    let mut start = len - 1;
    for record in backwards {
        if !is_address(record.record_type()) {
            break;
        }
        start -= 1;
    }
    start
}

fn is_address(record_type: RecordType) -> bool {
    matches!(record_type, RecordType::A | RecordType::AAAA)
}

/// The answer records with the tail starting at `tail_start` rotated to begin at `offset`;
/// everything ahead of the tail keeps its place.
pub(super) fn rotated<'a>(
    records: Records<'a>,
    tail_start: usize,
    offset: usize,
) -> impl Iterator<Item = &'a Record> {
    let head = records.iter().take(tail_start);
    let tail = records.iter().skip(tail_start);
    head.chain(tail.clone().skip(offset))
        .chain(tail.take(offset))
}

#[cfg(test)]
mod tests {
    use super::{AnswerRotation, Records};
    use hickory_proto::rr::rdata::A;
    use hickory_proto::rr::{Name, RData, Record};
    use std::net::Ipv4Addr;
    use std::str::FromStr;

    fn records() -> Vec<Record> {
        let name = Name::from_str("svc.example.").expect("name");
        vec![
            Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))),
            Record::from_rdata(name, 60, RData::A(A(Ipv4Addr::new(10, 0, 0, 2)))),
        ]
    }

    #[test]
    fn turn_hands_out_distinct_offsets_from_a_monotonic_cursor() {
        let rotation = AnswerRotation::new(true);
        let records = records();
        let answers = Records::borrowed(&records);
        assert_eq!(rotation.turn(answers), (0, 0));
        assert_eq!(rotation.turn(answers), (0, 1));
        assert_eq!(rotation.turn(answers), (0, 0));
    }

    #[test]
    fn prefix_plus_one_matches_a_flat_record_list_in_both_directions() {
        let records = records();
        let selected = Record::from_rdata(
            Name::from_str("svc.example.").expect("name"),
            60,
            RData::A(A(Ipv4Addr::new(10, 0, 0, 3))),
        );
        let combined = Records::prefix_plus_one(&records, &selected);
        assert_eq!(combined.len(), 3);

        let forward: Vec<_> = combined.iter().map(|record| &record.data).collect();
        let mut backward: Vec<_> = combined.iter().rev().map(|record| &record.data).collect();
        backward.reverse();
        assert_eq!(forward, backward);
        assert_eq!(
            forward.last().copied(),
            Some(&RData::A(A(Ipv4Addr::new(10, 0, 0, 3))))
        );

        let mut mixed = combined.iter();
        assert_eq!(
            mixed.next().map(|record| &record.data),
            Some(&RData::A(A(Ipv4Addr::new(10, 0, 0, 1))))
        );
        assert_eq!(
            mixed.next_back().map(|record| &record.data),
            Some(&RData::A(A(Ipv4Addr::new(10, 0, 0, 3))))
        );
        assert_eq!(
            mixed.next().map(|record| &record.data),
            Some(&RData::A(A(Ipv4Addr::new(10, 0, 0, 2))))
        );
        assert!(mixed.next().is_none());
    }
}
