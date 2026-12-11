---
status: Accepted
date: 2026-12-11
components: [cache, sstable, compaction, db]
related: [0006-superversion-cache-and-group-commit, 0008-sst-reader-cache-and-deferred-file-gc, 0010-prefix-bloom-parsed-cache-and-lockfree-read]
supersedes:
superseded_by:
reason:
---

# ADR-0017: SuperVersion 直索引 Reader 表, 零拷贝迭代与流式 Bloom 构建

## 1. 问题与背景

优化写入路径后, 读路径与范围扫描 (`get`, `multiget`, `seek`, `scanhotget`, `tombstonescan`) 出现三类关键热点:
1. 每次点查都要在 `SuperVersion` 内对 `Level` 文件做二分或反复查 `SstReaderCache`, 读取高频点查时哈希表查找与 `Arc` 克隆占比过高;
2. `DBIterator` 与 `BlockIterator` 在前向扫描热路径每次 `next()` 都拷贝 `Vec<u8>` 值并重新二分查找 `restart_index`, 导致短/中范围扫描分配与比较次数偏高;
3. `BlockedBloom` 构建阶段先缓存全部 Key 哈希再批量写位图, 且外部未正确按 `bloom_false_positive_rate` 折算 `bits_per_key` 时会导致过滤器失配或无效内存峰值.

## 2. 最终决策

1. **`SuperVersion` 直索引 `LevelReaderTable`**:
   - 在构建 `SuperVersion` 时即按层级预解析并平铺为 `LevelReaderTable`, `get`/`multi_get`/`key_exists` 直接通过层级与槽位偏移 O(1) 访问预打开的 `Arc<SSTableReader>`, 绕开热路径 `SstReaderCache` 哈希探针.
2. **前向扫描零拷贝与懒定位优化**:
   - `DBIterator` 在前向扫描路径支持零拷贝借用底层 `MemTable` / `SSTable` 值切片 (`value()`), 减少中间 `Vec<u8>` 分配;
   - `BlockIterator` 维护顺序步进的懒 `restart_index` 游标, 连续前向 `next()` 免除每次回溯重启点数组;
   - `Compaction` / `DBIterator` 的多路归并 `MergingIterator` 在子迭代器数量 `<= 4` 时走线性最小扫描, 超过 `4` 个子迭代器时自动切换为最小二叉堆 (`BinaryHeap`), 兼顾小扇入低常数与大扇入 `O(log K)` 复杂度.
3. **`BlockCache::with_parsed` 零克隆借用与只读探测**:
   - `BlockCache::with_parsed` 在分片读锁保护下直接将已解析对象 (`Arc<dyn Any + Send + Sync>`) 借用给调用方回调, 避免 `Arc::clone` 原子计数争用, 并在 `capacity == 0` 禁用缓存时同样正确累加 `lookups` / `misses` 统计;
   - `BlockCache::get_internal` 命中 `HitParsed` 路径时通过只读 `peek_raw_readonly` 读取原始块字节, 避免不必要地升级分片写锁.
4. **流式 `BlockedBloom2FilterPolicy` 与 FPR 尺寸折算**:
   - 新增流式 `BlockedBloom2FilterPolicy`, 在 `SSTableBuilder` 追加 Key 时在线计算并累积哈希状态, 通过 `from_false_positive_rate` 按标准公式 (`-ln(fpr) / (ln(2)^2)`) 将 `bloom_false_positive_rate` 精确换算为 `bits_per_key`.

## 3. 否决的备选方案

- **备选方案 A: 所有 `SSTable` 读取统一走全局 `SstReaderCache` 并在热路径缓存线程局部 `HashMap`**:
  - **否决原因**: 线程局部映射容易在 `Compaction` 换代后持有过期文件引用并增加 `SuperVersion` 生命周期推理难度; 在不可变 `SuperVersion` 构建期直接绑定 `LevelReaderTable` 天然与 `SuperVersion` 同生共死, 零额外失效逻辑.
- **备选方案 B: 对任意子迭代器个数一律使用 `BinaryHeap`**:
  - **否决原因**: `L0` 仅 2~4 个文件时堆维护 (`sift_down` + 分支预测失败) 比线性比较慢; 以 `4` 为界切换可同时覆盖常见小 `L0` 与大扇入场景.

## 4. 影响与妥协代价

- **正面收益**: 点查热路径消除多余哈希探针与 `Arc` 原子引用计数争用; 前向扫描实现值切片零拷贝与重启点懒更新; `BlockCache` 在只读命中与零容量配置下的观测语义一致.
- **妥协代价**: `SuperVersion` 安装时需预填充 `LevelReaderTable` (由后台安装线程承担, 不影响前台读); `BlockedBloom2` 与旧版 `BlockedBloom` 过滤器格式需在 `MetaIndex` 名称上区分兼容以支持平滑读取历史 SST.
