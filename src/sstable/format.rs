//! SSTable 物理格式基元: `BlockHandle`, 48B `Footer`, 统一 5B Trailer 与块级压缩/校验.

use bytes::Bytes;

use crate::common::{
    CompressionType, Error, RandomAccessFile, Result, WritableFile, decode_varint64,
    encode_varint64, masked_crc32c,
};

/// 块尾 5B Trailer 长度: `[compression_type: 1B][masked_crc32c: 4B LE]`.
pub const BLOCK_TRAILER_SIZE: usize = 5;

/// 48B 固定 `Footer` 编码长度.
pub const FOOTER_ENCODED_LENGTH: usize = 48;

/// `Footer` 末尾 8B 魔数 (`b"AIDBSST1"`).
pub const SST_MAGIC: u64 = u64::from_le_bytes(*b"AIDBSST1");

const FOOTER_HANDLES_MAX_LEN: usize = 36;

/// 物理块偏移与逻辑载荷长度 (不含 5B Trailer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockHandle {
    pub offset: u64,
    pub size: u64,
}

impl BlockHandle {
    pub const fn new(offset: u64, size: u64) -> Self {
        Self { offset, size }
    }

    /// 块在文件中的物理总字节数 (`size + 5`).
    #[inline]
    pub const fn total_disk_size(&self) -> u64 {
        self.size + BLOCK_TRAILER_SIZE as u64
    }

    /// 将 `offset` 与 `size` 以 `varint64` 追加编码至 `buf`.
    pub fn encode_to(&self, buf: &mut Vec<u8>) {
        encode_varint64(buf, self.offset);
        encode_varint64(buf, self.size);
    }

    /// 从切片起始位置解码 `BlockHandle`, 返回 `(handle, consumed)`.
    pub fn decode_from(input: &[u8]) -> Result<(Self, usize)> {
        let (offset, n1) = decode_varint64(input)?;
        let (size, n2) = decode_varint64(&input[n1..])?;
        Ok((Self { offset, size }, n1 + n2))
    }
}

/// 48B SSTable `Footer`: `[handles(36B)][crc32c(4B LE)][magic(8B LE)]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Footer {
    pub metaindex_handle: BlockHandle,
    pub index_handle: BlockHandle,
}

impl Footer {
    /// 编码为固定 48 字节数组.
    pub fn encode(&self) -> Result<[u8; FOOTER_ENCODED_LENGTH]> {
        let mut handles_buf = Vec::with_capacity(FOOTER_HANDLES_MAX_LEN);
        self.metaindex_handle.encode_to(&mut handles_buf);
        self.index_handle.encode_to(&mut handles_buf);
        if handles_buf.len() > FOOTER_HANDLES_MAX_LEN {
            return Err(Error::InvalidState("footer handles exceed 36 bytes".into()));
        }

        let mut out = [0u8; FOOTER_ENCODED_LENGTH];
        out[..handles_buf.len()].copy_from_slice(&handles_buf);
        let crc = masked_crc32c(&out[..FOOTER_HANDLES_MAX_LEN]);
        out[FOOTER_HANDLES_MAX_LEN..40].copy_from_slice(&crc.to_le_bytes());
        out[40..48].copy_from_slice(&SST_MAGIC.to_le_bytes());
        Ok(out)
    }

    /// 从至少 48 字节的切片解码并校验 `Footer` (先校验 Magic, 再校验 CRC32C).
    pub fn decode(data: &[u8]) -> Result<Self> {
        if data.len() < FOOTER_ENCODED_LENGTH {
            return Err(Error::Corruption(format!(
                "footer too short: {} < {FOOTER_ENCODED_LENGTH}",
                data.len()
            )));
        }
        let slice = &data[data.len() - FOOTER_ENCODED_LENGTH..];
        let magic_bytes: [u8; 8] = slice[40..48]
            .try_into()
            .map_err(|_| Error::Corruption("footer magic slice error".into()))?;
        let magic = u64::from_le_bytes(magic_bytes);
        if magic != SST_MAGIC {
            return Err(Error::Corruption(format!(
                "invalid SSTable magic: {magic:#x}"
            )));
        }

        let crc_bytes: [u8; 4] = slice[36..40]
            .try_into()
            .map_err(|_| Error::Corruption("footer crc slice error".into()))?;
        let stored_crc = u32::from_le_bytes(crc_bytes);
        let computed_crc = masked_crc32c(&slice[..FOOTER_HANDLES_MAX_LEN]);
        if stored_crc != computed_crc {
            return Err(Error::Corruption(format!(
                "footer checksum mismatch: stored {stored_crc:#x}, computed {computed_crc:#x}"
            )));
        }

        let (metaindex_handle, n1) = BlockHandle::decode_from(&slice[..FOOTER_HANDLES_MAX_LEN])?;
        let (index_handle, _) = BlockHandle::decode_from(&slice[n1..FOOTER_HANDLES_MAX_LEN])?;
        Ok(Self {
            metaindex_handle,
            index_handle,
        })
    }
}

