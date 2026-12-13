//! 服务模式日志文件的按大小轮转写入器。
//!
//! Windows 服务（以及 systemd 下用 `StandardOutput=file` 的部署）没有日志收集器，
//! 日志只能落盘。纯追加写法在上线 30 天内必然把系统盘写满——写满之后不只是服务挂，
//! 整机都受影响。这里自带一份最小的 size-based 轮转，不引入 `tracing-appender`
//! （它的 `rolling::hourly` 只按时间切，按大小切还得自己配 `RollingFileAppender` 的
//! `Rotation`，依赖体积与配置面都更大）。
//!
//! 语义刻意做成「当前文件写满就换」而不是「按天归档」：
//!
//! - 单文件上限 `max_bytes`（默认 32 MiB），保留 `keep` 份历史（默认 5），
//!   最坏占用 `(keep + 1) × max_bytes`，磁盘上限是可预测的；
//! - 轮转后依次改名为 `<name>.log.1 … <name>.log.<keep>`，越新的编号越小，
//!   `tail -f` 盯当前文件、`grep` 扫历史都符合直觉；
//! - 单行超过上限时**照写不轮转**：否则一条超长日志会触发「刚打开就轮转」的死循环；
//! - 进程重启时用文件实际大小初始化计数（`append` 打开），不会因为重启把计数清零
//!   而永远等不到轮转。
//!
//! 并发模型与 `tracing_subscriber` 的 `MakeWriter` 约定一致：每次事件取一个轻量句柄，
//! 真正写文件时拿锁。日志量远低于数据面，锁竞争不是瓶颈；一致的顺序比吞吐重要。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 单文件默认上限：32 MiB
pub const DEFAULT_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// 默认保留的历史份数
pub const DEFAULT_KEEP: usize = 5;

/// 轮转写入器（可克隆，内部共享同一份文件句柄与计数）
#[derive(Clone)]
pub struct RotatingWriter {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    path: PathBuf,
    file: File,
    /// 当前文件已写字节数（打开时按文件实际大小初始化）
    written: u64,
    max_bytes: u64,
    keep: usize,
}

impl std::fmt::Debug for RotatingWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.inner.lock() {
            Ok(inner) => f
                .debug_struct("RotatingWriter")
                .field("path", &inner.path)
                .field("written", &inner.written)
                .field("max_bytes", &inner.max_bytes)
                .field("keep", &inner.keep)
                .finish(),
            Err(_) => f.debug_struct("RotatingWriter").finish_non_exhaustive(),
        }
    }
}

impl RotatingWriter {
    /// 打开（必要时创建目录与文件）；`keep` 至少为 1，`max_bytes` 至少为 1 KiB
    pub fn open(path: impl Into<PathBuf>, max_bytes: u64, keep: usize) -> io::Result<Self> {
        let path = path.into();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = open_append(&path)?;
        let written = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                path,
                file,
                written,
                max_bytes: max_bytes.max(1024),
                keep: keep.max(1),
            })),
        })
    }

    /// 当前文件路径（排障与测试用）
    pub fn path(&self) -> PathBuf {
        self.lock().path.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl Inner {
    /// 当前文件改名为 `.1`，历史依次后移，最老的一份丢弃
    ///
    /// 先删目标再改名：Windows 的 `rename` 在目标已存在时直接失败，而 POSIX 会覆盖——
    /// 不显式删就会变成「Windows 上第一份历史永远不更新、日志悄悄只留一个 `.1`」。
    fn rotate(&mut self) -> io::Result<()> {
        let base = self.path.clone();
        for index in (1..=self.keep).rev() {
            let from = history_path(&base, index - 1);
            let to = history_path(&base, index);
            if index == self.keep {
                remove_if_exists(&to)?;
            }
            match std::fs::rename(&from, &to) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        self.file = open_append(&base)?;
        self.written = 0;
        Ok(())
    }
}

/// `index = 0` 是当前文件，`index >= 1` 是历史文件
fn history_path(base: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return base.to_path_buf();
    }
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

impl Write for RotatingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.lock();
        // `written > 0` 是必须的：单行超过上限时若仍要轮转，就会「打开→写满→再轮转」
        // 无限循环，最后只剩一个被反复改名的空文件
        if inner.written > 0 && inner.written + buf.len() as u64 > inner.max_bytes {
            inner.rotate()?;
        }
        let written = inner.file.write(buf)?;
        inner.written += written as u64;
        Ok(written)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        // 默认实现会反复调用 `write`：一轮日志行被拆到轮转前后会导致文件交错，
        // 因此整块写入并在写满前先轮转
        let mut inner = self.lock();
        if inner.written > 0 && inner.written + buf.len() as u64 > inner.max_bytes {
            inner.rotate()?;
        }
        inner.file.write_all(buf)?;
        inner.written += buf.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.lock().file.flush()
    }
}

