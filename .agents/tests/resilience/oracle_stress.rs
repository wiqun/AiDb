//! 多线程并发随机状态机 Oracle 压测 (默认种子 + BTreeMap 100% 比对).

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier, Mutex};

use aidb::{DB, ReadOptions, WriteBatch, WriteOptions};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tempfile::TempDir;

use super::helpers::{I64AddMerge, cf_handle, open_cfs, test_cf_opts, test_db_opts};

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

fn diagnose_scan_mismatch(
    db: &DB,
    cf: &str,
    actual: &[(Vec<u8>, Vec<u8>)],
    expected: &[(Vec<u8>, Vec<u8>)],
) {
    let ro = ReadOptions::default();
    let h = cf_handle(db, cf).expect("cf handle");
    for (k, v) in expected {
        let act = actual.iter().find(|(ak, _)| ak == k).map(|(_, av)| av);
        if act != Some(v) {
            let pget = db.get_cf(&ro, &h, k).expect("diag get");
            panic!(
                "forward scan mismatch on cf {cf} at key {:?}: scan={act:?}, point_get={pget:?}, expected={v:?}",
                String::from_utf8_lossy(k)
            );
        }
    }
    for (ak, av) in actual {
        if !expected.iter().any(|(k, _)| k == ak) {
            let pget = db.get_cf(&ro, &h, ak).expect("diag get");
            panic!(
                "forward scan extra key on cf {cf}: key={:?}, scan_val={av:?}, point_get={pget:?}",
                String::from_utf8_lossy(ak)
            );
        }
    }
}

fn verify_cf_against_model(db: &DB, cf: &str, model: &BTreeMap<Vec<u8>, Vec<u8>>) {
    let ro = ReadOptions::default();
    let h = cf_handle(db, cf).expect("cf handle");
    let mut it = db.iter_cf(&h, ro.clone()).expect("iter cf");
    it.seek_to_first();
    let mut actual = Vec::new();
    while it.valid() {
        actual.push((it.key().to_vec(), it.value().to_vec()));
        it.next();
    }
    it.status().expect("iter status ok");
    let expected: Vec<(Vec<u8>, Vec<u8>)> =
        model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if actual != expected {
        diagnose_scan_mismatch(db, cf, &actual, &expected);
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
            db.get_cf(&ro, &h, k).expect("point get").as_ref(),
            Some(v),
            "point get mismatch on cf {cf}"
        );
    }
}

