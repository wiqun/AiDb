//! 自描述 TLV 二进制 `VersionEdit` 编解码与并发编辑合并.

use std::sync::Arc;

use bytes::Bytes;

use crate::common::{
    Error, Result, SEQUENCE_LIMIT, SequenceNumber, decode_varint32, decode_varint64,
    encode_varint32, encode_varint64,
};
use crate::manifest::version::FileMetaData;

const TAG_NEXT_FILE_NUMBER: u8 = 1;
const TAG_LAST_SEQUENCE: u8 = 2;
const TAG_PREV_LOG_NUMBER: u8 = 3;
const TAG_CF_LOG_NUMBER: u8 = 4;
const TAG_CREATE_CF: u8 = 5;
const TAG_DROP_CF: u8 = 6;
const TAG_ADD_FILE: u8 = 7;
const TAG_DELETE_FILE: u8 = 8;
const TAG_CF_FLUSHED_SEQ: u8 = 9;

/// 创建 `ColumnFamily` 的增量记录.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateColumnFamilyEdit {
    pub cf_id: u32,
    pub name: String,
    pub max_levels: usize,
}

/// 描述一次原子元数据变更的增量编辑记录.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionEdit {
    pub next_file_number: Option<u64>,
    pub last_sequence: Option<SequenceNumber>,
    pub prev_log_number: Option<u64>,
    pub cf_log_numbers: Vec<(u32, u64)>,
    pub cf_flushed_seqs: Vec<(u32, SequenceNumber)>,
    pub created_cfs: Vec<CreateColumnFamilyEdit>,
    pub dropped_cfs: Vec<u32>,
    pub added_files: Vec<(u32, usize, Arc<FileMetaData>)>,
    pub deleted_files: Vec<(u32, usize, u64)>,
}

impl VersionEdit {
    pub fn is_empty(&self) -> bool {
        self.next_file_number.is_none()
            && self.last_sequence.is_none()
            && self.prev_log_number.is_none()
            && self.cf_log_numbers.is_empty()
            && self.cf_flushed_seqs.is_empty()
            && self.created_cfs.is_empty()
            && self.dropped_cfs.is_empty()
            && self.added_files.is_empty()
            && self.deleted_files.is_empty()
    }

    /// 合并另一个并发 `VersionEdit` 至当前编辑 (用于 Manifest 批合并提交).
    pub fn merge_from(&mut self, other: &Self) {
        if let Some(n) = other.next_file_number {
            self.next_file_number = Some(self.next_file_number.map_or(n, |cur| cur.max(n)));
        }
        if let Some(s) = other.last_sequence {
            self.last_sequence = Some(self.last_sequence.map_or(s, |cur| cur.max(s)));
        }
        if let Some(p) = other.prev_log_number {
            self.prev_log_number = Some(self.prev_log_number.map_or(p, |cur| cur.max(p)));
        }
        self.cf_log_numbers
            .extend(other.cf_log_numbers.iter().copied());
        self.cf_flushed_seqs
            .extend(other.cf_flushed_seqs.iter().copied());
        self.created_cfs.extend(other.created_cfs.iter().cloned());
        self.dropped_cfs.extend(other.dropped_cfs.iter().copied());
        self.added_files.extend(other.added_files.iter().cloned());
        self.deleted_files
            .extend(other.deleted_files.iter().copied());
    }

