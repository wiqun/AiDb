//! 多 `ColumnFamily` 注册表 (`ColumnFamilyRegistry`): 统一封装默认列族快路径, 无锁查找表与活跃遍历.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwap;
use parking_lot::{RwLock, RwLockReadGuard};

use crate::common::{Error, Result};
use crate::db::options::ColumnFamilyHandle;
use crate::db::super_version::{ColumnFamilyData, SuperVersion};
use crate::manifest::DEFAULT_CF_ID;

const MAX_CF_TABLE_LEN: usize = 1024;

/// 集中维护多 `ColumnFamily` 映射与无锁热路径查找表.
pub(crate) struct ColumnFamilyRegistry {
    default_cf: Arc<ColumnFamilyData>,
    has_extra_cfs: AtomicBool,
    cfs: RwLock<BTreeMap<u32, Arc<ColumnFamilyData>>>,
    cf_table: ArcSwap<Vec<Option<Arc<ColumnFamilyData>>>>,
    cf_names: RwLock<HashMap<String, u32>>,
}

impl ColumnFamilyRegistry {
    pub(crate) fn new(
        cfs_map: BTreeMap<u32, Arc<ColumnFamilyData>>,
        cf_names: HashMap<String, u32>,
    ) -> Result<Self> {
        let default_cf = cfs_map
            .get(&DEFAULT_CF_ID)
            .cloned()
            .ok_or_else(|| Error::Corruption("missing default column family".into()))?;
        let has_extra_cfs = AtomicBool::new(has_live_extra_cfs(&cfs_map));
        let cf_table = ArcSwap::from_pointee(build_cf_table(&cfs_map));
        Ok(Self {
            default_cf,
            has_extra_cfs,
            cfs: RwLock::new(cfs_map),
            cf_table,
            cf_names: RwLock::new(cf_names),
        })
    }

    #[inline]
    pub(crate) fn default_cf(&self) -> &Arc<ColumnFamilyData> {
        &self.default_cf
    }

    #[inline]
    pub(crate) fn has_extra_cfs(&self) -> bool {
        self.has_extra_cfs.load(Ordering::Acquire)
    }

    pub(crate) fn handle_by_name(&self, name: &str) -> Option<ColumnFamilyHandle> {
        let id = *self.cf_names.read().get(name)?;
        Some(ColumnFamilyHandle::new(id, name.to_string()))
    }

    pub(crate) fn contains_name(&self, name: &str) -> bool {
        self.cf_names.read().contains_key(name)
    }

    /// 查找指定 `cf_id` 的底层列族数据 (含正在清理的 `Dropping` 态).
    pub(crate) fn get_raw(&self, cf_id: u32) -> Option<Arc<ColumnFamilyData>> {
        if cf_id == DEFAULT_CF_ID {
            return Some(Arc::clone(&self.default_cf));
        }
        let table = self.cf_table.load();
        if let Some(slot) = table.get(cf_id as usize) {
            return slot.clone();
        }
        self.cfs.read().get(&cf_id).cloned()
    }

    /// 获取存活的 `ColumnFamilyData`; 若不存在或已删除则返回 `Error::ColumnFamilyDropped`.
    pub(crate) fn get_live(&self, cf_id: u32) -> Result<Arc<ColumnFamilyData>> {
        self.get_raw(cf_id)
            .filter(|cf| !cf.is_dropped())
            .ok_or(Error::ColumnFamilyDropped(cf_id))
    }

    /// 无 `Arc<ColumnFamilyData>` 克隆热路径: 在存活列族的当前 `SuperVersion` 上执行只读闭包.
    #[inline]
    pub(crate) fn with_live_sv<R>(
        &self,
        cf_id: u32,
        f: impl FnOnce(&SuperVersion) -> R,
    ) -> Result<R> {
        if cf_id == DEFAULT_CF_ID {
            let sv = self.default_cf.super_version.load();
            return Ok(f(&sv));
        }
        let table = self.cf_table.load();
        if let Some(entry) = table.get(cf_id as usize) {
            let Some(cf) = entry.as_ref().filter(|c| !c.is_dropped()) else {
                return Err(Error::ColumnFamilyDropped(cf_id));
            };
            let sv = cf.super_version.load();
            return Ok(f(&sv));
        }
        let cf = self
            .cfs
            .read()
            .get(&cf_id)
            .cloned()
            .filter(|c| !c.is_dropped())
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        let sv = cf.super_version.load();
        Ok(f(&sv))
    }

    /// 注册新创建的 `ColumnFamily`, 同步刷新无锁查找表与名称索引.
    pub(crate) fn insert(&self, cf: Arc<ColumnFamilyData>) {
        let cf_id = cf.id;
        let name = cf.name.clone();
        {
            let mut cfs = self.cfs.write();
            cfs.insert(cf_id, cf);
            self.cf_table.store(Arc::new(build_cf_table(&cfs)));
            self.has_extra_cfs
                .store(has_live_extra_cfs(&cfs), Ordering::Release);
        }
        self.cf_names.write().insert(name, cf_id);
    }

