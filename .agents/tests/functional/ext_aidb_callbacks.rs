//! 宿主专有扩展契约 (`filter_with_reader`, `CompactionRemovalListener`, `MergeOutput::Delete`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aidb::{
    CompactionFilter, CompactionPointReader, CompactionRemovalListener, Error, FilterDecision,
    MergeOperator, MergeOutput, ReadOptions, WriteOptions,
};
use tempfile::TempDir;

use super::helpers::{open_default, test_cf_opts, test_db_opts};

struct OrphanSubkeyFilter;

impl CompactionFilter for OrphanSubkeyFilter {
    fn filter(&self, _level: usize, _user_key: &[u8], _value: &[u8]) -> FilterDecision {
        FilterDecision::Keep
    }

    fn filter_with_reader(
        &self,
        _level: usize,
        user_key: &[u8],
        _value: &[u8],
        reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        if let Some(rest) = user_key.strip_prefix(b"sub:") {
            let mut parts = rest.splitn(3, |&b| b == b':');
            if let (Some(parent), Some(ver), Some(_field)) =
                (parts.next(), parts.next(), parts.next())
            {
                let mut hdr_key = b"hdr:".to_vec();
                hdr_key.extend_from_slice(parent);
                return match reader.get(&hdr_key) {
                    Ok(Some(cur_ver)) if cur_ver.as_slice() == ver => FilterDecision::Keep,
                    Ok(_) => FilterDecision::Remove,
                    Err(_) => FilterDecision::Keep,
                };
            }
        }
        if user_key.starts_with(b"expired:") {
            return FilterDecision::Remove;
        }
        FilterDecision::Keep
    }
}

struct CountingListener(Arc<AtomicUsize>);

impl CompactionRemovalListener for CountingListener {
    fn on_latest_put_removed(&self, _cf_id: u32, _user_key: &[u8]) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

struct ZeroDeleteMerge;

impl MergeOperator for ZeroDeleteMerge {
    fn name(&self) -> &str {
        "zero_delete_i64"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> aidb::Result<MergeOutput> {
        let mut acc = existing
            .and_then(|v| v.try_into().ok().map(i64::from_le_bytes))
            .unwrap_or(0);
        for op in operands {
            let delta = i64::from_le_bytes(
                (*op)
                    .try_into()
                    .map_err(|_| Error::Corruption("bad i64".into()))?,
            );
            acc = acc.wrapping_add(delta);
        }
        if acc == 0 {
            Ok(MergeOutput::Delete)
        } else {
            Ok(MergeOutput::Put(acc.to_le_bytes().to_vec()))
        }
    }
}

#[test]
fn filter_with_reader_and_removal_listener() {
    let dir = TempDir::new().expect("tempdir");
    let removed = Arc::new(AtomicUsize::new(0));
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());

    let mut cf = test_cf_opts();
    cf.compaction_filter = Some(Arc::new(OrphanSubkeyFilter));
    cf.compaction_removal_listener = Some(Arc::new(CountingListener(Arc::clone(&removed))));

    let db = open_default(dir.path(), test_db_opts(), cf).expect("open");
    db.put(&wo, b"hdr:hash1", b"v2").expect("hdr1");
    db.put(&wo, b"sub:hash1:v1:f1", b"stale")
        .expect("stale sub");
    db.put(&wo, b"sub:hash1:v2:f1", b"live").expect("live sub");
    db.put(&wo, b"sub:deleted_hash:v1:f1", b"orphan")
        .expect("orphan sub");
    db.put(&wo, b"expired:k1", b"gone").expect("expired");

    db.flush().expect("flush");
    db.compact_range(None, None).expect("compact");

    assert_eq!(db.get(&ro, b"sub:hash1:v1:f1").expect("stale"), None);
    assert_eq!(
        db.get(&ro, b"sub:hash1:v2:f1").expect("live"),
        Some(b"live".to_vec())
    );
    assert_eq!(
        db.get(&ro, b"sub:deleted_hash:v1:f1").expect("orphan"),
        None
    );
    assert_eq!(db.get(&ro, b"expired:k1").expect("expired"), None);
    assert_eq!(removed.load(Ordering::Relaxed), 3);
}

#[test]
fn merge_output_delete() {
    let dir = TempDir::new().expect("tempdir");
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());

    let mut cf = test_cf_opts();
    cf.merge_operator = Some(Arc::new(ZeroDeleteMerge));

    let db = open_default(dir.path(), test_db_opts(), cf).expect("open");
    db.put(&wo, b"stock", &5i64.to_le_bytes()).expect("put");
    db.merge(&wo, b"stock", &(-5i64).to_le_bytes())
        .expect("merge to zero");

    assert_eq!(db.get(&ro, b"stock").expect("mem get"), None);
    assert!(!db.key_exists(&ro, b"stock").expect("exists"));

    db.flush().expect("flush");
    db.compact_range(None, None).expect("compact");
    assert_eq!(db.get(&ro, b"stock").expect("after compact"), None);
}
