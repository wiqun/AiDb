//! 全同步文件系统 Trait 族与 `PosixFs` 生产实现.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{IoSlice, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::common::error::{Error, Result};

/// 支持无状态并发随机读的文件句柄.
pub trait RandomAccessFile: Send + Sync {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn len(&self) -> Result<u64>;
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// 顺序只读文件句柄.
pub trait SequentialFile: Send {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
}

/// 顺序可写文件句柄.
pub trait WritableFile: Send {
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
    fn write_all_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<()> {
        for b in bufs {
            if !b.is_empty() {
                self.write_all(b)?;
            }
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()>;
    fn sync_data(&mut self) -> Result<()>;
    fn sync_all(&mut self) -> Result<()>;
    fn truncate(&mut self, size: u64) -> Result<()>;
    fn allocate(&mut self, len: u64) -> Result<()>;
}

/// 目录独占锁句柄 (`Drop` 时自动解锁并释放).
pub trait FileLock: Send + Sync {}

/// 全同步文件系统抽象.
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
}

/// 默认零开销 POSIX 同步文件系统实现.
#[derive(Debug, Default, Clone, Copy)]
pub struct PosixFs;

impl PosixFs {
    pub fn new() -> Self {
        Self
    }
}

struct PosixRandomAccessFile {
    file: File,
}

impl RandomAccessFile for PosixRandomAccessFile {
    fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.file.read_at(buf, offset)?;
            if n == 0 {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in read_exact_at",
                )));
            }
            buf = &mut buf[n..];
            offset += n as u64;
        }
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

struct PosixSequentialFile {
    file: File,
}

impl SequentialFile for PosixSequentialFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        Ok(self.file.read(buf)?)
    }
}

struct PosixWritableFile {
    file: File,
}

impl WritableFile for PosixWritableFile {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        Ok(self.file.write_all(data)?)
    }

    fn write_all_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<()> {
        let mut idx = 0usize;
        while idx < bufs.len() && bufs[idx].is_empty() {
            idx += 1;
        }
        if idx >= bufs.len() {
            return Ok(());
        }
        let slice = &bufs[idx..];
        let total: usize = slice.iter().map(|b| b.len()).sum();
        if total == 0 {
            return Ok(());
        }
        let written = loop {
            match self.file.write_vectored(slice) {
                Ok(n) if n == total => return Ok(()),
                Ok(0) => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write whole vectored buffer",
                    )));
                }
                Ok(n) => break n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        };
        let mut owned: Vec<IoSlice<'_>> = slice.to_vec();
        let mut cur: &mut [IoSlice<'_>] = &mut owned;
        IoSlice::advance_slices(&mut cur, written);
        while !cur.is_empty() {
            match self.file.write_vectored(cur) {
                Ok(0) => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write whole vectored buffer",
                    )));
                }
                Ok(n) => IoSlice::advance_slices(&mut cur, n),
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(self.file.flush()?)
    }

    fn sync_data(&mut self) -> Result<()> {
        Ok(self.file.sync_data()?)
    }

    fn sync_all(&mut self) -> Result<()> {
        Ok(self.file.sync_all()?)
    }

    fn truncate(&mut self, size: u64) -> Result<()> {
        self.file.flush()?;
        Ok(self.file.set_len(size)?)
    }

    fn allocate(&mut self, len: u64) -> Result<()> {
        let cur = self.file.metadata()?.len();
        if len > cur {
            self.file.set_len(len)?;
        }
        Ok(())
    }
}

struct PosixFileLock {
    _file: File,
}

impl FileLock for PosixFileLock {}

