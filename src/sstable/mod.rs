//! 原子静态表 (`SSTable`) 文件组件.

use std::path::{Path, PathBuf};

pub(crate) mod batch_read;
pub mod block;
mod block_builder;
mod block_scratch;
pub mod builder;
pub mod filter;
pub mod format;
pub mod iterator;
pub mod properties;
pub(crate) mod readahead;
pub mod reader;
pub mod reader_cache;
pub(crate) mod reader_open;

pub use builder::{
    ExternalSstInfo, SSTableBuilder, SSTableBuilderOptions, SstBuildOutput, SstFileWriter,
};
pub use filter::{BlockedBloom2FilterPolicy, BlockedBloomFilterPolicy, FilterPolicy};
pub use format::{BlockHandle, Footer};
pub use iterator::SSTableIterator;
pub use properties::SstProperties;
pub use reader::{SSTableOpenOptions, SSTableReader, SstLookup};
pub use reader_cache::{SstReaderCache, SstTableOpener};

/// 根据数据库目录与文件编号生成标准 SST 文件路径 (`<dir>/<number:06>.sst`).
pub fn sst_path(dir: &Path, file_number: u64) -> PathBuf {
    dir.join(format!("{file_number:06}.sst"))
}

/// 解析 SST 文件名中的文件编号.
pub fn parse_sst_filename(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".sst")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse::<u64>().ok()
}
