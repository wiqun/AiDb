//! 核心存储契约 Trait (`KvEngine`, `KvSnapshot`, `KvIterator`, `ExternalSstWriter`).

use std::path::{Path, PathBuf};

use bytes::Bytes;

use crate::contract::types::{
    CfSpec, ContractIngestOptions, ContractReadOptions, ContractResult, ContractWriteBatch,
    ContractWriteOptions, DiskLayout, EngineConfig, EngineStatsSnapshot, SharedResourceConfig,
};

/// 双向只读有序迭代器契约.
pub trait KvIterator {
    fn valid(&self) -> bool;
    fn seek_to_first(&mut self);
    fn seek_to_last(&mut self);
    fn seek(&mut self, target: &[u8]);
    fn seek_for_prev(&mut self, target: &[u8]);
    fn next(&mut self);
    fn prev(&mut self);
    fn key(&self) -> &[u8];
    fn value(&self) -> &[u8];
    fn status(&self) -> ContractResult<()>;
}

/// 一致性只读快照契约.
pub trait KvSnapshot<'a> {
    type Iter<'b>: KvIterator
    where
        Self: 'b;

    fn get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Vec<u8>>>;

    fn iter_cf(&self, cf: &str, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>>;

    fn get(&self, opts: &ContractReadOptions, key: &[u8]) -> ContractResult<Option<Vec<u8>>> {
        self.get_cf("default", opts, key)
    }

    fn iter(&self, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>> {
        self.iter_cf("default", opts)
    }
}

/// 外部离线 SST 文件写入器契约.
pub trait ExternalSstWriter {
    fn put(&mut self, key: &[u8], value: &[u8]) -> ContractResult<()>;
    fn delete(&mut self, key: &[u8]) -> ContractResult<()>;
    fn finish(self) -> ContractResult<()>;
}

/// 引擎无关的嵌入式 LSM 核心存储契约 (Layer A).
pub trait KvEngine: Send + Sync + Sized + 'static {
    const ENGINE_NAME: &'static str;

    type SharedResources: Clone + Send + Sync;
    type Snapshot<'a>: KvSnapshot<'a>
    where
        Self: 'a;
    type Iter<'a>: KvIterator
    where
        Self: 'a;
    type SstWriter: ExternalSstWriter;

    fn new_shared_resources(cfg: &SharedResourceConfig) -> ContractResult<Self::SharedResources>;

    fn open_cf(
        path: &Path,
        db_cfg: &EngineConfig,
        cfs: Vec<CfSpec>,
        resources: Option<Self::SharedResources>,
    ) -> ContractResult<Self>;

    fn open(path: &Path, cfg: &EngineConfig) -> ContractResult<Self> {
        Self::open_cf(path, cfg, vec![CfSpec::new("default", cfg.clone())], None)
    }

    fn list_column_families(path: &Path, cfg: &EngineConfig) -> ContractResult<Vec<String>>;
    fn create_column_family(&self, spec: CfSpec) -> ContractResult<()>;
    fn drop_column_family(&self, name: &str) -> ContractResult<()>;

    fn put_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        key: &[u8],
        value: &[u8],
    ) -> ContractResult<()>;

    fn delete_cf(&self, cf: &str, opts: &ContractWriteOptions, key: &[u8]) -> ContractResult<()>;

    fn merge_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        key: &[u8],
        operand: &[u8],
    ) -> ContractResult<()>;

    fn delete_range_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        start: &[u8],
        end: &[u8],
    ) -> ContractResult<()>;

    fn write(&self, opts: &ContractWriteOptions, batch: ContractWriteBatch) -> ContractResult<()>;

    fn get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Vec<u8>>>;

    fn get_pinned_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Bytes>>;

    fn multi_get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        keys: &[&[u8]],
    ) -> ContractResult<Vec<Option<Vec<u8>>>>;

    fn key_exists_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<bool>;

    fn snapshot(&self) -> Self::Snapshot<'_>;
    fn iter_cf(&self, cf: &str, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>>;

    fn flush_cf(&self, cf: &str) -> ContractResult<()>;
    fn compact_range_cf(
        &self,
        cf: &str,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> ContractResult<()>;

    fn create_checkpoint(&self, dest: &Path) -> ContractResult<()>;
    fn create_sst_writer(path: &Path, cfg: &EngineConfig) -> ContractResult<Self::SstWriter>;
    fn ingest_external_file_cf(
        &self,
        cf: &str,
        paths: &[PathBuf],
        opts: &ContractIngestOptions,
    ) -> ContractResult<()>;

    fn stats_snapshot(&self) -> EngineStatsSnapshot;
    fn discover_disk_layout(dir: &Path) -> ContractResult<DiskLayout>;
    fn active_config_notes(&self) -> String;

    // ---- 默认路由至 "default" 列族的便捷方法 ----

    fn put(&self, opts: &ContractWriteOptions, key: &[u8], value: &[u8]) -> ContractResult<()> {
        self.put_cf("default", opts, key, value)
    }

    fn delete(&self, opts: &ContractWriteOptions, key: &[u8]) -> ContractResult<()> {
        self.delete_cf("default", opts, key)
    }

    fn merge(&self, opts: &ContractWriteOptions, key: &[u8], operand: &[u8]) -> ContractResult<()> {
        self.merge_cf("default", opts, key, operand)
    }

    fn delete_range(
        &self,
        opts: &ContractWriteOptions,
        start: &[u8],
        end: &[u8],
    ) -> ContractResult<()> {
        self.delete_range_cf("default", opts, start, end)
    }

    fn get(&self, opts: &ContractReadOptions, key: &[u8]) -> ContractResult<Option<Vec<u8>>> {
        self.get_cf("default", opts, key)
    }

    fn get_pinned(&self, opts: &ContractReadOptions, key: &[u8]) -> ContractResult<Option<Bytes>> {
        self.get_pinned_cf("default", opts, key)
    }

    fn multi_get(
        &self,
        opts: &ContractReadOptions,
        keys: &[&[u8]],
    ) -> ContractResult<Vec<Option<Vec<u8>>>> {
        self.multi_get_cf("default", opts, keys)
    }

    fn key_exists(&self, opts: &ContractReadOptions, key: &[u8]) -> ContractResult<bool> {
        self.key_exists_cf("default", opts, key)
    }

    fn iter(&self, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>> {
        self.iter_cf("default", opts)
    }

    fn flush(&self) -> ContractResult<()> {
        self.flush_cf("default")
    }

    fn compact_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> ContractResult<()> {
        self.compact_range_cf("default", start, end)
    }
}