impl FileSystem for PosixFs {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>> {
        let file = File::open(path)?;
        Ok(Arc::new(PosixRandomAccessFile { file }))
    }

    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>> {
        let file = File::open(path)?;
        Ok(Box::new(PosixSequentialFile { file }))
    }

    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Box::new(PosixWritableFile { file }))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Box::new(PosixWritableFile { file }))
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        Ok(fs::rename(from, to)?)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        Ok(fs::remove_file(path)?)
    }

    fn remove_dir_all(&self, path: &Path) -> Result<()> {
        Ok(fs::remove_dir_all(path)?)
    }

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        Ok(fs::create_dir_all(path)?)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn metadata_len(&self, path: &Path) -> Result<u64> {
        Ok(fs::metadata(path)?.len())
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(path)? {
            entries.push(entry?.path());
        }
        Ok(entries)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<()> {
        Ok(fs::hard_link(src, dst)?)
    }

    fn sync_dir(&self, path: &Path) -> Result<()> {
        let dir = File::open(path)?;
        dir.sync_all()?;
        Ok(())
    }

    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Box::new(PosixFileLock { _file: file })),
            Err(TryLockError::WouldBlock) => Err(Error::Busy(format!(
                "lock already held: {}",
                path.display()
            ))),
            Err(TryLockError::Error(e)) => Err(Error::Io(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn posix_random_access_concurrent_and_eof() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PosixFs::new();
        let path = dir.path().join("data.bin");

        let mut wf = fs.create_writable(&path).unwrap();
        let payload: Vec<u8> = (0..16384u32).map(|i| (i & 0xff) as u8).collect();
        wf.write_all(&payload).unwrap();
        wf.sync_all().unwrap();
        drop(wf);

        let raf = fs.open_random_access(&path).unwrap();
        assert_eq!(raf.len().unwrap(), 16384);

        let handles: Vec<_> = (0..4)
            .map(|t| {
                let r = Arc::clone(&raf);
                let expected = payload.clone();
                thread::spawn(move || {
                    let mut buf = vec![0u8; 1024];
                    let off = (t * 4096) as u64;
                    r.read_exact_at(off, &mut buf).unwrap();
                    assert_eq!(buf, expected[off as usize..off as usize + 1024]);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let mut over = [0u8; 64];
        assert!(matches!(
            raf.read_exact_at(16350, &mut over),
            Err(Error::Io(_))
        ));
    }

    #[test]
    fn posix_lock_exclusive_and_rename_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PosixFs::new();
        let lock_path = dir.path().join("LOCK");

        let guard = fs.lock_exclusive(&lock_path).unwrap();
        assert!(matches!(fs.lock_exclusive(&lock_path), Err(Error::Busy(_))));
        drop(guard);
        assert!(fs.lock_exclusive(&lock_path).is_ok());

        let tmp = dir.path().join("CURRENT.tmp");
        let cur = dir.path().join("CURRENT");
        let link = dir.path().join("CURRENT.link");
        let mut wf = fs.create_writable(&tmp).unwrap();
        wf.write_all(b"MANIFEST-000001\n").unwrap();
        wf.sync_all().unwrap();
        fs.rename(&tmp, &cur).unwrap();
        fs.sync_dir(dir.path()).unwrap();
        fs.hard_link(&cur, &link).unwrap();
        fs.remove_file(&cur).unwrap();

        let raf = fs.open_random_access(&link).unwrap();
        let mut buf = vec![0u8; 16];
        raf.read_exact_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"MANIFEST-000001\n");
    }

    #[test]
    fn posix_write_all_vectored_handles_empty_leading_and_multi_slices() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PosixFs::new();
        let path = dir.path().join("vectored.bin");

        let s1 = vec![0x11u8; 1024];
        let s2 = vec![0x22u8; 32 * 1024];
        let s3 = vec![0x33u8; 9000];
        let iov = [
            IoSlice::new(&[]),
            IoSlice::new(&s1),
            IoSlice::new(&[]),
            IoSlice::new(&s2),
            IoSlice::new(&s3),
        ];

        let mut wf = fs.create_writable(&path).unwrap();
        wf.write_all_vectored(&iov).unwrap();
        wf.flush().unwrap();
        drop(wf);

        let actual = std::fs::read(&path).unwrap();
        let mut expected = Vec::with_capacity(s1.len() + s2.len() + s3.len());
        expected.extend_from_slice(&s1);
        expected.extend_from_slice(&s2);
        expected.extend_from_slice(&s3);
        assert_eq!(actual, expected);
    }
}
