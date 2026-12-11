//! `32 KiB` 分块物理帧 (`LogRecord`) 编解码器, 供 `wal` 与 `manifest` 复用.

use crate::common::codec::{crc32c, mask_crc, unmask_crc};
use crate::common::error::{Error, Result};
use crate::common::fs::{SequentialFile, WritableFile};

/// 物理块固定大小 (`32 KiB`).
pub const LOG_BLOCK_SIZE: usize = 32 * 1024;

/// 物理分片头部大小 (`masked_crc32c: 4B` + `length: 2B` + `record_type: 1B`).
pub const LOG_HEADER_SIZE: usize = 7;

/// 物理分片类型.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordType {
    Zero = 0,
    Full = 1,
    First = 2,
    Middle = 3,
    Last = 4,
}

impl TryFrom<u8> for RecordType {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Zero),
            1 => Ok(Self::Full),
            2 => Ok(Self::First),
            3 => Ok(Self::Middle),
            4 => Ok(Self::Last),
            _ => Err(Error::Corruption(format!(
                "invalid log RecordType: {value}"
            ))),
        }
    }
}

/// 逻辑帧读取结果.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadFrameOutcome {
    Record(Vec<u8>),
    Eof,
    TruncatedTail { valid_offset: u64 },
}

/// 物理帧输出汇抽象, 零适配连接 `WritableFile` 与内存缓冲.
pub trait LogSink {
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
}

impl LogSink for Vec<u8> {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.extend_from_slice(data);
        Ok(())
    }
}

impl LogSink for &mut Vec<u8> {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.extend_from_slice(data);
        Ok(())
    }
}

impl LogSink for Box<dyn WritableFile> {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        WritableFile::write_all(self.as_mut(), data)
    }
}

impl LogSink for &mut dyn WritableFile {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        WritableFile::write_all(*self, data)
    }
}

/// 物理帧输入源抽象, 零适配连接 `SequentialFile` 与内存切片.
pub trait LogSource {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
}

impl LogSource for &[u8] {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.len().min(buf.len());
        buf[..n].copy_from_slice(&self[..n]);
        *self = &self[n..];
        Ok(n)
    }
}

impl LogSource for Box<dyn SequentialFile> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        SequentialFile::read(self.as_mut(), buf)
    }
}

impl LogSource for &mut dyn SequentialFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        SequentialFile::read(*self, buf)
    }
}

/// `32 KiB` 分块物理帧写入器.
pub struct LogFrameWriter<W: LogSink> {
    sink: W,
    block_offset: usize,
    total_written: u64,
    scratch: Vec<u8>,
}

impl<W: LogSink> LogFrameWriter<W> {
    pub fn new(sink: W) -> Self {
        Self {
            sink,
            block_offset: 0,
            total_written: 0,
            scratch: Vec::new(),
        }
    }

    pub fn with_offset(sink: W, initial_offset: u64) -> Self {
        let block_offset = (initial_offset % LOG_BLOCK_SIZE as u64) as usize;
        Self {
            sink,
            block_offset,
            total_written: initial_offset,
            scratch: Vec::new(),
        }
    }

    pub fn block_offset(&self) -> usize {
        self.block_offset
    }

    pub fn total_bytes_written(&self) -> u64 {
        self.total_written
    }

    pub fn inner(&self) -> &W {
        &self.sink
    }

    pub fn inner_mut(&mut self) -> &mut W {
        &mut self.sink
    }

    pub fn into_inner(self) -> W {
        self.sink
    }

