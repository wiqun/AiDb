//! 多轮真实子进程 `SIGKILL` 强杀恢复与目录锁释放校验.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use aidb::{DB, ReadOptions, WriteBatch, WriteOptions};
use tempfile::TempDir;

use super::helpers::{open_default, test_cf_opts, test_db_opts};

const ENV_DB_DIR: &str = "AIDB_SIGKILL_DB_DIR";
const ENV_ACK_PATH: &str = "AIDB_SIGKILL_ACK_PATH";

fn write_volatile_traffic(db: &DB, seq: u64, async_wo: &WriteOptions) {
    let mut batch = WriteBatch::new();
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

#[test]
#[ignore]
fn sigkill_worker_entry() {
    let (Ok(db_dir), Ok(ack_path)) = (std::env::var(ENV_DB_DIR), std::env::var(ENV_ACK_PATH))
    else {
        return;
    };
    let mut cf = test_cf_opts();
    cf.write_buffer_size = 256 * 1024;
    let db = open_default(&PathBuf::from(db_dir), test_db_opts(), cf).expect("worker open db");
    let ack_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ack_path)
        .expect("open ack log");
    let mut ack_writer = BufWriter::new(ack_file);
    let sync_wo = WriteOptions {
        sync: true,
        ..Default::default()
    };
    let async_wo = WriteOptions::default();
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

fn assert_batch_atomicity(db: &DB, ro: &ReadOptions) {
    let mut batch_a = std::collections::BTreeMap::new();
    let mut batch_b = std::collections::BTreeMap::new();
    let mut it = db.iter(ro.clone()).expect("iter after recovery");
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
    assert_eq!(batch_a, batch_b, "AiDb torn WriteBatch after SIGKILL");
}

fn verify_ack_records(db_dir: &Path, ack_path: &Path) -> usize {
    let mut cf = test_cf_opts();
    cf.write_buffer_size = 256 * 1024;
    let db = open_default(db_dir, test_db_opts(), cf).expect("parent reopen db after SIGKILL");
    let ro = ReadOptions::default();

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
            .unwrap_or_else(|| panic!("AiDb lost sync-committed key: {k}"));
        assert_eq!(actual, v.as_bytes(), "value mismatch for key {k}");
        count += 1;
    }
    assert_batch_atomicity(&db, &ro);
    count
}

#[test]
fn sigkill_recovery() {
    let dir = TempDir::new().expect("tempdir");
    let db_dir = dir.path().join("db");
    let ack_path = dir.path().join("ack.tsv");
    let exe = std::env::current_exe().expect("current_exe");

    for round in 0..3u64 {
        let mut child = Command::new(&exe)
            .args([
                "--exact",
                "sigkill_recovery::sigkill_worker_entry",
                "--ignored",
                "--nocapture",
            ])
            .env(ENV_DB_DIR, &db_dir)
            .env(ENV_ACK_PATH, &ack_path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sigkill worker");

        let stdout = child.stdout.take().expect("worker stdout");
        let mut lines = BufReader::new(stdout).lines();
        let ready = lines
            .find_map(|l| l.ok().filter(|s| s.trim() == "READY"))
            .expect("wait READY from worker");
        assert_eq!(ready, "READY");

        std::thread::sleep(Duration::from_millis(25 + round * 15));
        child.kill().expect("send SIGKILL");
        let _ = child.wait().expect("wait child exit");

        let verified = verify_ack_records(&db_dir, &ack_path);
        assert!(
            verified >= 30,
            "expected >= 30 acked records, got {verified}"
        );
    }
}
