//! `DB` 级公共句柄, 资源注入与外部导入配置类型.

use std::ops::Deref;
use std::sync::Arc;

use bytes::Bytes;

use crate::cache::{BlockCache, TableCache, WriteBufferManager};
use crate::common::ColumnFamilyOptions;

/// 打开或创建 `ColumnFamily` 的描述符.
#[derive(Debug, Clone)]
pub struct ColumnFamilyDescriptor {
    pub name: String,
    pub options: ColumnFamilyOptions,
}

impl ColumnFamilyDescriptor {
    pub fn new(name: impl Into<String>, options: ColumnFamilyOptions) -> Self {
        Self {
            name: name.into(),
            options,
        }
    }
}

/// 逻辑 `ColumnFamily` 只读句柄.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ColumnFamilyHandle {
    cf_id: u32,
    name: String,
}

impl ColumnFamilyHandle {
    pub(crate) fn new(cf_id: u32, name: String) -> Self {
        Self { cf_id, name }
    }

    pub fn id(&self) -> u32 {
        self.cf_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// 多 `DB` 实例按需共享或隔离的显式资源注入包.
#[derive(Clone, Default)]
pub struct DBSharedResources {
    pub block_cache: Option<Arc<BlockCache>>,
    pub table_cache: Option<Arc<TableCache>>,
    pub write_buffer_manager: Option<Arc<WriteBufferManager>>,
}

/// `ingest_external_file` 外部 SST 导入选项.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestExternalFileOptions {
    pub move_files: bool,
    pub allow_global_seqno: bool,
    pub allow_blocking_flush: bool,
}

impl Default for IngestExternalFileOptions {
    fn default() -> Self {
        Self {
            move_files: false,
            allow_global_seqno: true,
            allow_blocking_flush: true,
        }
    }
}

/// 零拷贝只读返回值包装 (`get_pinned`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnableSlice(pub Bytes);

impl PinnableSlice {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }

    pub fn into_bytes(self) -> Bytes {
        self.0
    }

    pub fn to_vec(&self) -> Vec<u8> {
        self.0.to_vec()
    }
}

impl Deref for PinnableSlice {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}

impl AsRef<[u8]> for PinnableSlice {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}
