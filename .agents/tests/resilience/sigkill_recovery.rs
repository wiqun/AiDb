//! 多轮真实子进程 `SIGKILL` 强杀恢复与目录锁释放校验.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use aidb_blackbox_tests::contract::{ContractReadOptions, EngineConfig, KvEngine, KvIterator};
use tempfile::TempDir;

fn assert_batch_atomicity<E: KvEngine>(db: &E, ro: &ContractReadOptions) {
    let mut batch_a = std::collections::BTreeMap::new();
    let mut batch_b = std::collections::BTreeMap::new();
    let mut it = db.iter(ro).expect("iter after recovery");
    it.seek_to_first();
    while it.valid() {
        let key = std::str::from_utf8(it.key()).unwrap_or("");
        if let Some(seq) = key.strip_prefix("batch_a_") {
            batch_a.insert(seq.to_string(), it.value().to_vec());
        } else if let Some(seq) = key.strip_prefix("batch_b_") {
            batch_b.insert(seq.to_string(), it.value().to_vec());
        }
        it.next();
    }
    it.status().expect("iter status ok after recovery");
    assert_eq!(
        batch_a,
        batch_b,
        "{} torn WriteBatch after SIGKILL",
        E::ENGINE_NAME
    );
}

fn verify_ack_records<E: KvEngine>(db_dir: &std::path::Path, ack_path: &std::path::Path) -> usize {
    let mut cfg = EngineConfig::for_testing();
    cfg.write_buffer_size = 256 * 1024;
    let db = E::open(db_dir, &cfg).expect("parent reopen db after SIGKILL");
    let ro = ContractReadOptions::default();

    let file = File::open(ack_path).expect("open ack log");
    let reader = BufReader::new(file);
    let mut count = 0usize;
    for line in reader.lines() {
        let line = line.expect("read ack line");
        let Some((k, v)) = line.split_once('\t') else {
            continue;
        };
        let actual = db
            .get(&ro, k.as_bytes())
            .expect("get after recovery")
            .unwrap_or_else(|| panic!("{} lost sync-committed key: {k}", E::ENGINE_NAME));
        assert_eq!(actual, v.as_bytes(), "value mismatch for key {k}");
        count += 1;
    }
    assert_batch_atomicity(&db, &ro);
    count
}

/// 3 轮真实 `SIGKILL` 强杀恢复 (`AiDb` + `RocksDB`).
pub fn sigkill_recovery<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let db_dir = dir.path().join("db");
    let ack_path = dir.path().join("ack.tsv");
    let engine_arg = E::ENGINE_NAME.to_ascii_lowercase();
    let worker_bin = env!("CARGO_BIN_EXE_sigkill_worker");

    for round in 0..3u64 {
        let mut child = Command::new(worker_bin)
            .arg(&engine_arg)
            .arg(&db_dir)
            .arg(&ack_path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sigkill_worker");

        let stdout = child.stdout.take().expect("worker stdout");
        let mut lines = BufReader::new(stdout).lines();
        let ready = lines.next().expect("wait READY").expect("read READY line");
        assert_eq!(ready, "READY");

        std::thread::sleep(Duration::from_millis(25 + round * 15));
        child.kill().expect("send SIGKILL");
        let _ = child.wait().expect("wait child exit");

        let verified = verify_ack_records::<E>(&db_dir, &ack_path);
        assert!(
            verified >= 30,
            "expected >= 30 acked records, got {verified}"
        );
    }
}

dual_resilience_test!(sigkill_recovery);