impl<'a> tracing_subscriber::fmt::writer::MakeWriter<'a> for RotatingWriter {
    type Writer = RotatingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "frl-logfile-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        dir
    }

    /// 写满就轮转：当前文件变小、历史文件按 `.1` 递增、内容不丢
    #[test]
    fn rotates_when_size_is_exceeded() {
        let dir = temp_dir("rotate");
        let path = dir.join("logs").join("frl.log");
        let mut writer = RotatingWriter::open(&path, 1024, 2).expect("打开日志");

        // 每条 300 字节、上限 1024：每 3 条写满一份，第 4 条触发轮转；10 条正好两轮
        for round in 0..10 {
            writer
                .write_all(format!("{round:02}").as_bytes())
                .expect("写日志");
            writer.write_all(&[b'x'; 296]).expect("写日志");
            writer.write_all(b"\n").expect("写日志");
            writer.flush().expect("刷新");
        }

        let current = std::fs::metadata(&path).expect("当前文件存在").len();
        assert!(current <= 1024, "当前文件不应超过上限，实际 {current}");
        assert!(path.with_extension("log.1").exists(), "应有第一份历史");
        assert!(path.with_extension("log.2").exists(), "应有第二份历史");
        assert!(
            !path.with_extension("log.3").exists(),
            "keep = 2 时不应保留第三份历史"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 重启后按实际大小继续计数：不能因为重开文件把计数清零而永不轮转
    #[test]
    fn resumes_size_after_reopen() {
        let dir = temp_dir("reopen");
        let path = dir.join("frl.log");
        {
            let mut writer = RotatingWriter::open(&path, 1024, 2).expect("打开日志");
            writer.write_all(&[b'a'; 900]).expect("写日志");
            writer.flush().expect("刷新");
        }
        {
            let mut writer = RotatingWriter::open(&path, 1024, 2).expect("重新打开");
            writer.write_all(&[b'b'; 200]).expect("写日志");
            writer.flush().expect("刷新");
        }
        assert!(
            path.with_extension("log.1").exists(),
            "重开后 900 + 200 越过上限，必须轮转"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 单行超过上限时照写：不能「打开即轮转」空转
    #[test]
    fn oversized_single_write_does_not_loop() {
        let dir = temp_dir("oversize");
        let path = dir.join("frl.log");
        let mut writer = RotatingWriter::open(&path, 1024, 1).expect("打开日志");
        writer.write_all(&[b'z'; 4096]).expect("写超长日志");
        writer.flush().expect("刷新");
        let current = std::fs::metadata(&path).expect("当前文件存在").len();
        assert_eq!(current, 4096, "超长行必须落在当前文件里");
        assert!(
            !path.with_extension("log.1").exists(),
            "首次写入不应触发轮转"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 轮转不改名错位：`.1` 永远比 `.2` 新
    #[test]
    fn history_numbering_keeps_newest_first() {
        let dir = temp_dir("order");
        let path = dir.join("frl.log");
        let mut writer = RotatingWriter::open(&path, 1024, 3).expect("打开日志");
        for round in 0..5 {
            writer
                .write_all(&[b'0' + round as u8; 600])
                .expect("写日志");
            writer.flush().expect("刷新");
        }
        let newest = std::fs::read(path.with_extension("log.1")).expect("读 .1");
        assert_eq!(newest[0], b'3', "`.1` 应是最近一轮的内容");
        let older = std::fs::read(path.with_extension("log.2")).expect("读 .2");
        assert_eq!(older[0], b'2', "`.2` 应是上一轮的内容");
        let _ = std::fs::remove_dir_all(dir);
    }
}
