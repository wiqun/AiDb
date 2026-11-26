//! 双引擎契约适配器 (`AiDb` 与 `RocksDB`).

pub mod aidb;
#[cfg(feature = "rocksdb-backend")]
pub mod rocksdb;

pub use aidb::AiDbAdapter;
#[cfg(feature = "rocksdb-backend")]
pub use rocksdb::RocksDbAdapter;