/// 将原始块载荷按 `compression` 压缩并附加统一 5B Trailer 追加写入 `out` (复用 `compress_buf`).
///
/// 若压缩后长度未小于原始长度, 自动回退为 `CompressionType::None`.
pub(crate) fn append_encoded_block(
    raw: &[u8],
    compression: CompressionType,
    compress_buf: &mut Vec<u8>,
    out: &mut Vec<u8>,
    offset: u64,
) -> Result<(BlockHandle, CompressionType)> {
    compression.validate_supported()?;
    let (actual_comp, comp_len) = compress_into_buf(raw, compression, compress_buf)?;
    let payload: &[u8] = if actual_comp == CompressionType::None {
        raw
    } else {
        &compress_buf[..comp_len]
    };

    let frame_start = out.len();
    out.reserve(payload.len() + BLOCK_TRAILER_SIZE);
    out.extend_from_slice(payload);
    out.push(actual_comp as u8);
    let crc = masked_crc32c(&out[frame_start..frame_start + payload.len() + 1]);
    out.extend_from_slice(&crc.to_le_bytes());

    Ok((BlockHandle::new(offset, payload.len() as u64), actual_comp))
}

/// 将原始块载荷按 `compression` 压缩并附加统一 5B Trailer 写入 `writer`.
///
/// 若压缩后长度未小于原始长度, 自动回退为 `CompressionType::None`.
pub fn write_block(
    writer: &mut dyn WritableFile,
    offset: u64,
    raw: &[u8],
    compression: CompressionType,
) -> Result<(BlockHandle, CompressionType)> {
    let mut compress_buf = Vec::new();
    let mut frame = Vec::with_capacity(raw.len() + BLOCK_TRAILER_SIZE);
    let res = append_encoded_block(raw, compression, &mut compress_buf, &mut frame, offset)?;
    writer.write_all(&frame)?;
    Ok(res)
}

/// 从已读取的 `[payload || 5B Trailer]` 切片先验 CRC32C 再解压.
pub(crate) fn decode_raw_block(
    raw_with_trailer: &[u8],
    offset: u64,
    verify_checksums: bool,
) -> Result<Bytes> {
    if raw_with_trailer.len() < BLOCK_TRAILER_SIZE {
        return Err(Error::Corruption("block shorter than 5B trailer".into()));
    }
    let payload_len = raw_with_trailer.len() - BLOCK_TRAILER_SIZE;
    let comp_byte = raw_with_trailer[payload_len];
    if verify_checksums {
        let crc_bytes: [u8; 4] = raw_with_trailer[payload_len + 1..]
            .try_into()
            .map_err(|_| Error::Corruption("block trailer crc slice error".into()))?;
        let stored_crc = u32::from_le_bytes(crc_bytes);
        let computed_crc = masked_crc32c(&raw_with_trailer[..payload_len + 1]);
        if stored_crc != computed_crc {
            return Err(Error::Corruption(format!(
                "block checksum mismatch at offset {offset}: stored {stored_crc:#x}, computed {computed_crc:#x}"
            )));
        }
    }

    let compression = decode_compression_type(comp_byte)?;
    decompress_payload(&raw_with_trailer[..payload_len], compression)
}

/// 计算 `[payload || 5B Trailer]` 物理读长度并检查 `usize` 上界.
#[inline]
pub(crate) fn checked_block_total_len(handle: BlockHandle) -> Result<usize> {
    let payload_len = usize::try_from(handle.size)
        .map_err(|_| Error::Corruption("block size exceeds usize".into()))?;
    payload_len
        .checked_add(BLOCK_TRAILER_SIZE)
        .ok_or_else(|| Error::Corruption("block total size overflow".into()))
}

