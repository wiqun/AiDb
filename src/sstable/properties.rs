//! SSTable 元数据块编解码: `SstProperties` 与 `RangeDel` (`RangeTombstone` 集合).

use bytes::Bytes;

use crate::common::{
    Error, RangeTombstone, Result, SequenceNumber, decode_varint32, decode_varint64,
    encode_varint32, encode_varint64,
};

pub const PROPERTIES_BLOCK_NAME: &str = "aidb.properties";
pub const RANGE_DEL_BLOCK_NAME: &str = "aidb.range_del";
pub const FILTER_BLOCK_PREFIX: &str = "filter.";
pub const PREFIX_FILTER_BLOCK_PREFIX: &str = "prefix_filter.";

/// SSTable 元数据属性摘要 (包含列族标识, 条目统计与压缩/过滤策略名).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SstProperties {
    pub cf_id: u32,
    pub num_entries: u64,
    pub num_deletions: u64,
    pub num_merges: u64,
    pub num_range_deletions: u64,
    pub raw_key_size: u64,
    pub raw_value_size: u64,
    pub data_size: u64,
    pub index_size: u64,
    pub filter_size: u64,
    pub creation_time: u64,
    pub oldest_key_time: u64,
    pub smallest_seqno: SequenceNumber,
    pub largest_seqno: SequenceNumber,
    pub filter_policy_name: String,
    pub compression_name: String,
}

impl SstProperties {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(128);
        encode_varint32(&mut buf, self.cf_id);
        encode_varint64(&mut buf, self.num_entries);
        encode_varint64(&mut buf, self.num_deletions);
        encode_varint64(&mut buf, self.num_merges);
        encode_varint64(&mut buf, self.num_range_deletions);
        encode_varint64(&mut buf, self.raw_key_size);
        encode_varint64(&mut buf, self.raw_value_size);
        encode_varint64(&mut buf, self.data_size);
        encode_varint64(&mut buf, self.index_size);
        encode_varint64(&mut buf, self.filter_size);
        encode_varint64(&mut buf, self.creation_time);
        encode_varint64(&mut buf, self.oldest_key_time);
        encode_varint64(&mut buf, self.smallest_seqno);
        encode_varint64(&mut buf, self.largest_seqno);
        encode_len_bytes(&mut buf, self.filter_policy_name.as_bytes());
        encode_len_bytes(&mut buf, self.compression_name.as_bytes());
        buf
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let cf_id = read_v32(data, &mut pos)?;
        let num_entries = read_v64(data, &mut pos)?;
        let num_deletions = read_v64(data, &mut pos)?;
        let num_merges = read_v64(data, &mut pos)?;
        let num_range_deletions = read_v64(data, &mut pos)?;
        let raw_key_size = read_v64(data, &mut pos)?;
        let raw_value_size = read_v64(data, &mut pos)?;
        let data_size = read_v64(data, &mut pos)?;
        let index_size = read_v64(data, &mut pos)?;
        let filter_size = read_v64(data, &mut pos)?;
        let creation_time = read_v64(data, &mut pos)?;
        let oldest_key_time = read_v64(data, &mut pos)?;
        let smallest_seqno = read_v64(data, &mut pos)?;
        let largest_seqno = read_v64(data, &mut pos)?;
        let filter_policy_name = read_string(data, &mut pos)?;
        let compression_name = read_string(data, &mut pos)?;
        Ok(Self {
            cf_id,
            num_entries,
            num_deletions,
            num_merges,
            num_range_deletions,
            raw_key_size,
            raw_value_size,
            data_size,
            index_size,
            filter_size,
            creation_time,
            oldest_key_time,
            smallest_seqno,
            largest_seqno,
            filter_policy_name,
            compression_name,
        })
    }
}

/// 编码 `RangeTombstone` 列表为 `aidb.range_del` 元数据块.
pub fn encode_range_dels(tombstones: &[RangeTombstone]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(tombstones.len() * 32 + 4);
    encode_varint32(&mut buf, tombstones.len() as u32);
    for t in tombstones {
        encode_len_bytes(&mut buf, &t.start);
        encode_len_bytes(&mut buf, &t.end);
        encode_varint64(&mut buf, t.sequence);
    }
    buf
}

/// 解码 `aidb.range_del` 元数据块.
pub fn decode_range_dels(data: &[u8]) -> Result<Vec<RangeTombstone>> {
    let mut pos = 0usize;
    let count = read_v32(data, &mut pos)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let start = Bytes::from(read_bytes(data, &mut pos)?);
        let end = Bytes::from(read_bytes(data, &mut pos)?);
        let sequence = read_v64(data, &mut pos)?;
        out.push(RangeTombstone {
            start,
            end,
            sequence,
        });
    }
    Ok(out)
}

fn encode_len_bytes(buf: &mut Vec<u8>, slice: &[u8]) {
    encode_varint32(buf, slice.len() as u32);
    buf.extend_from_slice(slice);
}

fn read_v32(data: &[u8], pos: &mut usize) -> Result<u32> {
    let (v, n) = decode_varint32(&data[*pos..])?;
    *pos += n;
    Ok(v)
}

fn read_v64(data: &[u8], pos: &mut usize) -> Result<u64> {
    let (v, n) = decode_varint64(&data[*pos..])?;
    *pos += n;
    Ok(v)
}

fn read_bytes(data: &[u8], pos: &mut usize) -> Result<Vec<u8>> {
    let len = read_v32(data, pos)? as usize;
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| Error::Corruption("truncated length-prefixed bytes".into()))?;
    let out = data[*pos..end].to_vec();
    *pos = end;
    Ok(out)
}

fn read_string(data: &[u8], pos: &mut usize) -> Result<String> {
    let bytes = read_bytes(data, pos)?;
    String::from_utf8(bytes).map_err(|_| Error::Corruption("invalid UTF-8 in SstProperties".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_and_range_del_roundtrip() {
        let props = SstProperties {
            cf_id: 3,
            num_entries: 1024,
            num_deletions: 12,
            num_merges: 8,
            num_range_deletions: 2,
            raw_key_size: 20_000,
            raw_value_size: 80_000,
            data_size: 40_000,
            index_size: 512,
            filter_size: 1281,
            creation_time: 1_700_000_000,
            oldest_key_time: 1_699_990_000,
            smallest_seqno: 10,
            largest_seqno: 999,
            filter_policy_name: "aidb.BlockedBloom".into(),
            compression_name: "lz4".into(),
        };
        let encoded = props.encode();
        let decoded = SstProperties::decode(&encoded).expect("decode props");
        assert_eq!(decoded, props);

        let tombstones = vec![
            RangeTombstone {
                start: Bytes::from_static(b"a"),
                end: Bytes::from_static(b"m"),
                sequence: 50,
            },
            RangeTombstone {
                start: Bytes::from_static(b"p"),
                end: Bytes::from_static(b"z"),
                sequence: 120,
            },
        ];
        let enc_rt = encode_range_dels(&tombstones);
        let dec_rt = decode_range_dels(&enc_rt).expect("decode range_del");
        assert_eq!(dec_rt, tombstones);
    }
}
