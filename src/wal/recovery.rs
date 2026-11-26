//! `WalRecoveryIter`: 有界流式 `WAL` 崩溃恢复与尾部截断自愈.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::common::{
    Error, FileSystem, LogFrameReader, ReadFrameOutcome, Result, SequenceNumber, SequentialFile,
    Statistics,
};
use crate::wal::manager::{WalFileMeta, scan_wal_files};
use crate::wal::record::BatchRecord;

/// 流式恢复产出的单条逻辑批记录.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredBatch {
    pub file_number: u64,
    pub record: BatchRecord,
}

/// 恢复过程观测摘要.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub files_scanned: usize,
    pub batches_replayed: u64,
    pub bytes_replayed: u64,
    pub max_sequence: SequenceNumber,
    pub truncated_tail: Option<(u64, u64)>,
}

/// 有界内存流式 `WAL` 恢复迭代器.
pub struct WalRecoveryIter {
    fs: Arc<dyn FileSystem>,
    files: Vec<WalFileMeta>,
    current_idx: usize,
    reader: Option<LogFrameReader<Box<dyn SequentialFile>>>,
    report: RecoveryReport,
    stats: Option<Arc<Statistics>>,
    finished: bool,
}

impl WalRecoveryIter {
    /// 扫描目录并跳过 `< min_log_number` 的已持久化旧文件, 准备流式恢复.
    pub fn open(
        fs: Arc<dyn FileSystem>,
        dir: &Path,
        min_log_number: u64,
        stats: Option<Arc<Statistics>>,
    ) -> Result<Self> {
        let all_files = scan_wal_files(fs.as_ref(), dir)?;
        let files: Vec<WalFileMeta> = all_files
            .into_iter()
            .filter(|m| m.file_number >= min_log_number)
            .collect();
        let files_scanned = files.len();

        Ok(Self {
            fs,
            files,
            current_idx: 0,
            reader: None,
            report: RecoveryReport {
                files_scanned,
                ..Default::default()
            },
            stats,
            finished: false,
        })
    }

    pub fn report(&self) -> &RecoveryReport {
        &self.report
    }

    /// 流式解码下一条 `RecoveredBatch`; 到达末尾返回 `Ok(None)`.
    pub fn next_batch(&mut self) -> Result<Option<RecoveredBatch>> {
        if self.finished {
            return Ok(None);
        }

        loop {
            if self.current_idx >= self.files.len() {
                self.finished = true;
                return Ok(None);
            }
            if self.reader.is_none() {
                let sf = self
                    .fs
                    .open_sequential(&self.files[self.current_idx].path)?;
                self.reader = Some(LogFrameReader::new(sf));
            }

            let file_num = self.files[self.current_idx].file_number;
            let file_size = self.files[self.current_idx].file_size;
            let is_last = self.current_idx + 1 == self.files.len();

            let outcome = match self.reader.as_mut() {
                Some(r) => r.read_record()?,
                None => continue,
            };

            match outcome {
                ReadFrameOutcome::Record(bytes) => {
                    let record = BatchRecord::decode(&bytes)?;
                    self.report.batches_replayed += 1;
                    self.report.max_sequence = self.report.max_sequence.max(record.last_seq());
                    return Ok(Some(RecoveredBatch {
                        file_number: file_num,
                        record,
                    }));
                }
                ReadFrameOutcome::Eof => {
                    self.reader = None;
                    self.record_replayed_bytes(file_size);
                    self.current_idx += 1;
                }
                ReadFrameOutcome::TruncatedTail { valid_offset } => {
                    self.reader = None;
                    if !is_last {
                        return Err(Error::Corruption(format!(
                            "truncated non-final WAL file {file_num} at {valid_offset}"
                        )));
                    }
                    self.heal_final_tail(file_num, valid_offset)?;
                    self.finished = true;
                    return Ok(None);
                }
            }
        }
    }

    fn heal_final_tail(&mut self, file_num: u64, valid_offset: u64) -> Result<()> {
        let path = &self.files[self.current_idx].path;
        let mut wf = self.fs.open_append(path)?;
        wf.truncate(valid_offset)?;
        wf.sync_all()?;
        self.record_replayed_bytes(valid_offset);
        self.report.truncated_tail = Some((file_num, valid_offset));
        Ok(())
    }

