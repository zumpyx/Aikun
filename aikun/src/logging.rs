//! 日志初始化:stdout 照旧;设了 `AIKUN_LOG_FILE` 就再往文件里写一份(按大小轮转)。
//!
//! 为什么要落盘:网关的运行日志只进 stdout。部署在 tmux 前台时,日志全落在终端
//! 回滚区里(默认上限 2000 行,几分钟就冲没了)。2026-12-12 排查正式机断网 3
//! 小时的事故时,出事时段的日志一行都没剩下,只能靠库里的 request_log 反推。
//!
//! 这几个开关只认环境变量(`.env` 照常生效),因为日志必须在配置加载之前就
//! 起来:
//! * `AIKUN_LOG_FILE`——日志文件路径;不设就只写 stdout。以 `~` 开头时展开成
//!   home 目录;上级目录不存在会自动创建。
//! * `AIKUN_LOG_MAX_MB`——单个文件的上限,写满后轮转,默认 64。
//! * `AIKUN_LOG_KEEP`——轮转后保留几份旧文件(默认 5):`aikun.log.1` 最新,
//!   `.5` 最旧。
//!
//! 文件这份不带 ANSI 颜色码,格式与重定向到管道时的 stdout 完全一致。

use std::fs::{File, OpenOptions, remove_file};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

/// `AIKUN_LOG_MAX_MB` 的缺省值。
const DEFAULT_MAX_MB: u64 = 64;
/// `AIKUN_LOG_KEEP` 的缺省值。
const DEFAULT_KEEP: u32 = 5;

/// 落盘设置(环境变量解析后的结果;`None` 表示没设 `AIKUN_LOG_FILE`)。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LogFileSettings {
    pub(crate) path: PathBuf,
    pub(crate) max_bytes: u64,
    pub(crate) keep: u32,
}

/// 初始化全局 subscriber。只能调一次,且要在任何日志产生之前。
pub(crate) fn init() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| "aikun=info,tower_http=info".into());
    // 重定向到文件 / 管道 / tmux 回滚时不带 ANSI 颜色码:终端里照常有颜色。
    let stdout_layer = fmt::layer().with_ansi(std::io::stdout().is_terminal());
    let registry = tracing_subscriber::registry()
        .with(filter)
        .with(stdout_layer);
    match LogFileSettings::from_env() {
        Ok(Some(settings)) => {
            match RollingFile::new(settings.path.clone(), settings.max_bytes, settings.keep) {
                Ok(file) => {
                    registry
                        .with(fmt::layer().with_ansi(false).with_writer(file))
                        .init();
                    tracing::info!(
                        "日志同时写入 {}(单文件上限 {} MiB,保留 {} 份)",
                        settings.path.display(),
                        settings.max_bytes / (1024 * 1024),
                        settings.keep
                    );
                }
                Err(e) => {
                    registry.init();
                    tracing::error!(
                        "日志文件 {} 打不开({e}),这次只写 stdout",
                        settings.path.display()
                    );
                }
            }
        }
        Ok(None) => registry.init(),
        Err(e) => {
            registry.init();
            tracing::error!("日志落盘设置有误,这次只写 stdout:{e}");
        }
    }
}

impl LogFileSettings {
    /// 读环境变量:`Ok(None)` = 没设 `AIKUN_LOG_FILE`。
    fn from_env() -> Result<Option<Self>, String> {
        let Some(file) = std::env::var("AIKUN_LOG_FILE").ok() else {
            return Ok(None);
        };
        let max = std::env::var("AIKUN_LOG_MAX_MB").ok();
        let keep = std::env::var("AIKUN_LOG_KEEP").ok();
        Self::parse(&file, max.as_deref(), keep.as_deref())
    }

    /// 解析三个环境变量的取值。文件路径为空 = 不落盘(`Ok(None)`)。
    fn parse(file: &str, max_mb: Option<&str>, keep: Option<&str>) -> Result<Option<Self>, String> {
        let file = file.trim();
        if file.is_empty() {
            return Ok(None);
        }
        let path = expand_tilde(file);
        let max_mb = parse_positive(max_mb, "AIKUN_LOG_MAX_MB", DEFAULT_MAX_MB)?;
        let keep = parse_positive(keep, "AIKUN_LOG_KEEP", DEFAULT_KEEP as u64)?;
        Ok(Some(Self {
            path,
            max_bytes: max_mb.saturating_mul(1024 * 1024),
            keep: keep as u32,
        }))
    }
}

