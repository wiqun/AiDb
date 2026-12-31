//! 块查询键前缀压缩复用缓冲 (`KeyScratch`).

pub(super) enum KeyScratch {
    Stack([u8; 64], usize),
    Heap(Vec<u8>),
}

impl KeyScratch {
    #[inline]
    pub(super) fn new() -> Self {
        Self::Stack([0u8; 64], 0)
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Stack(_, n) => *n,
            Self::Heap(v) => v.len(),
        }
    }

    #[inline]
    pub(super) fn truncate(&mut self, len: usize) {
        match self {
            Self::Stack(_, n) => *n = (*n).min(len),
            Self::Heap(v) => v.truncate(len),
        }
    }

    #[inline]
    pub(super) fn extend_from_slice(&mut self, data: &[u8]) {
        match self {
            Self::Stack(buf, n) => {
                let next = *n + data.len();
                if next <= buf.len() {
                    buf[*n..next].copy_from_slice(data);
                    *n = next;
                } else {
                    let mut v = Vec::with_capacity(next);
                    v.extend_from_slice(&buf[..*n]);
                    v.extend_from_slice(data);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.extend_from_slice(data),
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Stack(buf, n) => &buf[..*n],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Stack(buf, n) => &mut buf[..*n],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }
}
