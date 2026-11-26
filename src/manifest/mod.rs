//! 原子元数据版本组件: 多列族 `Version`, `VersionEdit` 编解码与原子 `VersionSet`.

pub mod edit;
pub mod version;
pub mod version_set;

pub use edit::{CreateColumnFamilyEdit, VersionEdit};
pub use version::{ColumnFamilyMeta, DEFAULT_CF_ID, DEFAULT_CF_NAME, FileMetaData, Version};
pub use version_set::{
    ManifestConfig, VersionSet, current_exists, current_path, manifest_path,
    parse_manifest_filename,
};