/// 取正整数;没设就用缺省值;设了却不是正整数就报错(别悄悄吞掉配置错误)。
fn parse_positive(value: Option<&str>, name: &str, default: u64) -> Result<u64, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(default),
        Some(v) => v
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{name} 要是正整数,现在是 {v:?}")),
    }
}

/// `~/...` → home 目录;其余原样。
fn expand_tilde(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) if !rest.is_empty() => {
            let home = std::env::var("HOME").unwrap_or_default();
            if home.is_empty() {
                PathBuf::from(path)
            } else {
                Path::new(&home).join(rest)
            }
        }
        _ => PathBuf::from(path),
    }
}

/// 第 `n` 份轮转文件:`aikun.log` → `aikun.log.n`。
fn rotated_path(path: &Path, n: u32) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{n}"));
    path.parent().unwrap_or_else(|| Path::new("")).join(name)
}

/// 文件句柄与已写入的字节数(轮转判据;省掉每条日志一次 `fstat`)。
#[derive(Debug)]
struct Locked {
    file: Option<File>,
    written: u64,
}

/// 按大小轮转的日志文件。每条日志在 [`MakeWriter::make_writer`] 里拿一次锁、
/// 判断是否该轮转,锁随 [`RollingWriter`] 活到这条日志写完——一条日志的多次
/// `write` 不会被别的线程插队。
#[derive(Debug)]
pub(crate) struct RollingFile {
    path: PathBuf,
    max_bytes: u64,
    keep: u32,
    state: Mutex<Locked>,
}

impl RollingFile {
    fn new(path: PathBuf, max_bytes: u64, keep: u32) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = open_append(&path)?;
        let written = file.metadata()?.len();
        Ok(Self {
            path,
            max_bytes,
            keep: keep.max(1),
            state: Mutex::new(Locked {
                file: Some(file),
                written,
            }),
        })
    }

    /// 关掉当前文件 → 旧文件整体后移一位 → 重新打开(空的新文件)。
    fn rotate(&self, state: &mut Locked) {
        // 必须先关句柄:rename 之后继续写会写进旧文件。
        state.file = None;
        // 最旧的一份(第 `keep` 份)被挤掉;然后从新到旧依次后移一位,给 `.1`
        // 腾位置。
        let _ = remove_file(rotated_path(&self.path, self.keep));
        for n in (1..self.keep).rev() {
            let from = rotated_path(&self.path, n);
            if from.exists() && std::fs::rename(&from, rotated_path(&self.path, n + 1)).is_err() {
                // 改不动就别再往后挪了,免得新旧顺序错乱。
                break;
            }
        }
        let _ = std::fs::rename(&self.path, rotated_path(&self.path, 1));
        match open_append(&self.path) {
            Ok(file) => {
                state.written = 0;
                state.file = Some(file);
            }
            Err(_) => {
                // 打不开:这条日志丢弃,下一条再试(make_writer 里会重开)。
                state.written = 0;
            }
        }
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// 一条日志的写入端:持有 [`RollingFile`] 的锁直到写完。
pub(crate) struct RollingWriter<'a> {
    state: MutexGuard<'a, Locked>,
}

