use chrono::Local;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug = 10,
    Info = 20,
    Warn = 30,
    Error = 40,
}

impl LogLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoggerOptions {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub mirror_to_console: bool,
    pub min_level: LogLevel,
}

impl LoggerOptions {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: 5 * 1024 * 1024,
            mirror_to_console: false,
            min_level: LogLevel::Info,
        }
    }
}

struct LoggerInner {
    dir: PathBuf,
    current_date: String,
    file: File,
    size: u64,
    max_bytes: u64,
    mirror_to_console: bool,
    min_level: LogLevel,
}

impl LoggerInner {
    fn file_path_for(dir: &Path, date: &str) -> PathBuf {
        dir.join(format!("facet-{date}.log"))
    }

    fn open_for_date(dir: &Path, date: &str) -> io::Result<(File, u64)> {
        let path = Self::file_path_for(dir, date);
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok((file, size))
    }

    fn maybe_rotate_or_roll_day(&mut self, today: &str) {
        if self.current_date != today {
            if let Ok((file, size)) = Self::open_for_date(&self.dir, today) {
                self.file = file;
                self.size = size;
                self.current_date = today.to_string();
            }
        }
        if self.size >= self.max_bytes {
            let current_path = Self::file_path_for(&self.dir, &self.current_date);
            let backup_path = self.dir.join(format!("facet-{}.log.1", self.current_date));
            let _ = self.file.flush();
            let _ = fs::rename(&current_path, &backup_path);
            if let Ok((file, size)) = Self::open_for_date(&self.dir, &self.current_date) {
                self.file = file;
                self.size = size;
            }
        }
    }
}

#[derive(Clone)]
pub struct Logger {
    inner: Option<Arc<Mutex<LoggerInner>>>,
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logger")
            .field("active", &self.inner.is_some())
            .finish()
    }
}

impl Logger {
    pub fn new(options: LoggerOptions) -> io::Result<Self> {
        fs::create_dir_all(&options.dir)?;
        let today = Local::now().format("%Y-%m-%d").to_string();
        let (file, size) = LoggerInner::open_for_date(&options.dir, &today)?;
        let mut inner = LoggerInner {
            dir: options.dir,
            current_date: today.clone(),
            file,
            size,
            max_bytes: options.max_bytes.max(1024),
            mirror_to_console: options.mirror_to_console,
            min_level: options.min_level,
        };
        inner.maybe_rotate_or_roll_day(&today);
        Ok(Self {
            inner: Some(Arc::new(Mutex::new(inner))),
        })
    }

    pub fn silent() -> Self {
        Self { inner: None }
    }

    pub fn log(&self, level: LogLevel, message: &str) {
        let Some(arc) = &self.inner else {
            return;
        };
        let now = Local::now();
        let today = now.format("%Y-%m-%d").to_string();
        let timestamp = now.to_rfc3339();
        let line = format!("{timestamp} [{}] {message}\n", level.as_str());

        if let Ok(mut guard) = arc.lock() {
            if level < guard.min_level {
                return;
            }
            guard.maybe_rotate_or_roll_day(&today);
            if guard.file.write_all(line.as_bytes()).is_ok() {
                let _ = guard.file.flush();
                guard.size += line.len() as u64;
            }
            if guard.mirror_to_console {
                if level >= LogLevel::Warn {
                    eprint!("{line}");
                } else {
                    print!("{line}");
                }
            }
        }
    }

    pub fn debug(&self, message: impl AsRef<str>) {
        self.log(LogLevel::Debug, message.as_ref());
    }

    pub fn info(&self, message: impl AsRef<str>) {
        self.log(LogLevel::Info, message.as_ref());
    }

    pub fn warn(&self, message: impl AsRef<str>) {
        self.log(LogLevel::Warn, message.as_ref());
    }

    pub fn error(&self, message: impl AsRef<str>) {
        self.log(LogLevel::Error, message.as_ref());
    }
}
