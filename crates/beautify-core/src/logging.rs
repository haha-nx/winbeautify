//! `tracing` setup shared by the tray host and any standalone debug binary.

use crate::paths;

/// Third-party crates that are chatty even at `debug`.
///
/// The filter is *the configured level for everything*, with these quietened.
/// The previous shape — a level per workspace crate, listed by name — was a trap
/// that has now caught three crates in a row: a directive matches a target as a
/// module path, so a crate that is not named is silent, and `beautify_snip`,
/// `beautify_settings` and `beautify_flyout` each lost their warnings and errors
/// (including the one that would have explained why a window never appeared).
/// Listing what to *silence* means a new crate is covered the day it is added.
const QUIET: [&str; 8] = [
    "winit",
    "tao",
    "wry",
    "tauri",
    "muda",
    "tray_icon",
    "hyper",
    "mio",
];

/// The default filter directives for `level`.
pub fn directives(level: &str) -> String {
    let mut directives = level.to_string();
    for krate in QUIET {
        directives.push_str(&format!(",{krate}=warn"));
    }
    directives
}

const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
const LOG_MAX_BACKUPS: usize = 2;

struct RollingFileWriter {
    path: std::path::PathBuf,
    max_bytes: u64,
    max_backups: usize,
    written: u64,
    file: Option<std::fs::File>,
}

impl RollingFileWriter {
    fn open(path: std::path::PathBuf, max_bytes: u64, max_backups: usize) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes,
            max_backups,
            written,
            file: Some(file),
        })
    }

    fn archive_path(base: &std::path::Path, index: usize) -> std::path::PathBuf {
        let stem = base
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("winbeautify");
        let ext = base.extension().and_then(|e| e.to_str()).unwrap_or("log");
        base.with_file_name(format!("{stem}.{index}.{ext}"))
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None;
        for idx in (1..=self.max_backups).rev() {
            let dst = Self::archive_path(&self.path, idx);
            if idx == self.max_backups {
                let _ = std::fs::remove_file(&dst);
            }
            let src = if idx == 1 {
                self.path.clone()
            } else {
                Self::archive_path(&self.path, idx - 1)
            };
            if src.exists() {
                let _ = std::fs::remove_file(&dst);
                let _ = std::fs::rename(&src, &dst);
            }
        }
        let fresh = std::fs::File::create(&self.path)?;
        self.file = Some(fresh);
        self.written = 0;
        Ok(())
    }
}

impl std::io::Write for RollingFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written > 0 && self.written + buf.len() as u64 > self.max_bytes {
            let _ = self.rotate();
        }
        let file = match self.file.as_mut() {
            Some(f) => f,
            None => {
                self.file = Some(std::fs::File::create(&self.path)?);
                self.written = 0;
                self.file.as_mut().unwrap()
            }
        };
        let n = file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

/// Install the global subscriber.
///
/// File logging rotates at 2 MB (keeping `.1.log` and `.2.log` archives). In
/// debug builds logs also mirror to stderr so console launches remain readable.
pub fn init(level: &str, to_file: bool) {
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::EnvFilter;

    // `RUST_LOG` wins so a user can debug without editing config.toml.
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(directives(level)));

    let registry = tracing_subscriber::registry().with(filter);

    if to_file {
        let dir = paths::logs_dir();
        if std::fs::create_dir_all(&dir).is_ok() {
            match RollingFileWriter::open(
                dir.join("winbeautify.log"),
                LOG_MAX_BYTES,
                LOG_MAX_BACKUPS,
            ) {
                Ok(writer) => {
                    let file_layer = tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_writer(std::sync::Mutex::new(writer));
                    #[cfg(debug_assertions)]
                    let _ = registry
                        .with(file_layer)
                        .with(tracing_subscriber::fmt::layer().with_ansi(false))
                        .try_init();
                    #[cfg(not(debug_assertions))]
                    let _ = registry.with(file_layer).try_init();
                    return;
                }
                Err(e) => eprintln!("WinBeautify: cannot open log file: {e}"),
            }
        }
    }

    let _ = registry
        .with(tracing_subscriber::fmt::layer().with_ansi(false))
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_filter_covers_every_crate_by_default() {
        let text = directives("debug");
        // No workspace crate is named, so none can be forgotten: a crate added
        // tomorrow inherits the configured level.
        assert!(
            !text.contains("beautify_"),
            "our own crates must not need an entry: {text}"
        );
        assert!(text.starts_with("debug,"), "the level leads: {text}");
        // …and the noisy ones are quietened.
        for krate in ["winit", "tauri", "wry"] {
            assert!(
                text.contains(&format!("{krate}=warn")),
                "{krate} should be quietened: {text}"
            );
        }
    }

    #[test]
    fn the_configured_level_is_the_one_used() {
        assert!(directives("info").starts_with("info,"));
        assert!(directives("warn").starts_with("warn,"));
    }

    #[test]
    fn rolling_file_rotates_when_exceeding_max_bytes() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("wb-roll-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let log = dir.join("winbeautify.log");
        let mut writer = RollingFileWriter::open(log.clone(), 64, 2).unwrap();
        writer.write_all(&[b'a'; 40]).unwrap();
        writer.write_all(&[b'b'; 40]).unwrap();
        writer.write_all(&[b'c'; 40]).unwrap();
        writer.flush().unwrap();
        drop(writer);

        assert!(log.exists());
        assert!(dir.join("winbeautify.1.log").exists());
        assert!(dir.join("winbeautify.2.log").exists());
        assert_eq!(std::fs::read(&log).unwrap().len(), 40);
        assert_eq!(std::fs::read(dir.join("winbeautify.1.log")).unwrap().len(), 40);
        assert_eq!(std::fs::read(dir.join("winbeautify.2.log")).unwrap().len(), 40);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