impl Write for RollingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(file) = self.state.file.as_mut() else {
            // 文件打不开:丢弃这条日志。日志写不进去没法再靠日志报告,只能这样。
            return Ok(buf.len());
        };
        match file.write(buf) {
            Ok(n) => {
                self.state.written += n as u64;
                Ok(n)
            }
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.state.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for RollingFile {
    type Writer = RollingWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.file.is_none() {
            // 上次轮转后没打开成功:每条日志重试一次。
            if let Ok(file) = open_append(&self.path) {
                state.written = file.metadata().map(|m| m.len()).unwrap_or(0);
                state.file = Some(file);
            }
        } else if state.written >= self.max_bytes {
            self.rotate(&mut state);
        }
        RollingWriter { state }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每次调用建一个独占的临时目录,测试结束删掉。
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aikun-log-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// 环境变量取值:不设 / 空 = 不落盘;`~` 展开;上限与份数取正整数,坏值报错。
    #[test]
    fn settings_parse_from_env_values() {
        assert_eq!(LogFileSettings::parse("", None, None), Ok(None));
        assert_eq!(LogFileSettings::parse("   ", None, None), Ok(None));

        let s = LogFileSettings::parse("aikun.log", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(s.path, PathBuf::from("aikun.log"));
        assert_eq!(s.max_bytes, 64 * 1024 * 1024);
        assert_eq!(s.keep, 5);

        let s = LogFileSettings::parse("logs/aikun.log", Some("2"), Some("3"))
            .unwrap()
            .unwrap();
        assert_eq!(s.max_bytes, 2 * 1024 * 1024);
        assert_eq!(s.keep, 3);

        // HOME 没设的时候原样保留,不 panic
        let s = LogFileSettings::parse("~/aikun.log", None, None)
            .unwrap()
            .unwrap();
        let home = std::env::var("HOME").unwrap_or_default();
        let expected = if home.is_empty() {
            PathBuf::from("~/aikun.log")
        } else {
            Path::new(&home).join("aikun.log")
        };
        assert_eq!(s.path, expected);

        assert!(LogFileSettings::parse("a.log", Some("0"), None).is_err());
        assert!(LogFileSettings::parse("a.log", Some("-1"), None).is_err());
        assert!(LogFileSettings::parse("a.log", Some("big"), None).is_err());
        assert!(LogFileSettings::parse("a.log", None, Some("0")).is_err());
        let err = LogFileSettings::parse("a.log", Some("0"), None).unwrap_err();
        assert!(err.contains("AIKUN_LOG_MAX_MB"), "{err}");
    }

    /// 写满就轮转:`.1` 最新、`.N` 最旧,超出保留份数的丢掉;重启后接着写,
    /// 字节数从文件现有长度继续算。每行 9 字节、上限 40:写满 5 行(45 字节)
    /// 后,第 6 行到来时轮转。
    #[test]
    fn rotates_by_size_and_keeps_newest_files() {
        let dir = temp_dir("rotate");
        let path = dir.join("aikun.log");
        let file = RollingFile::new(path.clone(), 40, 2).unwrap();

        // 每条日志一次 make_writer(与 fmt layer 的用法一致):轮转在这一步判断
        for i in 0..17 {
            writeln!(file.make_writer(), "{i:08}").unwrap();
        }

        let lines =
            |from: u32, to: u32| (from..to).map(|i| format!("{i:08}\n")).collect::<String>();
        assert_eq!(read(&path), lines(15, 17));
        assert_eq!(read(&rotated_path(&path, 1)), lines(10, 15));
        assert_eq!(read(&rotated_path(&path, 2)), lines(5, 10));
        assert!(
            !rotated_path(&path, 3).exists(),
            "只保留 2 份,最早的 0..5 被丢掉"
        );

        // 进程"重启":按现有长度(18)接着算;写到第 20 行时已写满 45 字节,
        // 再轮转一次,整体后移一份
        let file = RollingFile::new(path.clone(), 40, 2).unwrap();
        for i in 17..22 {
            writeln!(file.make_writer(), "{i:08}").unwrap();
        }
        assert_eq!(read(&path), lines(20, 22));
        assert_eq!(read(&rotated_path(&path, 1)), lines(15, 20));
        assert_eq!(read(&rotated_path(&path, 2)), lines(10, 15));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 上级目录不存在时自动创建。
    #[test]
    fn creates_missing_parent_directories() {
        let dir = temp_dir("mkdir");
        let path = dir.join("a/b/c/aikun.log");
        let file = RollingFile::new(path.clone(), 1024, 1).unwrap();
        writeln!(file.make_writer(), "hello").unwrap();
        assert_eq!(read(&path), "hello\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
