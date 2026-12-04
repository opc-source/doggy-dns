//! Hickory wire-format RDATA in a BLOB.
//!
//! A BLOB is a standalone message, so names inside it are written without
//! compression: a pointer would only be valid relative to the buffer it was
//! written into, and the reader decodes each BLOB on its own.

use hickory_proto::rr::{RData, RecordType};
use hickory_proto::serialize::binary::{
    BinDecoder, BinEncodable, BinEncoder, NameEncoding, Restrict,
};

pub fn encode(rdata: &RData) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = BinEncoder::new(&mut bytes);
    encoder.set_name_encoding(NameEncoding::Uncompressed);
    rdata.emit(&mut encoder)?;
    Ok(bytes)
}

pub fn decode(record_type: RecordType, bytes: &[u8]) -> anyhow::Result<RData> {
    let mut decoder = BinDecoder::new(bytes);
    let length =
        u16::try_from(bytes.len()).map_err(|_| anyhow::anyhow!("RDATA exceeds 65535 bytes"))?;
    let data = RData::read(&mut decoder, record_type, Restrict::new(length))?;
    // The writer contract is one RDATA per BLOB; trailing bytes mean the row
    // does not hold what its record type says it does.
    anyhow::ensure!(
        decoder.is_empty(),
        "{record_type} RDATA left {} trailing bytes",
        decoder.len()
    );
    Ok(data)
}