    /// 写入一条完整逻辑记录, 必要时按 `32 KiB` 块边界自动分片并合并为单次底层写出.
    pub fn add_record(&mut self, payload: &[u8]) -> Result<usize> {
        let leftover = LOG_BLOCK_SIZE - self.block_offset;
        if leftover >= LOG_HEADER_SIZE && payload.len() <= leftover - LOG_HEADER_SIZE {
            let start_written = self.total_written;
            self.emit_physical_record(RecordType::Full, payload)?;
            return Ok((self.total_written - start_written) as usize);
        }

        self.scratch.clear();
        let mut cur_offset = self.block_offset;
        let mut left = payload;
        let mut is_first = true;

        loop {
            let cur_leftover = LOG_BLOCK_SIZE - cur_offset;
            if cur_leftover < LOG_HEADER_SIZE {
                if cur_leftover > 0 {
                    self.scratch.resize(self.scratch.len() + cur_leftover, 0);
                }
                cur_offset = 0;
            }

            let avail = LOG_BLOCK_SIZE - cur_offset - LOG_HEADER_SIZE;
            let frag_len = left.len().min(avail);
            let is_end = frag_len == left.len();
            let rec_type = match (is_first, is_end) {
                (true, true) => RecordType::Full,
                (true, false) => RecordType::First,
                (false, true) => RecordType::Last,
                (false, false) => RecordType::Middle,
            };

            let len_u16 = u16::try_from(frag_len)
                .map_err(|_| Error::InvalidArgument("log fragment exceeds u16::MAX".into()))?;
            let frag = &left[..frag_len];
            let frag_start = self.scratch.len();
            self.scratch.resize(frag_start + 4, 0);
            self.scratch.extend_from_slice(&len_u16.to_le_bytes());
            self.scratch.push(rec_type as u8);
            self.scratch.extend_from_slice(frag);
            let crc = mask_crc(crc32c(&self.scratch[frag_start + 6..]));
            self.scratch[frag_start..frag_start + 4].copy_from_slice(&crc.to_le_bytes());

            cur_offset += LOG_HEADER_SIZE + frag_len;
            left = &left[frag_len..];
            is_first = false;
            if left.is_empty() {
                break;
            }
        }

        self.sink.write_all(&self.scratch)?;
        let total = self.scratch.len();
        self.block_offset = cur_offset;
        self.total_written += total as u64;
        Ok(total)
    }

    /// 原地填帧头写入 (`buf_with_header` 前 `LOG_HEADER_SIZE` 字节为预留帧头), 单帧容下时零拷贝写出.
    pub fn add_record_in_place(&mut self, buf_with_header: &mut [u8]) -> Result<usize> {
        if buf_with_header.len() < LOG_HEADER_SIZE {
            return Err(Error::InvalidArgument(
                "buf_with_header shorter than LOG_HEADER_SIZE".into(),
            ));
        }
        let payload_len = buf_with_header.len() - LOG_HEADER_SIZE;
        let leftover = LOG_BLOCK_SIZE - self.block_offset;
        if leftover >= LOG_HEADER_SIZE && payload_len <= leftover - LOG_HEADER_SIZE {
            let len_u16 = u16::try_from(payload_len)
                .map_err(|_| Error::InvalidArgument("log fragment exceeds u16::MAX".into()))?;
            buf_with_header[4..6].copy_from_slice(&len_u16.to_le_bytes());
            buf_with_header[6] = RecordType::Full as u8;
            let crc = mask_crc(crc32c(&buf_with_header[6..]));
            buf_with_header[..4].copy_from_slice(&crc.to_le_bytes());
            self.sink.write_all(buf_with_header)?;
            let written = buf_with_header.len();
            self.block_offset += written;
            self.total_written += written as u64;
            return Ok(written);
        }
        self.add_record(&buf_with_header[LOG_HEADER_SIZE..])
    }

