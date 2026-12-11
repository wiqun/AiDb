//! `32 KiB` 分块物理帧 (`LogRecord`) 编解码器, 供 `wal` 与 `manifest` 复用.

use std::io::IoSlice;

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
    fn write_all_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<()> {
        for b in bufs {
            if !b.is_empty() {
                self.write_all(b)?;
            }
        }
        Ok(())
    }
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

    fn write_all_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<()> {
        WritableFile::write_all_vectored(self.as_mut(), bufs)
    }
}

impl LogSink for &mut dyn WritableFile {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        WritableFile::write_all(*self, data)
    }

    fn write_all_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<()> {
        WritableFile::write_all_vectored(*self, bufs)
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

#[derive(Clone, Copy)]
enum FragSeg {
    Hdr(usize),
    Pad(usize),
    Data(usize, usize, usize),
}

/// `32 KiB` 分块物理帧写入器.
pub struct LogFrameWriter<W: LogSink> {
    sink: W,
    block_offset: usize,
    total_written: u64,
    scratch: Vec<u8>,
    frag_hdrs: Vec<[u8; LOG_HEADER_SIZE]>,
    frag_segs: Vec<FragSeg>,
}

impl<W: LogSink> LogFrameWriter<W> {
    pub fn new(sink: W) -> Self {
        Self {
            sink,
            block_offset: 0,
            total_written: 0,
            scratch: Vec::new(),
            frag_hdrs: Vec::new(),
            frag_segs: Vec::new(),
        }
    }

    pub fn with_offset(sink: W, initial_offset: u64) -> Self {
        let block_offset = (initial_offset % LOG_BLOCK_SIZE as u64) as usize;
        Self {
            sink,
            block_offset,
            total_written: initial_offset,
            scratch: Vec::new(),
            frag_hdrs: Vec::new(),
            frag_segs: Vec::new(),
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

    /// 零拷贝写出多段拼接逻辑记录: 小帧栈合并, 大帧或跨块自动分片并经 `write_all_vectored` 一次提交.
    pub fn add_record_slices(&mut self, slices: &[&[u8]]) -> Result<usize> {
        let total_len: usize = slices.iter().map(|s| s.len()).sum();
        let leftover = LOG_BLOCK_SIZE - self.block_offset;
        if leftover >= LOG_HEADER_SIZE && total_len <= leftover - LOG_HEADER_SIZE {
            return self.emit_single_full_slices(slices, total_len);
        }
        self.emit_fragmented_slices(slices, total_len)
    }

    fn emit_single_full_slices(&mut self, slices: &[&[u8]], total_len: usize) -> Result<usize> {
        const COALESCE_LIMIT: usize = 16 * 1024;
        let len_u16 = u16::try_from(total_len)
            .map_err(|_| Error::InvalidArgument("log fragment exceeds u16::MAX".into()))?;
        let written = LOG_HEADER_SIZE + total_len;
        if written <= COALESCE_LIMIT {
            self.scratch.clear();
            self.scratch.reserve(written);
            self.scratch.resize(4, 0);
            self.scratch.extend_from_slice(&len_u16.to_le_bytes());
            self.scratch.push(RecordType::Full as u8);
            for s in slices {
                self.scratch.extend_from_slice(s);
            }
            let crc = mask_crc(crc32c(&self.scratch[6..written]));
            self.scratch[..4].copy_from_slice(&crc.to_le_bytes());
            self.sink.write_all(&self.scratch[..written])?;
        } else {
            let mut crc = crc32c(&[RecordType::Full as u8]);
            for s in slices {
                crc = crc32c::crc32c_append(crc, s);
            }
            let mut hdr = [0u8; LOG_HEADER_SIZE];
            hdr[..4].copy_from_slice(&mask_crc(crc).to_le_bytes());
            hdr[4..6].copy_from_slice(&len_u16.to_le_bytes());
            hdr[6] = RecordType::Full as u8;
            if slices.len() <= 16 {
                let mut iov = [IoSlice::new(&[]); 17];
                iov[0] = IoSlice::new(&hdr);
                let mut n = 1usize;
                for s in slices {
                    if !s.is_empty() {
                        iov[n] = IoSlice::new(s);
                        n += 1;
                    }
                }
                self.sink.write_all_vectored(&iov[..n])?;
            } else {
                let mut iov = Vec::with_capacity(slices.len() + 1);
                iov.push(IoSlice::new(&hdr));
                for s in slices {
                    if !s.is_empty() {
                        iov.push(IoSlice::new(s));
                    }
                }
                self.sink.write_all_vectored(&iov)?;
            }
        }
        self.block_offset += written;
        self.total_written += written as u64;
        Ok(written)
    }

    fn emit_fragmented_slices(&mut self, slices: &[&[u8]], total_len: usize) -> Result<usize> {
        let (cur_offset, total_disk_bytes) = self.plan_fragments(slices, total_len)?;
        write_planned_fragments(&mut self.sink, &self.frag_hdrs, &self.frag_segs, slices)?;
        self.block_offset = cur_offset;
        self.total_written += total_disk_bytes as u64;
        Ok(total_disk_bytes)
    }

    fn plan_fragments(&mut self, slices: &[&[u8]], total_len: usize) -> Result<(usize, usize)> {
        self.frag_hdrs.clear();
        self.frag_segs.clear();
        let mut cur_offset = self.block_offset;
        let mut remaining = total_len;
        let mut s_idx = 0usize;
        let mut s_off = 0usize;
        let mut is_first = true;
        let mut total_disk_bytes = 0usize;

        loop {
            let cur_leftover = LOG_BLOCK_SIZE - cur_offset;
            if cur_leftover < LOG_HEADER_SIZE {
                if cur_leftover > 0 {
                    self.frag_segs.push(FragSeg::Pad(cur_leftover));
                    total_disk_bytes += cur_leftover;
                }
                cur_offset = 0;
            }
            let avail = LOG_BLOCK_SIZE - cur_offset - LOG_HEADER_SIZE;
            let frag_len = remaining.min(avail);
            let is_end = frag_len == remaining;
            let rec_type = match (is_first, is_end) {
                (true, true) => RecordType::Full,
                (true, false) => RecordType::First,
                (false, true) => RecordType::Last,
                (false, false) => RecordType::Middle,
            };
            let len_u16 = u16::try_from(frag_len)
                .map_err(|_| Error::InvalidArgument("log fragment exceeds u16::MAX".into()))?;
            let hdr_idx = self.frag_hdrs.len();
            self.frag_hdrs.push([0u8; LOG_HEADER_SIZE]);
            self.frag_segs.push(FragSeg::Hdr(hdr_idx));

            let mut crc = crc32c(&[rec_type as u8]);
            let mut left_in_frag = frag_len;
            while left_in_frag > 0 {
                let cur_slice = slices[s_idx];
                let avail_in_slice = cur_slice.len() - s_off;
                if avail_in_slice == 0 {
                    s_idx += 1;
                    s_off = 0;
                    continue;
                }
                let take = left_in_frag.min(avail_in_slice);
                let end = s_off + take;
                crc = crc32c::crc32c_append(crc, &cur_slice[s_off..end]);
                self.frag_segs.push(FragSeg::Data(s_idx, s_off, end));
                s_off = end;
                left_in_frag -= take;
                if s_off == cur_slice.len() {
                    s_idx += 1;
                    s_off = 0;
                }
            }

            let hdr = &mut self.frag_hdrs[hdr_idx];
            hdr[..4].copy_from_slice(&mask_crc(crc).to_le_bytes());
            hdr[4..6].copy_from_slice(&len_u16.to_le_bytes());
            hdr[6] = rec_type as u8;

            let phys = LOG_HEADER_SIZE + frag_len;
            total_disk_bytes += phys;
            cur_offset += phys;
            remaining -= frag_len;
            is_first = false;
            if remaining == 0 {
                break;
            }
        }
        Ok((cur_offset, total_disk_bytes))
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

fn write_planned_fragments<W: LogSink>(
    sink: &mut W,
    frag_hdrs: &[[u8; LOG_HEADER_SIZE]],
    frag_segs: &[FragSeg],
    slices: &[&[u8]],
) -> Result<()> {
    static ZERO_PAD: [u8; LOG_HEADER_SIZE] = [0u8; LOG_HEADER_SIZE];
    let to_ioslice = |seg: FragSeg| -> IoSlice<'_> {
        match seg {
            FragSeg::Hdr(i) => IoSlice::new(&frag_hdrs[i]),
            FragSeg::Pad(n) => IoSlice::new(&ZERO_PAD[..n]),
            FragSeg::Data(si, st, en) => IoSlice::new(&slices[si][st..en]),
        }
    };
    if frag_segs.len() <= 32 {
        let mut iov = [IoSlice::new(&[]); 32];
        for (i, &seg) in frag_segs.iter().enumerate() {
            iov[i] = to_ioslice(seg);
        }
        return sink.write_all_vectored(&iov[..frag_segs.len()]);
    }
    let iov: Vec<IoSlice<'_>> = frag_segs.iter().copied().map(to_ioslice).collect();
    sink.write_all_vectored(&iov)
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
#[path = "log_frame_tests.rs"]
mod tests;