/// 从已读 `Bytes` 块帧校验并解压: 未压缩载荷直接零拷贝切片复用底层缓冲.
pub(crate) fn decode_raw_block_owned(
    raw_with_trailer: Bytes,
    offset: u64,
    verify_checksums: bool,
) -> Result<Bytes> {
    if raw_with_trailer.len() < BLOCK_TRAILER_SIZE {
        return Err(Error::Corruption("block shorter than 5B trailer".into()));
    }
    let payload_len = raw_with_trailer.len() - BLOCK_TRAILER_SIZE;
    let comp_byte = raw_with_trailer[payload_len];
    if verify_checksums {
        let crc_bytes: [u8; 4] = raw_with_trailer[payload_len + 1..]
            .try_into()
            .map_err(|_| Error::Corruption("block trailer crc slice error".into()))?;
        let stored_crc = u32::from_le_bytes(crc_bytes);
        let computed_crc = masked_crc32c(&raw_with_trailer[..payload_len + 1]);
        if stored_crc != computed_crc {
            return Err(Error::Corruption(format!(
                "block checksum mismatch at offset {offset}: stored {stored_crc:#x}, computed {computed_crc:#x}"
            )));
        }
    }
    let compression = decode_compression_type(comp_byte)?;
    if compression == CompressionType::None {
        return Ok(raw_with_trailer.slice(0..payload_len));
    }
    decompress_payload(&raw_with_trailer[..payload_len], compression)
}

/// 从 `file` 读取指定 `handle` 的块: 先验 CRC32C 再解压.
pub fn read_block(
    file: &dyn RandomAccessFile,
    handle: BlockHandle,
    verify_checksums: bool,
) -> Result<Bytes> {
    let payload_len = usize::try_from(handle.size)
        .map_err(|_| Error::Corruption("block size exceeds usize".into()))?;
    let total_len = payload_len
        .checked_add(BLOCK_TRAILER_SIZE)
        .ok_or_else(|| Error::Corruption("block total size overflow".into()))?;

    const STACK_BLOCK_LIMIT: usize = 8192;
    if total_len <= STACK_BLOCK_LIMIT {
        let mut stack_buf = [0u8; STACK_BLOCK_LIMIT];
        file.read_exact_at(handle.offset, &mut stack_buf[..total_len])?;
        return decode_raw_block(&stack_buf[..total_len], handle.offset, verify_checksums);
    }
    let mut raw_buf = vec![0u8; total_len];
    file.read_exact_at(handle.offset, &mut raw_buf)?;
    decode_raw_block(&raw_buf, handle.offset, verify_checksums)
}

fn decode_compression_type(byte: u8) -> Result<CompressionType> {
    match byte {
        0 => Ok(CompressionType::None),
        1 => Ok(CompressionType::Lz4),
        2 => Ok(CompressionType::Snappy),
        3 => Ok(CompressionType::Zstd),
        _ => Err(Error::Corruption(format!(
            "unknown block compression type: {byte}"
        ))),
    }
}

fn compress_into_buf(
    raw: &[u8],
    compression: CompressionType,
    out: &mut Vec<u8>,
) -> Result<(CompressionType, usize)> {
    if compression == CompressionType::None || raw.is_empty() {
        return Ok((CompressionType::None, 0));
    }
    match compression {
        CompressionType::None => Ok((CompressionType::None, 0)),
        CompressionType::Lz4 => {
            let raw_len = u32::try_from(raw.len())
                .map_err(|_| Error::InvalidArgument("block exceeds u32::MAX for lz4".into()))?;
            let max_out = lz4_flex::block::get_maximum_output_size(raw.len());
            let needed = 4 + max_out;
            if out.len() < needed {
                out.resize(needed, 0);
            }
            out[..4].copy_from_slice(&raw_len.to_le_bytes());
            let written = lz4_flex::block::compress_into(raw, &mut out[4..needed])
                .map_err(|e| Error::InvalidState(format!("lz4 compress failed: {e}")))?;
            let total = 4 + written;
            if total < raw.len() {
                Ok((CompressionType::Lz4, total))
            } else {
                Ok((CompressionType::None, 0))
            }
        }
        CompressionType::Snappy => {
            let compressed = snap::raw::Encoder::new()
                .compress_vec(raw)
                .map_err(|e| Error::InvalidState(format!("snappy compress failed: {e}")))?;
            if compressed.len() < raw.len() {
                let len = compressed.len();
                *out = compressed;
                Ok((CompressionType::Snappy, len))
            } else {
                Ok((CompressionType::None, 0))
            }
        }
        CompressionType::Zstd => {
            #[cfg(feature = "zstd")]
            {
                let len = compress_zstd_into(raw, out)?;
                if len < raw.len() {
                    Ok((CompressionType::Zstd, len))
                } else {
                    out.clear();
                    Ok((CompressionType::None, 0))
                }
            }
            #[cfg(not(feature = "zstd"))]
            {
                Err(Error::InvalidArgument(
                    "CompressionType::Zstd requires cargo feature `zstd`".into(),
                ))
            }
        }
    }
}