fn step_delete_range(db: &DB, tid: usize, cf: &str, rng: &mut ChaCha8Rng, model: &mut ThreadModel) {
    let a = rng.random_range(0..KEYS_PER_THREAD);
    let b = rng.random_range(a..=KEYS_PER_THREAD);
    let (start, end) = (key_for(tid, a), key_for(tid, b));
    let h = cf_handle(db, cf).expect("cf handle");
    db.delete_range_cf(&WriteOptions::default(), &h, &start, &end)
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

fn step_write_batch(db: &DB, tid: usize, rng: &mut ChaCha8Rng, model: &mut ThreadModel) {
    let mut batch = WriteBatch::new();
    for _ in 0..4 {
        let bcf = if rng.random_bool(0.5) {
            "default"
        } else {
            "cf_aux"
        };
        let h = cf_handle(db, bcf).expect("cf handle");
        let bk = key_for(tid, rng.random_range(0..KEYS_PER_THREAD));
        if rng.random_bool(0.7) {
            let bv = rng.random::<i64>().to_le_bytes().to_vec();
            batch.put_cf(&h, &bk, &bv);
            model.map_mut(bcf).insert(bk, bv);
        } else {
            batch.delete_cf(&h, &bk);
            model.map_mut(bcf).remove(&bk);
        }
    }
    db.write(&WriteOptions::default(), batch)
        .expect("write batch");
}

fn step_snapshot_check(db: &DB, tid: usize, rng: &mut ChaCha8Rng, model: &mut ThreadModel) {
    let snap = db.snapshot();
    let snap_model = model.default_cf.clone();
    let probe = key_for(tid, rng.random_range(0..KEYS_PER_THREAD));
    let val = 999i64.to_le_bytes().to_vec();
    db.put(&WriteOptions::default(), &probe, &val)
        .expect("mutate after snap");
    model.default_cf.insert(probe.clone(), val);
    assert_eq!(
        snap.get(&ReadOptions::default(), &probe).expect("snap get"),
        snap_model.get(&probe).cloned()
    );
}

fn run_step(db: &DB, tid: usize, step: usize, rng: &mut ChaCha8Rng, model: &mut ThreadModel) {
    let wo = WriteOptions::default();
    let cf = if rng.random_bool(0.7) {
        "default"
    } else {
        "cf_aux"
    };
    let h = cf_handle(db, cf).expect("cf handle");
    let key = key_for(tid, rng.random_range(0..KEYS_PER_THREAD));
    match rng.random_range(0..100) {
        0..=34 => {
            let val = rng.random::<i64>().to_le_bytes().to_vec();
            db.put_cf(&wo, &h, &key, &val).expect("put");
            model.map_mut(cf).insert(key, val);
        }
        35..=49 => {
            db.delete_cf(&wo, &h, &key).expect("delete");
            model.map_mut(cf).remove(&key);
        }
        50..=64 => {
            let delta = rng.random_range(-100..=100i64);
            db.merge_cf(&wo, &h, &key, &delta.to_le_bytes())
                .expect("merge");
            ThreadModel::apply_merge(model.map_mut(cf), key, delta);
        }
        65..=72 => step_delete_range(db, tid, cf, rng, model),
        73..=84 => step_write_batch(db, tid, rng, model),
        85..=92 => step_snapshot_check(db, tid, rng, model),
        93..=96 => db.flush_cf(&h).expect("flush"),
        _ if step.is_multiple_of(2) => db.compact_range_cf(&h, None, None).expect("compact"),
        _ => {}
    }
}

type CfModelPair = (BTreeMap<Vec<u8>, Vec<u8>>, BTreeMap<Vec<u8>, Vec<u8>>);

fn merge_models(models: &[Arc<Mutex<ThreadModel>>]) -> CfModelPair {
    let (mut def, mut aux) = (BTreeMap::new(), BTreeMap::new());
    for m in models {
        let g = m.lock().expect("lock");
        def.extend(g.default_cf.clone());
        aux.extend(g.aux_cf.clone());
    }
    (def, aux)
}

fn oracle_worker(
    db: Arc<DB>,
    tid: usize,
    seed: u64,
    ops: usize,
    models: Vec<Arc<Mutex<ThreadModel>>>,
    barrier: Arc<Barrier>,
) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ (((tid as u64) + 1) * 0x9E37));
    for step in 1..=ops {
        {
            let mut guard = models[tid].lock().expect("lock model");
            run_step(&db, tid, step, &mut rng, &mut guard);
        }
        if step % 250 == 0 || step == ops {
            barrier.wait();
            if tid == 0 {
                let (def, aux) = merge_models(&models);
                verify_cf_against_model(&db, "default", &def);
                verify_cf_against_model(&db, "cf_aux", &aux);
            }
            barrier.wait();
        }
    }
}

#[test]
fn concurrent_oracle() {
    let seed = parse_env_u64("AIDB_ORACLE_SEED", DEFAULT_SEED);
    let ops = parse_env_u64("AIDB_ORACLE_OPS", DEFAULT_OPS_PER_THREAD as u64) as usize;
    eprintln!("[AiDb:concurrent_oracle] seed=0x{seed:016X}, ops_per_thread={ops}");
    let dir = TempDir::new().expect("tempdir");
    let specs = || {
        let mut s1 = test_cf_opts();
        s1.merge_operator = Some(Arc::new(I64AddMerge));
        let mut s2 = test_cf_opts();
        s2.merge_operator = Some(Arc::new(I64AddMerge));
        vec![("default", s1), ("cf_aux", s2)]
    };
    let final_models = {
        let db = Arc::new(open_cfs(dir.path(), test_db_opts(), specs()).expect("open"));
        let models: Vec<_> = (0..THREADS)
            .map(|_| Arc::new(Mutex::new(ThreadModel::default())))
            .collect();
        let barrier = Arc::new(Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|tid| {
                let (db_c, models_c, bar_c) =
                    (Arc::clone(&db), models.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || oracle_worker(db_c, tid, seed, ops, models_c, bar_c))
            })
            .collect();
        for h in handles {
            h.join().expect("worker join");
        }
        merge_models(&models)
    };
    let reopened = open_cfs(dir.path(), test_db_opts(), specs()).expect("reopen after oracle");
    verify_cf_against_model(&reopened, "default", &final_models.0);
    verify_cf_against_model(&reopened, "cf_aux", &final_models.1);
}
