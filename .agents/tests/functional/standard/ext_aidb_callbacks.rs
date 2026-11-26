//! `EXT-FILTER-01`, `EXT-LISTENER-01`, `EXT-MERGE-DEL-01`: Layer B 宿主专有扩展契约 (`AiDb`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aidb_blackbox_tests::adapter::AiDbAdapter;
use aidb_blackbox_tests::contract::extensions::{
    ExtCfSpec, ExtCompactionFilterWithReader, ExtDeleteMergeOperator, ExtPointReader,
    ExtRemovalListener, KvEngineExtensions,
};
use aidb_blackbox_tests::contract::{
    ContractFilterDecision, ContractReadOptions, ContractWriteOptions, EngineConfig, KvEngine,
};
use tempfile::TempDir;

struct OrphanSubkeyFilter;

impl ExtCompactionFilterWithReader for OrphanSubkeyFilter {
    fn filter_with_reader(
        &self,
        _level: usize,
        user_key: &[u8],
        _value: &[u8],
        reader: &dyn ExtPointReader,
    ) -> ContractFilterDecision {
        // 约定: `sub:<parent>:<ver>:<field>` 仅当 `hdr:<parent>` 值等于 `<ver>` 时保留
        if let Some(rest) = user_key.strip_prefix(b"sub:") {
            let mut parts = rest.splitn(3, |&b| b == b':');
            if let (Some(parent), Some(ver), Some(_field)) =
                (parts.next(), parts.next(), parts.next())
            {
                let mut hdr_key = b"hdr:".to_vec();
                hdr_key.extend_from_slice(parent);
                return match reader.get(&hdr_key) {
                    Ok(Some(cur_ver)) if cur_ver.as_slice() == ver => ContractFilterDecision::Keep,
                    Ok(_) => ContractFilterDecision::Remove,
                    Err(_) => ContractFilterDecision::Keep,
                };
            }
        }
        if user_key.starts_with(b"expired:") {
            return ContractFilterDecision::Remove;
        }
        ContractFilterDecision::Keep
    }
}

struct CountingListener(Arc<AtomicUsize>);

impl ExtRemovalListener for CountingListener {
    fn on_latest_put_removed(&self, _cf_id: u32, _user_key: &[u8]) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

struct ZeroDeleteMerge;

impl ExtDeleteMergeOperator for ZeroDeleteMerge {
    fn name(&self) -> &str {
        "zero_delete_i64"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Option<Vec<u8>> {
        let mut acc = existing
            .and_then(|v| v.try_into().ok().map(i64::from_le_bytes))
            .unwrap_or(0);
        for op in operands {
            let delta = i64::from_le_bytes((*op).try_into().ok()?);
            acc = acc.wrapping_add(delta);
        }
        if acc == 0 {
            None
        } else {
            Some(acc.to_le_bytes().to_vec())
        }
    }
}

/// `EXT-FILTER-01` & `EXT-LISTENER-01`: 压实期点查清理孤儿 Subkey 与后置监听器计数.
#[test]
fn aidb_ext_filter_with_reader_and_removal_listener() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let removed = Arc::new(AtomicUsize::new(0));
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    let spec = ExtCfSpec {
        name: "default".to_string(),
        config: cfg.clone(),
        filter_with_reader: Some(Arc::new(OrphanSubkeyFilter)),
        removal_listener: Some(Arc::new(CountingListener(Arc::clone(&removed)))),
        delete_merge_operator: None,
    };

    let db = AiDbAdapter::open_with_extensions(dir.path(), &cfg, vec![spec]).expect("open");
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

/// `EXT-MERGE-DEL-01`: `MergeOutput::Delete` 累加归零自动转逻辑删除.
#[test]
fn aidb_ext_merge_output_delete() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    let spec = ExtCfSpec {
        name: "default".to_string(),
        config: cfg.clone(),
        filter_with_reader: None,
        removal_listener: None,
        delete_merge_operator: Some(Arc::new(ZeroDeleteMerge)),
    };

    let db = AiDbAdapter::open_with_extensions(dir.path(), &cfg, vec![spec]).expect("open");
    db.put(&wo, b"stock", &5i64.to_le_bytes()).expect("put");
    db.merge(&wo, b"stock", &(-5i64).to_le_bytes())
        .expect("merge to zero");

    assert_eq!(db.get(&ro, b"stock").expect("mem get"), None);
    assert!(!db.key_exists(&ro, b"stock").expect("exists"));

    db.flush().expect("flush");
    db.compact_range(None, None).expect("compact");
    assert_eq!(db.get(&ro, b"stock").expect("after compact"), None);
}