    fn emit_physical_record(&mut self, rec_type: RecordType, data: &[u8]) -> Result<()> {
        const STACK_BUF_SIZE: usize = 4096;
        let len_u16 = u16::try_from(data.len())
            .map_err(|_| Error::InvalidArgument("log fragment exceeds u16::MAX".into()))?;
        let written = LOG_HEADER_SIZE + data.len();

        if written <= STACK_BUF_SIZE {
            let mut buf = [0u8; STACK_BUF_SIZE];
            buf[4..6].copy_from_slice(&len_u16.to_le_bytes());
            buf[6] = rec_type as u8;
            if !data.is_empty() {
                buf[LOG_HEADER_SIZE..written].copy_from_slice(data);
            }
            let crc = mask_crc(crc32c(&buf[6..written]));
            buf[..4].copy_from_slice(&crc.to_le_bytes());
            self.sink.write_all(&buf[..written])?;
        } else {
            self.scratch.clear();
            self.scratch.reserve(written);
            self.scratch.resize(4, 0);
            self.scratch.extend_from_slice(&len_u16.to_le_bytes());
            self.scratch.push(rec_type as u8);
            self.scratch.extend_from_slice(data);
            let crc = mask_crc(crc32c(&self.scratch[6..written]));
            self.scratch[..4].copy_from_slice(&crc.to_le_bytes());
            self.sink.write_all(&self.scratch[..written])?;
        }

        self.block_offset += written;
        self.total_written += written as u64;
        Ok(())
    }
}

enum FragmentRead<'a> {
    Chunk(RecordType, &'a [u8]),
    NextBlock,
    Eof,
    TruncatedTail,
}

/// `32 KiB` 分块物理帧流式读取器.
pub struct LogFrameReader<R: LogSource> {
    source: R,
    block: [u8; LOG_BLOCK_SIZE],
    block_len: usize,
    in_block_offset: usize,
    block_start_offset: u64,
    last_valid_end_offset: u64,
    eof_reached: bool,
}

impl<R: LogSource> LogFrameReader<R> {
    pub fn new(source: R) -> Self {
        Self {
            source,
            block: [0u8; LOG_BLOCK_SIZE],
            block_len: 0,
            in_block_offset: 0,
            block_start_offset: 0,
            last_valid_end_offset: 0,
            eof_reached: false,
        }
    }

    pub fn inner(&self) -> &R {
        &self.source
    }

    pub fn inner_mut(&mut self) -> &mut R {
        &mut self.source
    }

    pub fn into_inner(self) -> R {
        self.source
    }

    /// 读取下一条完整逻辑记录.
    pub fn read_record(&mut self) -> Result<ReadFrameOutcome> {
        let mut scratch = Vec::new();
        let mut in_fragment = false;

        loop {
            let outcome = self.read_physical_fragment()?;
            match outcome {
                FragmentRead::NextBlock => continue,
                FragmentRead::Eof => {
                    return if in_fragment {
                        Ok(ReadFrameOutcome::TruncatedTail {
                            valid_offset: self.last_valid_end_offset,
                        })
                    } else {
                        Ok(ReadFrameOutcome::Eof)
                    };
                }
                FragmentRead::TruncatedTail => {
                    return Ok(ReadFrameOutcome::TruncatedTail {
                        valid_offset: self.last_valid_end_offset,
                    });
                }
                FragmentRead::Chunk(rec_type, data) => match rec_type {
                    RecordType::Full => {
                        if in_fragment {
                            return Err(Error::Corruption(
                                "unexpected Full inside fragment".into(),
                            ));
                        }
                        let record = data.to_vec();
                        self.last_valid_end_offset =
                            self.block_start_offset + self.in_block_offset as u64;
                        return Ok(ReadFrameOutcome::Record(record));
                    }
                    RecordType::First => {
                        if in_fragment {
                            return Err(Error::Corruption(
                                "unexpected First inside fragment".into(),
                            ));
                        }
                        scratch.extend_from_slice(data);
                        in_fragment = true;
                    }
                    RecordType::Middle => {
                        if !in_fragment {
                            return Err(Error::Corruption(
                                "unexpected Middle outside fragment".into(),
                            ));
                        }
                        scratch.extend_from_slice(data);
                    }
                    RecordType::Last => {
                        if !in_fragment {
                            return Err(Error::Corruption(
                                "unexpected Last outside fragment".into(),
                            ));
                        }
                        scratch.extend_from_slice(data);
                        self.last_valid_end_offset =
                            self.block_start_offset + self.in_block_offset as u64;
                        return Ok(ReadFrameOutcome::Record(scratch));
                    }
                    RecordType::Zero => {
                        return Err(Error::Corruption("unexpected Zero fragment".into()));
                    }
                },
            }
        }
    }