fn decompress_payload(payload: &[u8], compression: CompressionType) -> Result<Bytes> {
    match compression {
        CompressionType::None => Ok(Bytes::copy_from_slice(payload)),
        CompressionType::Lz4 => lz4_flex::block::decompress_size_prepended(payload)
            .map(Bytes::from)
            .map_err(|e| Error::Corruption(format!("lz4 decompress failed: {e}"))),
        CompressionType::Snappy => snap::raw::Decoder::new()
            .decompress_vec(payload)
            .map(Bytes::from)
            .map_err(|e| Error::Corruption(format!("snappy decompress failed: {e}"))),
        CompressionType::Zstd => decompress_zstd(payload),
    }
}

#[cfg(feature = "zstd")]
const ZSTD_COMPRESSION_LEVEL: i32 = 3;

#[cfg(feature = "zstd")]
thread_local! {
    static ZSTD_COMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { std::cell::RefCell::new(None) };
    static ZSTD_DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "zstd")]
fn with_zstd_compressor<T>(
    f: impl FnOnce(&mut zstd::bulk::Compressor<'static>) -> Result<T>,
) -> Result<T> {
    ZSTD_COMPRESSOR
        .try_with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(
                    zstd::bulk::Compressor::new(ZSTD_COMPRESSION_LEVEL)
                        .map_err(|e| Error::InvalidState(format!("zstd compress failed: {e}")))?,
                );
            }
            let compressor = slot
                .as_mut()
                .ok_or_else(|| Error::InvalidState("zstd compressor unavailable".into()))?;
            f(compressor)
        })
        .map_err(|_| Error::InvalidState("zstd thread-local compressor unavailable".into()))?
}

#[cfg(feature = "zstd")]
fn with_zstd_decompressor<T>(
    f: impl FnOnce(&mut zstd::bulk::Decompressor<'static>) -> Result<T>,
) -> Result<T> {
    ZSTD_DECOMPRESSOR
        .try_with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(
                    zstd::bulk::Decompressor::new()
                        .map_err(|e| Error::Corruption(format!("zstd decompress failed: {e}")))?,
                );
            }
            let decompressor = slot
                .as_mut()
                .ok_or_else(|| Error::Corruption("zstd decompressor unavailable".into()))?;
            f(decompressor)
        })
        .map_err(|_| Error::Corruption("zstd thread-local decompressor unavailable".into()))?
}

#[cfg(feature = "zstd")]
fn compress_zstd_into(raw: &[u8], out: &mut Vec<u8>) -> Result<usize> {
    let bound = zstd::zstd_safe::compress_bound(raw.len());
    out.clear();
    if out.capacity() < bound {
        out.reserve(bound);
    }
    with_zstd_compressor(|compressor| {
        compressor
            .compress_to_buffer(raw, out)
            .map_err(|e| Error::InvalidState(format!("zstd compress failed: {e}")))
    })
}

#[cfg(feature = "zstd")]
fn decompress_zstd(payload: &[u8]) -> Result<Bytes> {
    if let Ok(Some(size)) = zstd::zstd_safe::get_frame_content_size(payload) {
        let capacity = usize::try_from(size)
            .map_err(|_| Error::Corruption("zstd content size exceeds usize".into()))?;
        if capacity > isize::MAX as usize {
            return Err(Error::Corruption("zstd content size too large".into()));
        }
        let mut out = Vec::new();
        out.try_reserve_exact(capacity)
            .map_err(|e| Error::Corruption(format!("zstd output allocation failed: {e}")))?;
        with_zstd_decompressor(|decompressor| {
            decompressor
                .decompress_to_buffer(payload, &mut out)
                .map_err(|e| Error::Corruption(format!("zstd decompress failed: {e}")))
        })?;
        if out.len() != capacity {
            return Err(Error::Corruption(format!(
                "zstd decompressed size mismatch: expected {capacity}, got {}",
                out.len()
            )));
        }
        return Ok(Bytes::from(out));
    }

    // 兼容不含 content size 的外部 zstd 帧: 用无 128 KiB BufReader 预分配的缓冲解码器.
    let mut decoder = zstd::stream::read::Decoder::with_buffer(payload)
        .map_err(|e| Error::Corruption(format!("zstd decompress failed: {e}")))?;
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut out)
        .map_err(|e| Error::Corruption(format!("zstd decompress failed: {e}")))?;
    Ok(Bytes::from(out))
}