    fn record_replayed_bytes(&mut self, bytes: u64) {
        self.report.bytes_replayed = self.report.bytes_replayed.saturating_add(bytes);
        if let Some(ref s) = self.stats {
            s.recovery_wal_replayed_bytes
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{FaultFs, FaultRule, PosixFs};
    use crate::wal::manager::{WALManager, WalConfig, wal_path};
    use crate::wal::record::{BatchOp, BatchOpRef};

    #[test]
    fn recovery_streams_across_files_and_filters_min_log() {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(PosixFs::new());
        let cfg = WalConfig {
            max_wal_size: 1024,
            ..Default::default()
        };

        let mut mgr = WALManager::open(fs.clone(), dir.path(), 1, cfg, None).unwrap();
        mgr.append_batch(
            1,
            &[BatchOpRef::Put {
                cf_id: 0,
                key: b"a",
                value: b"1",
            }],
            true,
        )
        .unwrap();
        mgr.rotate(2).unwrap();
        mgr.append_batch(
            2,
            &[BatchOpRef::Put {
                cf_id: 1,
                key: b"b",
                value: b"2",
            }],
            true,
        )
        .unwrap();
        mgr.rotate(3).unwrap();
        mgr.append_batch(
            3,
            &[BatchOpRef::Delete {
                cf_id: 0,
                key: b"a",
            }],
            true,
        )
        .unwrap();
        mgr.close().unwrap();

        let stats = Arc::new(Statistics::new());
        let mut iter = WalRecoveryIter::open(fs, dir.path(), 2, Some(stats.clone())).unwrap();
        let mut recovered = Vec::new();
        while let Some(item) = iter.next_batch().unwrap() {
            recovered.push(item);
        }
        assert_eq!(recovered.len(), 2);
        assert_eq!(recovered[0].file_number, 2);
        assert_eq!(recovered[1].file_number, 3);
        assert_eq!(iter.report().files_scanned, 2);
        assert_eq!(iter.report().batches_replayed, 2);
        assert_eq!(iter.report().max_sequence, 3);
        assert!(stats.snapshot().recovery_wal_replayed_bytes > 0);
    }

    #[test]
    fn recovery_heals_final_torn_write_and_rejects_mid_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let fault = Arc::new(FaultFs::new(Arc::new(PosixFs::new())));
        let wal1 = wal_path(dir.path(), 1);

        let mut mgr =
            WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
        let out = mgr
            .append_batch(
                1,
                &[BatchOpRef::Put {
                    cf_id: 0,
                    key: b"k1",
                    value: b"v1",
                }],
                true,
            )
            .unwrap();
        let valid_end = out.bytes_written as u64;

        fault.set_rules(vec![FaultRule::FailAfterBytes {
            path_prefix: wal1.clone(),
            limit_bytes: valid_end + 8,
            partial_write: true,
        }]);
        assert!(
            mgr.append_batch(
                2,
                &[BatchOpRef::Put {
                    cf_id: 0,
                    key: b"k2",
                    value: b"torn"
                }],
                false
            )
            .is_err()
        );
        drop(mgr);
        fault.clear_rules();

        let mut iter = WalRecoveryIter::open(fault.clone(), dir.path(), 0, None).unwrap();
        let first = iter.next_batch().unwrap().unwrap();
        assert_eq!(first.record.first_seq, 1);
        assert!(iter.next_batch().unwrap().is_none());
        assert_eq!(iter.report().truncated_tail, Some((1, valid_end)));
        assert_eq!(fault.metadata_len(&wal1).unwrap(), valid_end);

        // 中间字节损坏应硬报错
        fault.set_rules(vec![FaultRule::InjectReadCorruption {
            path_prefix: wal1,
            offset: 10,
            xor_mask: 0x01,
        }]);
        let mut bad_iter = WalRecoveryIter::open(fault, dir.path(), 0, None).unwrap();
        assert!(matches!(bad_iter.next_batch(), Err(Error::Corruption(_))));
    }

    #[test]
    fn recovery_rejects_non_final_truncated_wal_and_handles_crash_drop() {
        let dir = tempfile::tempdir().unwrap();
        let fault = Arc::new(FaultFs::new(Arc::new(PosixFs::new())));
        fault.set_rules(vec![FaultRule::DropUnsyncedOnCrash {
            path_prefix: dir.path().to_path_buf(),
        }]);

        let mut mgr =
            WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
        mgr.append_batch(
            1,
            &[BatchOpRef::Put {
                cf_id: 0,
                key: b"s1",
                value: b"ok",
            }],
            true,
        )
        .unwrap();
        mgr.append_batch(
            2,
            &[BatchOpRef::Put {
                cf_id: 0,
                key: b"u2",
                value: b"lost",
            }],
            false,
        )
        .unwrap();
        drop(mgr);
        fault.simulate_crash().unwrap();
        fault.clear_rules();

        let mut iter = WalRecoveryIter::open(fault.clone(), dir.path(), 0, None).unwrap();
        let b1 = iter.next_batch().unwrap().unwrap();
        assert_eq!(
            b1.record.ops[0],
            BatchOp::Put {
                cf_id: 0,
                key: bytes::Bytes::from_static(b"s1"),
                value: bytes::Bytes::from_static(b"ok"),
            }
        );
        assert!(iter.next_batch().unwrap().is_none());

        // 若非末文件存在截断零尾, 必须硬报错 Corruption
        let mut wf1 = fault.open_append(&wal_path(dir.path(), 1)).unwrap();
        wf1.write_all(&[0u8; 32]).unwrap();
        drop(wf1);
        fault
            .create_writable(&wal_path(dir.path(), 2))
            .unwrap()
            .sync_all()
            .unwrap();
        let mut non_final_iter = WalRecoveryIter::open(fault, dir.path(), 0, None).unwrap();
        assert!(non_final_iter.next_batch().unwrap().is_some());
        assert!(matches!(
            non_final_iter.next_batch(),
            Err(Error::Corruption(_))
        ));
    }
}
