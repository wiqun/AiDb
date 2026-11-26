#![forbid(unsafe_code)]
//! 第 2 级破坏性与并发一致性黑盒测试套件入口 (`AiDb` + `RocksDB` 同码验收).

macro_rules! dual_destructive_test {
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

mod corruption;
mod oracle_stress;
mod sigkill_recovery;
