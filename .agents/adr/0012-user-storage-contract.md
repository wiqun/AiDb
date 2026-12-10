---
status: Superseded
date: 2026-11-26
components: [tests]
related: []
supersedes:
superseded_by: 0015-blackbox-db-bench-and-python-orchestrator
reason:
---

# ADR-0001: 引擎无关双层用户存储契约与 RocksDB 黄金标尺

## 1. 问题与背景

`AiDb` 与 `RocksDB` 属于嵌入式 Rust/C++ 存储引擎, 不像 Redis/AiKv 拥有天然统一的网络线协议. 若直接在黑盒测试中 `use aidb::*;` 编写断言, 极易在无意中迎合 `AiDb` 自身实现细节甚至重复其隐含缺陷; 同时 `AiDb` 还承载了 `AiKv` 宿主所需的若干扩展回调 (`filter_with_reader`, `CompactionRemovalListener`, `MergeOutput::Delete`), 在 `RocksDB` 标准 C API 中并无直接等价物.

## 2. 最终决策

在 `.agents/tests/src/contract/` 建立完全独立于具体引擎的**双层用户存储契约**:

1. **Layer A (`CoreContract`)**: 通过 GAT `KvEngine`, `KvSnapshot<'a>`, `KvIterator`, `ExternalSstWriter` 抽象嵌入式 LSM 核心能力, 严禁测试与基准代码 `import aidb` 或 `import rocksdb`; 同一套 `standard` 与 `destructive` 用例同时实例化 `AiDb` 与 `RocksDB` 两个后端执行.
2. **Layer B (`ExtensionContract`)**: 将 `filter_with_reader`, `CompactionRemovalListener` 与 `MergeOutput::Delete` 显式收敛至 `KvEngineExtensions`, 由 `AiDb` 独立验收, 不强迫 `RocksDB` 适配器模拟不存在的 C API.
3. **双向纠偏机制**: 当 `CoreContract` 用例在 `RocksDB` 失败时优先审视契约或适配器是否写偏; 当 `RocksDB` 通过而 `AiDb` 失败时, 只读溯源定位真实引擎缺陷, 在对应黑盒套件就地补入标注 `[Regression]` 的最小复现用例并交由引擎主仓修复.

## 3. 否决的备选方案

- **备选方案 A: 测试代码直接调用 `aidb::*`, 仅在基准中引入 `RocksDB`**:
  - **放弃原因**: 无法保证功能测试独立于 `AiDb` 实现, 失去了用 `RocksDB` 反向校验用户标准正确性的能力.
- **备选方案 B: 仅编写基于自身 API 的自校验或旧版回归测试**:
  - **放弃原因**: 自校验容易在无意中复刻同一套实现假设与隐含缺陷, 而旧版实现往往缺少 `ColumnFamily`, `MergeOperator` 与 `SstFileWriter` 等能力, 无法替代行业基准 `RocksDB` 作为独立正确性标尺.

## 4. 影响与妥协代价

- **获得收益**: 测试用例与基准负载完全引擎无关, `RocksDB` 自动充当用户标准黄金标尺; 契约边界清晰可审计.
- **妥协与限制**: 需要维护一层薄 `Contract` Trait 与薄双引擎适配器, 且编译 `rocksdb` 依赖本机安装 `libclang-dev`.