#[cfg(not(feature = "zstd"))]
fn decompress_zstd(_payload: &[u8]) -> Result<Bytes> {
    Err(Error::InvalidArgument(
        "CompressionType::Zstd requires cargo feature `zstd`".into(),
    ))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::common::{FileSystem, PosixFs};

    #[test]
    fn footer_roundtrip_and_corruption() {
        let footer = Footer {
            metaindex_handle: BlockHandle::new(128, 64),
            index_handle: BlockHandle::new(512, 2048),
        };
        let encoded = footer.encode().expect("encode footer");
        assert_eq!(encoded.len(), FOOTER_ENCODED_LENGTH);
        let decoded = Footer::decode(&encoded).expect("decode footer");
        assert_eq!(decoded, footer);

        // 篡改载荷字节
        let mut bad_payload = encoded;
        bad_payload[0] ^= 0x01;
        assert!(matches!(
            Footer::decode(&bad_payload),
            Err(Error::Corruption(_))
        ));

        // 篡改 CRC 字节
        let mut bad_crc = encoded;
        bad_crc[37] ^= 0xff;
        assert!(matches!(
            Footer::decode(&bad_crc),
            Err(Error::Corruption(_))
        ));

        // 篡改 Magic 字节
        let mut bad_magic = encoded;
        bad_magic[47] ^= 0x01;
        assert!(matches!(
            Footer::decode(&bad_magic),
            Err(Error::Corruption(_))
        ));

        // 截断长度
        assert!(matches!(
            Footer::decode(&encoded[..47]),
            Err(Error::Corruption(_))
        ));
    }

    fn roundtrip_compression(comp: CompressionType) {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("block.sst");
        let fs = PosixFs;
        let payload = vec![b'A'; 4096];

        let handle = {
            let mut w = fs.create_writable(&path).expect("open writable");
            let (h, actual) = write_block(w.as_mut(), 0, &payload, comp).expect("write block");
            assert_eq!(actual, comp);
            w.sync_all().expect("sync");
            h
        };

        let rf = fs.open_random_access(&path).expect("open ra");
        let read_back = read_block(rf.as_ref(), handle, true).expect("read block");
        assert_eq!(read_back.as_ref(), payload.as_slice());
    }

    #[test]
    fn owned_block_decode_is_zero_copy_for_uncompressed_and_checks_crc() {
        let payload = vec![b'A'; 2048];
        let mut uncompressed = Vec::new();
        let mut comp_buf = Vec::new();
        let (handle, actual) = append_encoded_block(
            &payload,
            CompressionType::None,
            &mut comp_buf,
            &mut uncompressed,
            0,
        )
        .expect("encode none");
        assert_eq!(actual, CompressionType::None);
        assert_eq!(handle.size as usize, payload.len());
        let raw = Bytes::from(uncompressed);
        let decoded = decode_raw_block_owned(raw.clone(), 0, true).expect("decode none");
        assert_eq!(decoded.as_ref(), payload.as_slice());
        assert_eq!(
            decoded.as_ptr(),
            raw.as_ptr(),
            "uncompressed payload must reuse raw Bytes"
        );

        let mut compressed = Vec::new();
        let (_, actual) = append_encoded_block(
            &payload,
            CompressionType::Lz4,
            &mut comp_buf,
            &mut compressed,
            0,
        )
        .expect("encode lz4");
        assert_eq!(actual, CompressionType::Lz4);
        let decoded_lz4 =
            decode_raw_block_owned(Bytes::from(compressed.clone()), 0, true).expect("decode lz4");
        assert_eq!(decoded_lz4.as_ref(), payload.as_slice());

        let mut corrupted = compressed;
        corrupted[0] ^= 0xff;
        assert!(matches!(
            decode_raw_block_owned(Bytes::from(corrupted), 0, true),
            Err(Error::Corruption(_))
        ));
    }

    #[test]
    fn block_trailer_checksum_before_decompress() {
        roundtrip_compression(CompressionType::None);
        roundtrip_compression(CompressionType::Lz4);
        roundtrip_compression(CompressionType::Snappy);

        // 验证先验校验再解压: 构造损坏的 Lz4 载荷 (故意将解压长度前缀改为 2GB)
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("corrupt.sst");
        let fs = PosixFs;
        let payload = vec![b'Z'; 1024];
        let handle = {
            let mut w = fs.create_writable(&path).expect("open writable");
            let (h, _) = write_block(w.as_mut(), 0, &payload, CompressionType::Lz4).expect("write");
            w.sync_all().expect("sync");
            h
        };

        let mut bytes = std::fs::read(&path).expect("read raw");
        // 破坏压缩流 body 为非法超长 literal 头, 使解压器一旦执行就会触发 lz4 decompress failed
        let payload_len = handle.size as usize;
        bytes[4..payload_len].fill(0xf0);
        std::fs::write(&path, &bytes).expect("write corrupt");

        let rf = fs.open_random_access(Path::new(&path)).expect("open ra");
        let err = read_block(rf.as_ref(), handle, true).expect_err("must fail crc");
        assert!(matches!(err, Error::Corruption(msg) if msg.contains("checksum mismatch")));

        // 跳过校验则会进入解压器并报 lz4 decompress failed (而非 checksum mismatch)
        let err_skip = read_block(rf.as_ref(), handle, false).expect_err("must fail lz4");
        assert!(matches!(err_skip, Error::Corruption(msg) if msg.contains("lz4")));
    }

    #[test]
    fn compression_fallback_to_none() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("incompressible.sst");
        let fs = PosixFs;
        let incompressible: Vec<u8> = (0..256).map(|i| (i as u8).wrapping_mul(73)).collect();

        let mut w = fs.create_writable(&path).expect("open writable");
        let (handle, actual) =
            write_block(w.as_mut(), 0, &incompressible, CompressionType::Lz4).expect("write");
        assert_eq!(actual, CompressionType::None);
        assert_eq!(handle.size, incompressible.len() as u64);
        w.sync_all().expect("sync");

        let rf = fs.open_random_access(&path).expect("open ra");
        let out = read_block(rf.as_ref(), handle, true).expect("read");
        assert_eq!(out.as_ref(), incompressible.as_slice());
    }

    #[test]
    fn zstd_feature_gate() {
        #[cfg(not(feature = "zstd"))]
        assert!(matches!(
            CompressionType::Zstd.validate_supported(),
            Err(Error::InvalidArgument(_))
        ));

        #[cfg(feature = "zstd")]
        {
            CompressionType::Zstd
                .validate_supported()
                .expect("zstd supported");
            roundtrip_compression(CompressionType::Zstd);
        }
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_bulk_roundtrip_reuse_unknown_size_and_corruption() {
        let mut comp_buf = Vec::new();
        let payloads = [
            vec![b'A'; 1024],
            (0..8192).map(|i| (i % 251) as u8).collect(),
            vec![b'B'; 65536],
        ];
        for payload in payloads {
            let (comp, len) = compress_into_buf(&payload, CompressionType::Zstd, &mut comp_buf)
                .expect("compress zstd");
            assert_eq!(comp, CompressionType::Zstd);
            assert!(len < payload.len());
            for _ in 0..3 {
                let decoded = decompress_payload(&comp_buf[..len], CompressionType::Zstd)
                    .expect("decode zstd");
                assert_eq!(decoded.as_ref(), payload.as_slice());
            }
        }

        // 不含 content size 的流式帧走兼容回退路径
        let payload = vec![b'C'; 4096];
        let mut frame = Vec::new();
        {
            let mut encoder = zstd::stream::write::Encoder::new(&mut frame, 3).expect("encoder");
            encoder
                .include_contentsize(false)
                .expect("disable content size");
            std::io::Write::write_all(&mut encoder, &payload).expect("write frame");
            encoder.finish().expect("finish frame");
        }
        assert!(matches!(
            zstd::zstd_safe::get_frame_content_size(&frame),
            Ok(None) | Err(_)
        ));
        let decoded =
            decompress_payload(&frame, CompressionType::Zstd).expect("decode unknown size");
        assert_eq!(decoded.as_ref(), payload.as_slice());

        assert!(matches!(
            decompress_payload(b"not a zstd frame", CompressionType::Zstd),
            Err(Error::Corruption(_))
        ));
    }
}