    fn read_physical_fragment(&mut self) -> Result<FragmentRead<'_>> {
        if self.in_block_offset == self.block_len {
            return self.advance_block();
        }

        let rem = self.block_len - self.in_block_offset;
        if rem < LOG_HEADER_SIZE {
            return self.handle_short_trailer(rem);
        }

        let hdr = &self.block[self.in_block_offset..self.in_block_offset + LOG_HEADER_SIZE];
        let masked_crc = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let len = u16::from_le_bytes([hdr[4], hdr[5]]) as usize;
        let raw_type = hdr[6];

        if masked_crc == 0 && len == 0 && raw_type == 0 {
            return self.verify_zero_tail();
        }

        let rec_type = RecordType::try_from(raw_type)?;
        if rec_type == RecordType::Zero {
            return Err(Error::Corruption("non-zero header with Zero type".into()));
        }

        let payload_end = self.in_block_offset + LOG_HEADER_SIZE + len;
        if payload_end > self.block_len {
            return if self.eof_reached
                && self.in_block_offset + LOG_HEADER_SIZE + len <= LOG_BLOCK_SIZE
            {
                Ok(FragmentRead::TruncatedTail)
            } else {
                Err(Error::Corruption("log record length exceeds block".into()))
            };
        }

        let actual_crc = crc32c(&self.block[self.in_block_offset + 6..payload_end]);
        if actual_crc != unmask_crc(masked_crc) {
            return Err(Error::Corruption("log record CRC32C mismatch".into()));
        }

