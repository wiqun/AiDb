//! `DEST-ORACLE-01`: 多线程并发随机状态机 Oracle 压测 (默认种子 + BTreeMap 100% 比对).

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier, Mutex};

use aidb_blackbox_tests::contract::{
    CfSpec, ContractReadOptions, ContractWriteBatch, ContractWriteOptions, EngineConfig,
    I64AddMerge, KvEngine, KvIterator, KvSnapshot,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tempfile::TempDir;

const DEFAULT_SEED: u64 = 0xA1DB_2026_1126;
const DEFAULT_OPS_PER_THREAD: usize = 800;
const THREADS: usize = 4;
const KEYS_PER_THREAD: usize = 128;

fn parse_env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| {
            let trimmed = s.trim();
            if let Some(hex) = trimmed.strip_prefix("0x") {
                u64::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse().ok()
            }
        })
        .unwrap_or(default)
}

#[derive(Clone, Default)]
struct ThreadModel {
    default_cf: BTreeMap<Vec<u8>, Vec<u8>>,
    aux_cf: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl ThreadModel {
    fn map_mut(&mut self, cf: &str) -> &mut BTreeMap<Vec<u8>, Vec<u8>> {
        if cf == "default" {
            &mut self.default_cf
        } else {
            &mut self.aux_cf
        }
    }

    fn apply_merge(map: &mut BTreeMap<Vec<u8>, Vec<u8>>, key: Vec<u8>, delta: i64) {
        let cur = map
            .get(&key)
            .and_then(|v| v.as_slice().try_into().ok().map(i64::from_le_bytes))
            .unwrap_or(0);
        let next = cur.wrapping_add(delta);
        map.insert(key, next.to_le_bytes().to_vec());
    }
}

fn key_for(tid: usize, idx: usize) -> Vec<u8> {
    format!("t{tid}_k{idx:04}").into_bytes()
}

fn verify_cf_against_model<E: KvEngine>(db: &E, cf: &str, model: &BTreeMap<Vec<u8>, Vec<u8>>) {
    let ro = ContractReadOptions::default();
    let mut actual = Vec::new();
    let mut it = db.iter_cf(cf, &ro).expect("iter cf");
    it.seek_to_first();
    while it.valid() {
        actual.push((it.key().to_vec(), it.value().to_vec()));
        it.next();
    }
    it.status().expect("iter status ok");

    let expected: Vec<(Vec<u8>, Vec<u8>)> =
        model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if actual != expected {
        for (k, v) in &expected {
            let act = actual.iter().find(|(ak, _)| ak == k).map(|(_, av)| av);
            if act != Some(v) {
                let pget = db.get_cf(cf, &ro, k).expect("diag get");
                panic!(
                    "forward scan mismatch on cf {cf} at key {:?}: scan={:?}, point_get={:?}, expected={:?}",
                    String::from_utf8_lossy(k),
                    act,
                    pget,
                    v
                );
            }
        }
        for (ak, av) in &actual {
            if !model.contains_key(ak) {
                let pget = db.get_cf(cf, &ro, ak).expect("diag get");
                panic!(
                    "forward scan extra key on cf {cf}: key={:?}, scan_val={:?}, point_get={:?}",
                    String::from_utf8_lossy(ak),
                    av,
                    pget
                );
            }
        }
    }

    it.seek_to_last();
    let mut rev_actual = Vec::new();
    while it.valid() {
        rev_actual.push((it.key().to_vec(), it.value().to_vec()));
        it.prev();
    }
    it.status().expect("rev iter status ok");
    let mut rev_expected = expected;
    rev_expected.reverse();
    assert_eq!(
        rev_actual, rev_expected,
        "backward scan mismatch on cf {cf}"
    );

    for (k, v) in model {
        assert_eq!(
            db.get_cf(cf, &ro, k).expect("point get").as_ref(),
            Some(v),
            "point get mismatch on cf {cf}"
        );
    }
}

fn run_step<E: KvEngine>(
    db: &E,
    tid: usize,
    step: usize,
    rng: &mut ChaCha8Rng,
    model: &mut ThreadModel,
) {
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();
    let cf = if rng.random_bool(0.7) {
        "default"
    } else {
        "cf_aux"
    };
    let idx = rng.random_range(0..KEYS_PER_THREAD);
    let key = key_for(tid, idx);

    match rng.random_range(0..100) {
        0..=34 => {
            let val = (rng.random::<i64>()).to_le_bytes().to_vec();
            db.put_cf(cf, &wo, &key, &val).expect("put");
            model.map_mut(cf).insert(key, val);
        }
        35..=49 => {
            db.delete_cf(cf, &wo, &key).expect("delete");
            model.map_mut(cf).remove(&key);
        }
        50..=64 => {
            let delta = rng.random_range(-100..=100i64);
            db.merge_cf(cf, &wo, &key, &delta.to_le_bytes())
                .expect("merge");
            ThreadModel::apply_merge(model.map_mut(cf), key, delta);
        }
        65..=72 => {
            let a = rng.random_range(0..KEYS_PER_THREAD);
            let b = rng.random_range(a..=KEYS_PER_THREAD);
            let start = key_for(tid, a);
            let end = key_for(tid, b);
            db.delete_range_cf(cf, &wo, &start, &end)
                .expect("delete_range");
            let keys: Vec<Vec<u8>> = model
                .map_mut(cf)
                .range(start..end)
                .map(|(k, _)| k.clone())
                .collect();
            for k in keys {
                model.map_mut(cf).remove(&k);
            }
        }
        73..=84 => {
            let mut batch = ContractWriteBatch::new();
            for _ in 0..4 {
                let bcf = if rng.random_bool(0.5) {
                    "default"
                } else {
                    "cf_aux"
                };
                let bk = key_for(tid, rng.random_range(0..KEYS_PER_THREAD));
                if rng.random_bool(0.7) {
                    let bv = rng.random::<i64>().to_le_bytes().to_vec();
                    batch.put_cf(bcf, &bk, &bv);
                    model.map_mut(bcf).insert(bk, bv);
                } else {
                    batch.delete_cf(bcf, &bk);
                    model.map_mut(bcf).remove(&bk);
                }
            }
            db.write(&wo, batch).expect("write batch");
        }
        85..=92 => {
            let snap = db.snapshot();
            let snap_model = model.default_cf.clone();
            let probe = key_for(tid, rng.random_range(0..KEYS_PER_THREAD));
            db.put_cf("default", &wo, &probe, &999i64.to_le_bytes())
                .expect("mutate after snap");
            model
                .default_cf
                .insert(probe.clone(), 999i64.to_le_bytes().to_vec());
            assert_eq!(
                snap.get(&ro, &probe).expect("snap get"),
                snap_model.get(&probe).cloned()
            );
        }
        93..=96 => {
            db.flush_cf(cf).expect("flush");
        }
        _ => {
            if step.is_multiple_of(2) {
                db.compact_range_cf(cf, None, None).expect("compact");
            }
        }
    }
}

/// `DEST-ORACLE-01`: 并发随机状态机 Oracle 压测 (运行期屏障校验 + 重启全量校验).
pub fn dest_oracle_01_concurrent_state_machine<E: KvEngine>() {
    let seed = parse_env_u64("AIDB_ORACLE_SEED", DEFAULT_SEED);
    let ops_per_thread = parse_env_u64("AIDB_ORACLE_OPS", DEFAULT_OPS_PER_THREAD as u64) as usize;
    eprintln!(
        "[{}:DEST-ORACLE-01] seed=0x{seed:016X}, ops_per_thread={ops_per_thread}",
        E::ENGINE_NAME
    );

    let dir = TempDir::new().expect("tempdir");
    let mut cfg = EngineConfig::for_testing();
    cfg.write_buffer_size = 64 * 1024;
    let specs = || {
        let mut s1 = CfSpec::new("default", cfg.clone());
        s1.merge_operator = Some(Arc::new(I64AddMerge));
        let mut s2 = CfSpec::new("cf_aux", cfg.clone());
        s2.merge_operator = Some(Arc::new(I64AddMerge));
        vec![s1, s2]
    };

    let final_models = {
        let db = Arc::new(E::open_cf(dir.path(), &cfg, specs(), None).expect("open"));
        let models: Vec<Arc<Mutex<ThreadModel>>> = (0..THREADS)
            .map(|_| Arc::new(Mutex::new(ThreadModel::default())))
            .collect();
        let barrier = Arc::new(Barrier::new(THREADS));

        let mut handles = Vec::with_capacity(THREADS);
        for tid in 0..THREADS {
            let db_c = Arc::clone(&db);
            let model_c = Arc::clone(&models[tid]);
            let all_models = models.clone();
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed ^ (((tid as u64) + 1) * 0x9E37));
                for step in 1..=ops_per_thread {
                    {
                        let mut guard = model_c.lock().expect("lock model");
                        run_step(&*db_c, tid, step, &mut rng, &mut guard);
                    }
                    if step % 250 == 0 || step == ops_per_thread {
                        bar.wait();
                        if tid == 0 {
                            let mut merged_def = BTreeMap::new();
                            let mut merged_aux = BTreeMap::new();
                            for m in &all_models {
                                let g = m.lock().expect("lock");
                                merged_def.extend(g.default_cf.clone());
                                merged_aux.extend(g.aux_cf.clone());
                            }
                            verify_cf_against_model(&*db_c, "default", &merged_def);
                            verify_cf_against_model(&*db_c, "cf_aux", &merged_aux);
                        }
                        bar.wait();
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("worker join");
        }
        let mut merged_def = BTreeMap::new();
        let mut merged_aux = BTreeMap::new();
        for m in &models {
            let g = m.lock().expect("lock");
            merged_def.extend(g.default_cf.clone());
            merged_aux.extend(g.aux_cf.clone());
        }
        (merged_def, merged_aux)
    };

    let reopened = E::open_cf(dir.path(), &cfg, specs(), None).expect("reopen after oracle");
    verify_cf_against_model(&reopened, "default", &final_models.0);
    verify_cf_against_model(&reopened, "cf_aux", &final_models.1);
}

mod dest_oracle_01_concurrent_state_machine {
    use aidb_blackbox_tests::adapter::AiDbAdapter;
    #[cfg(feature = "rocksdb-backend")]
    use aidb_blackbox_tests::adapter::RocksDbAdapter;

    #[test]
    fn aidb() {
        super::dest_oracle_01_concurrent_state_machine::<AiDbAdapter>();
    }

    #[cfg(feature = "rocksdb-backend")]
    #[test]
    fn rocksdb() {
        super::dest_oracle_01_concurrent_state_machine::<RocksDbAdapter>();
    }
}
