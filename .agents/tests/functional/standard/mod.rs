#![forbid(unsafe_code)]
//! 第 1 级常规功能黑盒测试套件入口 (Layer A Core 双后端同码验收 + Layer B Extension).

macro_rules! dual_test {
    ($name:ident) => {
        mod $name {
            use aidb_blackbox_tests::adapter::AiDbAdapter;
            #[cfg(feature = "rocksdb-backend")]
            use aidb_blackbox_tests::adapter::RocksDbAdapter;

            #[test]
            fn aidb() {
                super::$name::<AiDbAdapter>();
            }

            #[cfg(feature = "rocksdb-backend")]
            #[test]
            fn rocksdb() {
                super::$name::<RocksDbAdapter>();
            }
        }
    };
}

mod core_lifecycle_cf;
mod core_merge_filter_ops;
mod core_snapshot_iter;
mod ext_aidb_callbacks;