    /// 编码为自描述 TLV 二进制向量.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(128);
        if let Some(n) = self.next_file_number {
            buf.push(TAG_NEXT_FILE_NUMBER);
            encode_varint64(&mut buf, n);
        }
        if let Some(s) = self.last_sequence {
            if s >= SEQUENCE_LIMIT {
                return Err(Error::InvalidState(
                    "VersionEdit last_sequence overflows 2^56".into(),
                ));
            }
            buf.push(TAG_LAST_SEQUENCE);
            encode_varint64(&mut buf, s);
        }
        if let Some(p) = self.prev_log_number {
            buf.push(TAG_PREV_LOG_NUMBER);
            encode_varint64(&mut buf, p);
        }
        for &(cf_id, log_num) in &self.cf_log_numbers {
            buf.push(TAG_CF_LOG_NUMBER);
            encode_varint32(&mut buf, cf_id);
            encode_varint64(&mut buf, log_num);
        }
        for &(cf_id, seq) in &self.cf_flushed_seqs {
            if seq >= SEQUENCE_LIMIT {
                return Err(Error::InvalidState(
                    "VersionEdit cf_flushed_seq overflows 2^56".into(),
                ));
            }
            buf.push(TAG_CF_FLUSHED_SEQ);
            encode_varint32(&mut buf, cf_id);
            encode_varint64(&mut buf, seq);
        }
        for cf in &self.created_cfs {
            buf.push(TAG_CREATE_CF);
            encode_varint32(&mut buf, cf.cf_id);
            encode_varint32(&mut buf, cf.max_levels as u32);
            write_slice(&mut buf, cf.name.as_bytes())?;
        }
        for &cf_id in &self.dropped_cfs {
            buf.push(TAG_DROP_CF);
            encode_varint32(&mut buf, cf_id);
        }
        for (cf_id, level, meta) in &self.added_files {
            encode_add_file(&mut buf, *cf_id, *level, meta)?;
        }
        for &(cf_id, level, file_num) in &self.deleted_files {
            buf.push(TAG_DELETE_FILE);
            encode_varint32(&mut buf, cf_id);
            encode_varint32(&mut buf, level as u32);
            encode_varint64(&mut buf, file_num);
        }
        Ok(buf)
    }

    /// 从 TLV 字节流完整解码 `VersionEdit`.
    pub fn decode(data: &[u8]) -> Result<Self> {
        let mut edit = Self::default();
        let mut cursor = data;
        while let Some((&tag, rest)) = cursor.split_first() {
            cursor = rest;
            match tag {
                TAG_NEXT_FILE_NUMBER => edit.next_file_number = Some(read_v64(&mut cursor)?),
                TAG_LAST_SEQUENCE => {
                    let s = read_v64(&mut cursor)?;
                    if s >= SEQUENCE_LIMIT {
                        return Err(Error::Corruption("last_sequence overflows 2^56".into()));
                    }
                    edit.last_sequence = Some(s);
                }
                TAG_PREV_LOG_NUMBER => edit.prev_log_number = Some(read_v64(&mut cursor)?),
                TAG_CF_LOG_NUMBER => {
                    let cf_id = read_v32(&mut cursor)?;
                    let log_num = read_v64(&mut cursor)?;
                    edit.cf_log_numbers.push((cf_id, log_num));
                }
                TAG_CREATE_CF => edit.created_cfs.push(decode_create_cf(&mut cursor)?),
                TAG_DROP_CF => edit.dropped_cfs.push(read_v32(&mut cursor)?),
                TAG_ADD_FILE => edit.added_files.push(decode_add_file(&mut cursor)?),
                TAG_DELETE_FILE => {
                    let cf_id = read_v32(&mut cursor)?;
                    let level = read_v32(&mut cursor)? as usize;
                    let file_num = read_v64(&mut cursor)?;
                    edit.deleted_files.push((cf_id, level, file_num));
                }
                TAG_CF_FLUSHED_SEQ => {
                    let cf_id = read_v32(&mut cursor)?;
                    let seq = read_v64(&mut cursor)?;
                    if seq >= SEQUENCE_LIMIT {
                        return Err(Error::Corruption("cf_flushed_seq overflows 2^56".into()));
                    }
                    edit.cf_flushed_seqs.push((cf_id, seq));
                }
                _ => return Err(Error::Corruption(format!("unknown VersionEdit tag: {tag}"))),
            }
        }
        Ok(edit)
    }
}

fn encode_add_file(buf: &mut Vec<u8>, cf_id: u32, level: usize, meta: &FileMetaData) -> Result<()> {
    if meta.global_seqno >= SEQUENCE_LIMIT {
        return Err(Error::InvalidState("global_seqno overflows 2^56".into()));
    }
    buf.push(TAG_ADD_FILE);
    encode_varint32(buf, cf_id);
    encode_varint32(buf, level as u32);
    encode_varint64(buf, meta.file_number);
    encode_varint64(buf, meta.file_size);
    write_slice(buf, meta.smallest_key.as_ref())?;
    write_slice(buf, meta.largest_key.as_ref())?;
    encode_varint64(buf, meta.num_entries);
    encode_varint64(buf, meta.num_deletions);
    encode_varint64(buf, meta.num_range_deletions);
    encode_varint64(buf, meta.num_merge_operands);
    encode_varint64(buf, meta.creation_time_secs);
    encode_varint64(buf, meta.global_seqno);
    buf.push(u8::from(meta.has_range_tombstones));
    Ok(())
}

fn decode_create_cf(cursor: &mut &[u8]) -> Result<CreateColumnFamilyEdit> {
    let cf_id = read_v32(cursor)?;
    let max_levels = read_v32(cursor)? as usize;
    let raw_name = read_slice(cursor)?;
    let name = String::from_utf8(raw_name.to_vec())
        .map_err(|_| Error::Corruption("invalid UTF-8 column family name".into()))?;
    Ok(CreateColumnFamilyEdit {
        cf_id,
        name,
        max_levels,
    })
}

fn decode_add_file(cursor: &mut &[u8]) -> Result<(u32, usize, Arc<FileMetaData>)> {
    let cf_id = read_v32(cursor)?;
    let level = read_v32(cursor)? as usize;
    let file_number = read_v64(cursor)?;
    let file_size = read_v64(cursor)?;
    let smallest_key = read_slice(cursor)?;
    let largest_key = read_slice(cursor)?;
    let num_entries = read_v64(cursor)?;
    let num_deletions = read_v64(cursor)?;
    let num_range_deletions = read_v64(cursor)?;
    let num_merge_operands = read_v64(cursor)?;
    let creation_time_secs = read_v64(cursor)?;
    let global_seqno = read_v64(cursor)?;
    if global_seqno >= SEQUENCE_LIMIT {
        return Err(Error::Corruption("global_seqno overflows 2^56".into()));
    }
    let Some((&has_rt_byte, rest)) = cursor.split_first() else {
        return Err(Error::Corruption("truncated has_range_tombstones".into()));
    };
    *cursor = rest;

    Ok((
        cf_id,
        level,
        Arc::new(FileMetaData {
            file_number,
            file_size,
            smallest_key,
            largest_key,
            num_entries,
            num_deletions,
            num_range_deletions,
            num_merge_operands,
            creation_time_secs,
            global_seqno,
            has_range_tombstones: has_rt_byte != 0,
        }),
    ))
}

