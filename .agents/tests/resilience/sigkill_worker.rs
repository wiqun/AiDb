#![forbid(unsafe_code)]
//! 真实子进程 `SIGKILL` 强杀测试工作进程: `<aidb|rocksdb> <db_dir> <ack_log_path>`.

use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use aidb_blackbox_tests::adapter::AiDbAdapter;
#[cfg(feature = "rocksdb-backend")]
use aidb_blackbox_tests::adapter::RocksDbAdapter;
use aidb_blackbox_tests::contract::{
    ContractWriteBatch, ContractWriteOptions, EngineConfig, KvEngine,
};

fn write_volatile_traffic<E: KvEngine>(db: &E, seq: u64, async_wo: &ContractWriteOptions) {
    let mut batch = ContractWriteBatch::new();
    let bval = format!("bv_{seq:08}");
    batch.put(format!("batch_a_{seq:08}").as_bytes(), bval.as_bytes());
    batch.put(format!("batch_b_{seq:08}").as_bytes(), bval.as_bytes());
    db.write(async_wo, batch).expect("worker async batch");
    for sub in 0..4u64 {
        let ak = format!("async_k_{seq:08}_{sub}");
        db.put(async_wo, ak.as_bytes(), b"volatile_tail")
            .expect("worker async put");
    }
}

fn run_worker<E: KvEngine>(db_dir: &std::path::Path, ack_path: &std::path::Path) {
    let mut cfg = EngineConfig::for_testing();
    cfg.write_buffer_size = 256 * 1024;
    let db = E::open(db_dir, &cfg).expect("worker open db");
    let ack_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ack_path)
        .expect("open ack log");
    let mut ack_writer = BufWriter::new(ack_file);
    let sync_wo = ContractWriteOptions {
        sync: true,
        ..Default::default()
    };
    let async_wo = ContractWriteOptions {
        sync: false,
        ..Default::default()
    };
    let (mut seq, mut ready_sent) = (0u64, false);
    loop {
        let (key, val) = (
            format!("sync_k_{seq:08}"),
            format!("sync_v_{seq:08}_payload"),
        );
        db.put(&sync_wo, key.as_bytes(), val.as_bytes())
            .expect("worker sync put");
        writeln!(ack_writer, "{key}\t{val}").expect("write ack");
        ack_writer.flush().expect("flush ack");
        ack_writer.get_ref().sync_all().expect("sync ack");
        write_volatile_traffic(&db, seq, &async_wo);
        seq += 1;
        if !ready_sent && seq >= 30 {
            println!("READY");
            std::io::stdout().flush().expect("flush stdout");
            ready_sent = true;
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: sigkill_worker <aidb|rocksdb> <db_dir> <ack_log_path>");
        std::process::exit(2);
    }
    let engine = args[1].as_str();
    let db_dir = PathBuf::from(&args[2]);
    let ack_path = PathBuf::from(&args[3]);

    match engine {
        "aidb" => run_worker::<AiDbAdapter>(&db_dir, &ack_path),
        #[cfg(feature = "rocksdb-backend")]
        "rocksdb" => run_worker::<RocksDbAdapter>(&db_dir, &ack_path),
        other => {
            eprintln!("unsupported engine: {other}");
            std::process::exit(2);
        }
    }
}