        let payload_start = self.in_block_offset + LOG_HEADER_SIZE;
        self.in_block_offset = payload_end;
        Ok(FragmentRead::Chunk(
            rec_type,
            &self.block[payload_start..payload_end],
        ))
    }

    fn advance_block(&mut self) -> Result<FragmentRead<'_>> {
        if self.eof_reached {
            return Ok(FragmentRead::Eof);
        }
        self.block_start_offset += self.block_len as u64;
        self.in_block_offset = 0;
        self.block_len = 0;

        while self.block_len < LOG_BLOCK_SIZE {
            let n = self.source.read(&mut self.block[self.block_len..])?;
            if n == 0 {
                self.eof_reached = true;
                break;
            }
            self.block_len += n;
        }

        if self.block_len == 0 {
            Ok(FragmentRead::Eof)
        } else {
            Ok(FragmentRead::NextBlock)
        }
    }

    fn handle_short_trailer(&mut self, rem: usize) -> Result<FragmentRead<'_>> {
        let tail = &self.block[self.in_block_offset..self.block_len];
        if self.block_len < LOG_BLOCK_SIZE {
            return Ok(FragmentRead::TruncatedTail);
        }
        if tail.iter().any(|&b| b != 0) {
            return Err(Error::Corruption(
                "non-zero padding in block trailer".into(),
            ));
        }
        self.in_block_offset = self.block_len;
        let _ = rem;
        Ok(FragmentRead::NextBlock)
    }

    fn verify_zero_tail(&mut self) -> Result<FragmentRead<'_>> {
        if self.block[self.in_block_offset..self.block_len]
            .iter()
            .any(|&b| b != 0)
        {
            return Err(Error::Corruption("non-zero bytes after zero header".into()));
        }
        loop {
            let mut buf = [0u8; LOG_BLOCK_SIZE];
            let mut filled = 0;
            while filled < LOG_BLOCK_SIZE {
                let n = self.source.read(&mut buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                return Ok(FragmentRead::TruncatedTail);
            }
            if buf[..filled].iter().any(|&b| b != 0) {
                return Err(Error::Corruption(
                    "non-zero bytes after preallocated zero tail".into(),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_empty_multi_block_and_trailer_padding() {
        let mut buf = Vec::new();
        let mut writer = LogFrameWriter::new(&mut buf);

        // 写到接近 32 KiB 末尾, 触发 1..6B 补零对齐
        let near_end = vec![0xAB; LOG_BLOCK_SIZE - LOG_HEADER_SIZE - 4];
        let large = vec![0xCD; LOG_BLOCK_SIZE * 2 + 500];
        writer.add_record(b"").unwrap();
        writer.add_record(&near_end).unwrap();
        writer.add_record(b"after-pad").unwrap();
        writer.add_record(&large).unwrap();

        let mut reader = LogFrameReader::new(buf.as_slice());
        assert_eq!(
            reader.read_record().unwrap(),
            ReadFrameOutcome::Record(vec![])
        );
        assert_eq!(
            reader.read_record().unwrap(),
            ReadFrameOutcome::Record(near_end)
        );
        assert_eq!(
            reader.read_record().unwrap(),
            ReadFrameOutcome::Record(b"after-pad".to_vec())
        );
        assert_eq!(
            reader.read_record().unwrap(),
            ReadFrameOutcome::Record(large)
        );
        assert_eq!(reader.read_record().unwrap(), ReadFrameOutcome::Eof);
    }

    #[test]
    fn truncated_tail_and_preallocated_zero_tail() {
        let mut buf = Vec::new();
        let mut writer = LogFrameWriter::new(&mut buf);
        writer.add_record(b"first-valid").unwrap();
        let valid_end = writer.total_bytes_written();
        writer
            .add_record(&vec![0x11; LOG_BLOCK_SIZE + 100])
            .unwrap();

        // 1. 截断到第二个记录的 First 分片末尾 (未闭合)
        let partial = &buf[..LOG_BLOCK_SIZE];
        let mut r1 = LogFrameReader::new(partial);
        assert_eq!(
            r1.read_record().unwrap(),
            ReadFrameOutcome::Record(b"first-valid".to_vec())
        );
        assert_eq!(
            r1.read_record().unwrap(),
            ReadFrameOutcome::TruncatedTail {
                valid_offset: valid_end
            }
        );

        // 2. 预分配零尾
        let mut zero_tailed = buf[..valid_end as usize].to_vec();
        zero_tailed.extend_from_slice(&vec![0u8; 4096]);
        let mut r2 = LogFrameReader::new(zero_tailed.as_slice());
        assert_eq!(
            r2.read_record().unwrap(),
            ReadFrameOutcome::Record(b"first-valid".to_vec())
        );
        assert_eq!(
            r2.read_record().unwrap(),
            ReadFrameOutcome::TruncatedTail {
                valid_offset: valid_end
            }
        );
    }

    #[test]
    fn mid_file_corruption_and_bad_fragment_order_rejected() {
        let mut buf = Vec::new();
        let mut writer = LogFrameWriter::new(&mut buf);
        writer.add_record(b"record-1").unwrap();
        writer.add_record(b"record-2").unwrap();

        // 翻转第一条记录载荷比特
        let mut flipped = buf.clone();
        flipped[LOG_HEADER_SIZE] ^= 0x01;
        let mut r1 = LogFrameReader::new(flipped.as_slice());
        assert!(matches!(r1.read_record(), Err(Error::Corruption(_))));

        // 伪造孤立 Middle 分片
        let mut bad_order = Vec::new();
        let payload = b"orphan";
        let crc = mask_crc(crc32c::crc32c_append(
            crc32c(&[RecordType::Middle as u8]),
            payload,
        ));
        bad_order.extend_from_slice(&crc.to_le_bytes());
        bad_order.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        bad_order.push(RecordType::Middle as u8);
        bad_order.extend_from_slice(payload);

        let mut r2 = LogFrameReader::new(bad_order.as_slice());
        assert!(matches!(r2.read_record(), Err(Error::Corruption(_))));
    }

    #[test]
    fn add_record_in_place_matches_add_record_byte_for_byte() {
        let payloads = [
            vec![],
            b"short-wal-batch".to_vec(),
            vec![0x5A; LOG_BLOCK_SIZE - LOG_HEADER_SIZE - 16],
            b"cross-block-boundary-payload".to_vec(),
            vec![0x7E; LOG_BLOCK_SIZE * 2 + 123],
        ];

        let mut expected_buf = Vec::new();
        let mut expected_writer = LogFrameWriter::new(&mut expected_buf);
        for p in &payloads {
            expected_writer.add_record(p).expect("add_record");
        }

        let mut actual_buf = Vec::new();
        let mut actual_writer = LogFrameWriter::new(&mut actual_buf);
        for p in &payloads {
            let mut framed = vec![0u8; LOG_HEADER_SIZE + p.len()];
            framed[LOG_HEADER_SIZE..].copy_from_slice(p);
            actual_writer
                .add_record_in_place(&mut framed)
                .expect("add_record_in_place");
        }

        assert_eq!(actual_buf, expected_buf);
        let mut reader = LogFrameReader::new(actual_buf.as_slice());
        for p in &payloads {
            assert_eq!(
                reader.read_record().expect("read"),
                ReadFrameOutcome::Record(p.clone())
            );
        }
        assert_eq!(reader.read_record().expect("eof"), ReadFrameOutcome::Eof);
    }

    #[test]
    fn add_record_across_32k_boundary_issues_single_write_and_roundtrips() {
        struct CountingSink {
            buf: Vec<u8>,
            writes: usize,
        }
        impl LogSink for CountingSink {
            fn write_all(&mut self, data: &[u8]) -> Result<()> {
                self.writes += 1;
                self.buf.extend_from_slice(data);
                Ok(())
            }
        }

        // 1. 剩余 < 7B 触发零填充并跨块写入 (LOG_BLOCK_SIZE - 5)
        let sink = CountingSink {
            buf: vec![0u8; LOG_BLOCK_SIZE - 5],
            writes: 0,
        };
        let mut writer = LogFrameWriter::with_offset(sink, (LOG_BLOCK_SIZE - 5) as u64);
        writer.add_record(b"after-zero-pad").expect("zero pad");
        assert_eq!(writer.inner().writes, 1);

        // 2. 剩余 ~100B 触发 First + Last 跨块分片与 > 64 KiB 记录 First + Middle + Last
        let sink2 = CountingSink {
            buf: vec![0u8; LOG_BLOCK_SIZE - 100],
            writes: 0,
        };
        let mut writer2 = LogFrameWriter::with_offset(sink2, (LOG_BLOCK_SIZE - 100) as u64);
        let cross_payload = vec![0xA5u8; 300];
        writer2.add_record(&cross_payload).expect("first+last");
        assert_eq!(writer2.inner().writes, 1);

        let big_payload = vec![0x3Cu8; LOG_BLOCK_SIZE * 2 + 500];
        writer2.add_record(&big_payload).expect("first+middle+last");
        assert_eq!(writer2.inner().writes, 2);

        // 3. 完整块校验 LogFrameReader 无损还原
        let mut full_buf = Vec::new();
        let mut fw = LogFrameWriter::new(&mut full_buf);
        let filler = vec![0x11u8; LOG_BLOCK_SIZE - 100 - LOG_HEADER_SIZE];
        fw.add_record(&filler).expect("filler");
        let cs = CountingSink {
            buf: full_buf,
            writes: 0,
        };
        let mut fw2 = LogFrameWriter::with_offset(cs, (LOG_BLOCK_SIZE - 100) as u64);
        fw2.add_record(&cross_payload).expect("cross");
        fw2.add_record(&big_payload).expect("big");
        assert_eq!(fw2.inner().writes, 2);

        let cs_done = fw2.into_inner();
        let mut rd = LogFrameReader::new(cs_done.buf.as_slice());
        assert_eq!(rd.read_record().unwrap(), ReadFrameOutcome::Record(filler));
        assert_eq!(
            rd.read_record().unwrap(),
            ReadFrameOutcome::Record(cross_payload)
        );
        assert_eq!(
            rd.read_record().unwrap(),
            ReadFrameOutcome::Record(big_payload)
        );
        assert_eq!(rd.read_record().unwrap(), ReadFrameOutcome::Eof);
    }
}