fn write_slice(buf: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    let len = u32::try_from(data.len())
        .map_err(|_| Error::InvalidArgument("VersionEdit slice exceeds u32::MAX".into()))?;
    encode_varint32(buf, len);
    buf.extend_from_slice(data);
    Ok(())
}

fn read_v32(cursor: &mut &[u8]) -> Result<u32> {
    let (v, used) = decode_varint32(cursor)?;
    *cursor = &cursor[used..];
    Ok(v)
}

fn read_v64(cursor: &mut &[u8]) -> Result<u64> {
    let (v, used) = decode_varint64(cursor)?;
    *cursor = &cursor[used..];
    Ok(v)
}

fn read_slice(cursor: &mut &[u8]) -> Result<Bytes> {
    let len = read_v32(cursor)? as usize;
    if cursor.len() < len {
        return Err(Error::Corruption("truncated VersionEdit slice".into()));
    }
    let b = Bytes::copy_from_slice(&cursor[..len]);
    *cursor = &cursor[len..];
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ValueType, encode_internal_key};

    fn sample_file(num: u64) -> Arc<FileMetaData> {
        Arc::new(FileMetaData {
            file_number: num,
            file_size: 4096,
            smallest_key: Bytes::from(encode_internal_key(b"a", 1, ValueType::Put)),
            largest_key: Bytes::from(encode_internal_key(b"z", 9, ValueType::Put)),
            num_entries: 50,
            num_deletions: 5,
            num_range_deletions: 1,
            num_merge_operands: 3,
            creation_time_secs: 1_700_000_000,
            global_seqno: 42,
            has_range_tombstones: true,
        })
    }

    #[test]
    fn version_edit_all_tags_roundtrip_and_merge() {
        let e1 = VersionEdit {
            next_file_number: Some(10),
            last_sequence: Some(100),
            prev_log_number: Some(2),
            cf_log_numbers: vec![(0, 5)],
            cf_flushed_seqs: vec![(0, 40)],
            created_cfs: vec![CreateColumnFamilyEdit {
                cf_id: 1,
                name: "meta".into(),
                max_levels: 7,
            }],
            dropped_cfs: vec![],
            added_files: vec![(0, 0, sample_file(8))],
            deleted_files: vec![],
        };
        let encoded = e1.encode().unwrap();
        let decoded = VersionEdit::decode(&encoded).unwrap();
        assert_eq!(decoded, e1);

        let e2 = VersionEdit {
            next_file_number: Some(15),
            last_sequence: Some(90),
            dropped_cfs: vec![2],
            deleted_files: vec![(0, 0, 8)],
            ..Default::default()
        };
        let mut merged = e1;
        merged.merge_from(&e2);
        assert_eq!(merged.next_file_number, Some(15));
        assert_eq!(merged.last_sequence, Some(100));
        assert_eq!(merged.dropped_cfs, vec![2]);
        assert_eq!(merged.deleted_files, vec![(0, 0, 8)]);
    }

    #[test]
    fn version_edit_rejects_corrupted_inputs() {
        assert!(matches!(
            VersionEdit::decode(&[99]),
            Err(Error::Corruption(_))
        ));

        // 截断
        let valid = VersionEdit {
            added_files: vec![(0, 0, sample_file(1))],
            ..Default::default()
        }
        .encode()
        .unwrap();
        assert!(matches!(
            VersionEdit::decode(&valid[..valid.len() - 3]),
            Err(Error::Corruption(_))
        ));

        // 非法 UTF-8 CF 名称
        let mut bad_utf8 = vec![TAG_CREATE_CF];
        encode_varint32(&mut bad_utf8, 1);
        encode_varint32(&mut bad_utf8, 7);
        encode_varint32(&mut bad_utf8, 2);
        bad_utf8.extend_from_slice(&[0xff, 0xfe]);
        assert!(matches!(
            VersionEdit::decode(&bad_utf8),
            Err(Error::Corruption(_))
        ));

        // 序列号溢出
        let mut bad_seq = vec![TAG_LAST_SEQUENCE];
        encode_varint64(&mut bad_seq, SEQUENCE_LIMIT);
        assert!(matches!(
            VersionEdit::decode(&bad_seq),
            Err(Error::Corruption(_))
        ));

        let mut bad_flushed = vec![TAG_CF_FLUSHED_SEQ];
        encode_varint32(&mut bad_flushed, 0);
        encode_varint64(&mut bad_flushed, SEQUENCE_LIMIT);
        assert!(matches!(
            VersionEdit::decode(&bad_flushed),
            Err(Error::Corruption(_))
        ));
    }
}
