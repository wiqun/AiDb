# common: 同步文件系统与故障注入抽象规约

定义全同步 `FileSystem` Trait 族, 生产默认实现 `PosixFs` 以及可注入测试代理 `FaultFs`. 对应测试见 [filesystem-test.md](./filesystem-test.md).

## 1. 核心机制

```mermaid
flowchart LR
    Engine["wal / manifest / sstable / db"] --> Trait["Arc dyn FileSystem"]
    Trait -->|生产默认| Posix["PosixFs (std::fs + read_at)"]
    Trait -->|故障测试| Fault["FaultFs (FaultRule 注入代理)"]
    Fault --> Posix
```

- **全同步零全局状态**: 所有文件 I/O 均通过显式注入的 `Arc<dyn FileSystem>` 执行, 全仓遵守 `#![forbid(unsafe_code)]`, 不使用全局静态文件描述符或路径注册表.
- **确定性故障注入**: `FaultFs` 拦截写, 刷盘, 重命名与读操作, 在无需内核故障注入工具的情况下确定性复现断电 torn write, `ENOSPC`, `fsync` 失败与介质静默损坏.

## 2. 数据结构与接口定义

### 核心文件 Trait 族

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadSpan {
    pub offset: u64,
    pub len: usize,
}

pub struct FileReadRequest<'a> {
    pub file: &'a dyn RandomAccessFile,
    pub span: ReadSpan,
}

pub trait RandomAccessFile: Send + Sync {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn read_multi_at(&self, spans: &[ReadSpan]) -> Vec<Result<bytes::Bytes>>;
    fn len(&self) -> Result<u64>;
}

pub trait SequentialFile: Send {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
}

pub trait WritableFile: Send {
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
    fn write_all_vectored(&mut self, slices: &[&[u8]]) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
    fn sync_data(&mut self) -> Result<()>;
    fn sync_all(&mut self) -> Result<()>;
    fn truncate(&mut self, size: u64) -> Result<()>;
    fn allocate(&mut self, len: u64) -> Result<()>;
}

pub trait FileLock: Send + Sync {}

pub trait FileSystem: Send + Sync {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>>;
    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>>;
    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>>;
    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>>;
    fn rename(&self, from: &Path, to: &Path) -> Result<()>;
    fn remove_file(&self, path: &Path) -> Result<()>;
    fn remove_dir_all(&self, path: &Path) -> Result<()>;
    fn create_dir_all(&self, path: &Path) -> Result<()>;
    fn exists(&self, path: &Path) -> bool;
    fn metadata_len(&self, path: &Path) -> Result<u64>;
    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>>;
    fn hard_link(&self, src: &Path, dst: &Path) -> Result<()>;
    fn sync_dir(&self, path: &Path) -> Result<()>;
    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>>;
    fn read_multi_at(&self, requests: &[FileReadRequest<'_>]) -> Vec<Result<bytes::Bytes>>;
}
```

### `FaultFs` 故障规则定义

| 规则枚举变体 | 核心字段 | 注入行为与边界 |
| :--- | :--- | :--- |
| `FailAfterBytes` | `path_prefix: PathBuf`, `limit_bytes: u64`, `partial_write: bool` | 匹配路径写入累计超过阈值时返回模拟磁盘满 `Error::Io`; `partial_write = true` 时先写入剩余配额字节再报错 (模拟 torn write) |
| `FailOnSync` | `path_prefix: PathBuf` | 匹配路径调用 `sync_data` / `sync_all` / `sync_dir` 时返回 `Error::Io` |
| `FailOnRename` | `path_prefix: PathBuf` | 目标或源路径匹配时在 `rename` 返回 `Error::Io` |
| `InjectReadCorruption` | `path_prefix: PathBuf`, `offset: u64`, `xor_mask: u8` | 匹配路径读取涵盖 `offset` 时对返回字节执行 `^= xor_mask` |
| `DropUnsyncedOnCrash` | `path_prefix: PathBuf` | 在调用 `simulate_crash()` 时将未调用过 `sync_data`/`sync_all` 的尾部写入截断回退至上次已持久化长度 |

## 3. 行为约定

- **`PosixFs` 并发读**: `RandomAccessFile::read_exact_at` 基于 `std::os::unix::fs::FileExt::read_at` 实现无游标状态并发 `pread`, 读到 `0` 字节未满 `buf` 时返回 `Error::Io(UnexpectedEof)`; `read_multi_at` 按请求顺序返回逐项 `Result<bytes::Bytes>` (单个越界请求失败不吞掉其它请求结果). `PosixRandomAccessFile::read_multi_at` 对单请求直接读, 对输入已按偏移递增且相邻/重叠的请求合并为一次连续 `read_exact_at` 并以 `Bytes::slice` 切回逐项结果, 其余相邻或重叠请求排序合并并在合并组读失败时回退逐项读取以保持逐项错误隔离; 零长度请求返回空 `Bytes`.
- **批量读聚合**: `RandomAccessFile::read_multi_at` 默认逐项回退 `read_exact_at`; `FileSystem::read_multi_at` 以底层文件句柄身份聚合同文件请求并委托其批量读, 保持跨文件请求的原始顺序与逐项错误隔离, 供外置 `DirectIoFs`/`IoUringFs` 适配器覆盖实现.
- **`PosixFs` 目录独占锁**: `lock_exclusive` 创建或打开 `LOCK` 文件并调用标准库原生非阻塞排他锁 (`std::fs::File::try_lock()`), `TryLockError::WouldBlock` 冲突统一映射为 `Error::Busy`; 返回的 `Box<dyn FileLock>` 在 `Drop` 时自动解锁并关闭句柄.
- **`PosixFs` 预分配**: `WritableFile::allocate` 在长度增长时先 `set_len` 再以 `write_all_at` 零填充并 `sync_all`, 将区间转为已写 extent 且保持文件游标不变; 错误直接透传, 不依赖平台 `fallocate` 或 `unsafe`.
- **`FaultFs` 可观测性与向量化写语义**: 提供 `set_rules`, `clear_rules`, `sync_count()`, `write_bytes()` 与 `simulate_crash()` 供白盒测试断言落盘时序与崩溃一致性; `FaultWritable::write_all_vectored` 与 `write_all` 保持等价的 `FailAfterBytes` 判定 (`partial_write = false` 原子拒绝不落盘, `partial_write = true` 按剩余配额精确截断后返回 `Error::Io`).
