//! 变长整数 (LEB128) 与 Castagnoli CRC32C 掩码校验和基元.

use crate::common::error::{Error, Result};

const CRC_MASK_DELTA: u32 = 0xa282_ead8;

/// 将 `u32` 编码为 LEB128 变长字节追加至 `buf`.
pub fn encode_varint32(buf: &mut Vec<u8>, mut val: u32) {
    while val >= 0x80 {
        buf.push(((val as u8) & 0x7f) | 0x80);
        val >>= 7;
    }
    buf.push(val as u8);
}

/// 从 `input` 起始位置解码 LEB128 `u32`, 返回 `(值, 消耗字节数)`.
#[inline(always)]
pub fn decode_varint32(input: &[u8]) -> Result<(u32, usize)> {
    if let Some(&b) = input.first()
        && b < 0x80
    {
        return Ok((u32::from(b), 1));
    }
    let mut result = 0u32;
    let mut shift = 0u32;
    for (idx, &byte) in input.iter().take(5).enumerate() {
        if byte < 0x80 {
            if shift == 28 && byte > 0x0f {
                return Err(Error::Corruption("varint32 overflow".into()));
            }
            return Ok((result | (u32::from(byte) << shift), idx + 1));
        }
        result |= u32::from(byte & 0x7f) << shift;
        shift += 7;
    }
    if input.len() < 5 {
        Err(Error::Corruption("truncated varint32".into()))
    } else {
        Err(Error::Corruption("varint32 exceeds 5 bytes".into()))
    }
}

/// 将 `u64` 编码为 LEB128 变长字节追加至 `buf`.
pub fn encode_varint64(buf: &mut Vec<u8>, mut val: u64) {
    while val >= 0x80 {
        buf.push(((val as u8) & 0x7f) | 0x80);
        val >>= 7;
    }
    buf.push(val as u8);
}

/// 从 `input` 起始位置解码 LEB128 `u64`, 返回 `(值, 消耗字节数)`.
#[inline(always)]
pub fn decode_varint64(input: &[u8]) -> Result<(u64, usize)> {
    if let Some(&b) = input.first()
        && b < 0x80
    {
        return Ok((u64::from(b), 1));
    }
    let mut result = 0u64;
    let mut shift = 0u32;
    for (idx, &byte) in input.iter().take(10).enumerate() {
        if byte < 0x80 {
            if shift == 63 && byte > 0x01 {
                return Err(Error::Corruption("varint64 overflow".into()));
            }
            return Ok((result | (u64::from(byte) << shift), idx + 1));
        }
        result |= u64::from(byte & 0x7f) << shift;
        shift += 7;
    }
    if input.len() < 10 {
        Err(Error::Corruption("truncated varint64".into()))
    } else {
        Err(Error::Corruption("varint64 exceeds 10 bytes".into()))
    }
}

/// 计算 Castagnoli `CRC32C`.
#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c::crc32c(data)
}

/// 在前序 `CRC32C` 基础上增量计算.
#[inline]
pub fn crc32c_extend(prev: u32, data: &[u8]) -> u32 {
    crc32c::crc32c_append(prev, data)
}

/// 对 `CRC32C` 执行 RocksDB 兼容掩码扰动, 避免校验和自身在嵌套校验时发生对消.
#[inline]
pub fn mask_crc(crc: u32) -> u32 {
    crc.rotate_right(15).wrapping_add(CRC_MASK_DELTA)
}

/// 还原经过 `mask_crc` 扰动的 `CRC32C`.
#[inline]
pub fn unmask_crc(masked: u32) -> u32 {
    masked.wrapping_sub(CRC_MASK_DELTA).rotate_left(15)
}

/// 计算并掩码编码 `CRC32C`.
#[inline]
pub fn masked_crc32c(data: &[u8]) -> u32 {
    mask_crc(crc32c(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint32_and_64_roundtrip_and_errors() {
        let mut buf = Vec::new();
        for v in [0u32, 1, 127, 128, 16384, u32::MAX] {
            buf.clear();
            encode_varint32(&mut buf, v);
            let (decoded, len) = decode_varint32(&buf).unwrap();
            assert_eq!(decoded, v);
            assert_eq!(len, buf.len());
        }
        assert!(matches!(
            decode_varint32(&[0x80]),
            Err(Error::Corruption(_))
        ));
        assert!(matches!(
            decode_varint32(&[0x80, 0x80, 0x80, 0x80, 0x10]),
            Err(Error::Corruption(_))
        ));

        for v in [0u64, 127, 128, 1 << 35, u64::MAX] {
            buf.clear();
            encode_varint64(&mut buf, v);
            let (decoded, len) = decode_varint64(&buf).unwrap();
            assert_eq!(decoded, v);
            assert_eq!(len, buf.len());
        }
        assert!(matches!(
            decode_varint64(&[0x80; 10]),
            Err(Error::Corruption(_))
        ));
    }

    #[test]
    fn crc32c_vector_and_mask_roundtrip() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        let raw = crc32c_extend(crc32c(b"1234"), b"56789");
        assert_eq!(raw, 0xe306_9283);
        assert_eq!(unmask_crc(mask_crc(raw)), raw);
    }
}