    /// 标记指定列族为已删除, 从 `cf_table` 剔除其槽位, 清理名称索引并重算 `has_extra_cfs`.
    pub(crate) fn mark_dropped(&self, cf_data: &ColumnFamilyData, name: &str) {
        cf_data.dropped.store(true, Ordering::Release);
        {
            let cfs = self.cfs.read();
            self.cf_table.store(Arc::new(build_cf_table(&cfs)));
            self.has_extra_cfs
                .store(has_live_extra_cfs(&cfs), Ordering::Release);
        }
        self.cf_names.write().remove(name);
    }

    /// 获取全部列族表读锁 (供多列族写批在单次加锁内校验并收集目标 `ColumnFamilyData`).
    pub(crate) fn read_cfs(&self) -> RwLockReadGuard<'_, BTreeMap<u32, Arc<ColumnFamilyData>>> {
        self.cfs.read()
    }

    /// 遍历全部活跃 (`!is_dropped()`) 列族.
    pub(crate) fn for_each_live(&self, mut f: impl FnMut(&Arc<ColumnFamilyData>)) {
        let guard = self.cfs.read();
        for cf in guard.values() {
            if !cf.is_dropped() {
                f(cf);
            }
        }
    }

    /// 遍历全部已登记列族 (含 `Dropping` 态, 供 `FileLifecycle` 收集在途读视图引用与关停唤醒).
    pub(crate) fn for_each_all(&self, mut f: impl FnMut(&Arc<ColumnFamilyData>)) {
        let guard = self.cfs.read();
        for cf in guard.values() {
            f(cf);
        }
    }
}

fn has_live_extra_cfs(cfs: &BTreeMap<u32, Arc<ColumnFamilyData>>) -> bool {
    cfs.iter()
        .any(|(&id, cf)| id != DEFAULT_CF_ID && !cf.is_dropped())
}

fn build_cf_table(
    cfs: &BTreeMap<u32, Arc<ColumnFamilyData>>,
) -> Vec<Option<Arc<ColumnFamilyData>>> {
    let max_id = cfs.keys().next_back().copied().unwrap_or(0) as usize;
    let len = (max_id + 1).min(MAX_CF_TABLE_LEN);
    let mut table = vec![None; len];
    for (&id, cf) in cfs {
        if !cf.is_dropped() && (id as usize) < len {
            table[id as usize] = Some(Arc::clone(cf));
        }
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ColumnFamilyOptions;
    use crate::manifest::{DEFAULT_CF_NAME, Version};

    fn make_cf(id: u32, name: &str) -> Arc<ColumnFamilyData> {
        Arc::new(ColumnFamilyData::new(
            id,
            name.to_string(),
            ColumnFamilyOptions::default(),
            Arc::new(Version::new(7)),
            0,
            false,
        ))
    }

    #[test]
    fn registry_fast_path_drop_cleanup_and_fallback() {
        let def = make_cf(DEFAULT_CF_ID, DEFAULT_CF_NAME);
        let mut map = BTreeMap::new();
        map.insert(DEFAULT_CF_ID, def);
        let mut names = HashMap::new();
        names.insert(DEFAULT_CF_NAME.to_string(), DEFAULT_CF_ID);

        let reg = ColumnFamilyRegistry::new(map, names).expect("init");
        assert!(!reg.has_extra_cfs());
        assert_eq!(
            reg.with_live_sv(DEFAULT_CF_ID, |sv| sv.cf_id).expect("def"),
            DEFAULT_CF_ID
        );

        let cf1 = make_cf(1, "u1");
        reg.insert(Arc::clone(&cf1));
        assert!(reg.has_extra_cfs());
        assert!(reg.handle_by_name("u1").is_some());

        // 验证 cf_id >= 1024 回退路径
        let big = make_cf(1025, "big");
        reg.insert(Arc::clone(&big));
        assert_eq!(reg.with_live_sv(1025, |sv| sv.cf_id).expect("big"), 1025);

        // 验证 for_each_live 与 for_each_all 语义及 drop 后 has_extra_cfs 复位
        reg.mark_dropped(&cf1, "u1");
        reg.mark_dropped(&big, "big");
        assert!(!reg.has_extra_cfs());
        assert!(reg.handle_by_name("u1").is_none());
        assert!(matches!(
            reg.get_live(1),
            Err(Error::ColumnFamilyDropped(1))
        ));
        assert!(matches!(
            reg.with_live_sv(1025, |_| ()),
            Err(Error::ColumnFamilyDropped(1025))
        ));

        let mut live_ids = Vec::new();
        reg.for_each_live(|cf| live_ids.push(cf.id));
        assert_eq!(live_ids, vec![DEFAULT_CF_ID]);

        let mut all_ids = Vec::new();
        reg.for_each_all(|cf| all_ids.push(cf.id));
        assert_eq!(all_ids, vec![DEFAULT_CF_ID, 1, 1025]);
    }
}
