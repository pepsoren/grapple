//! grapple's own log: one small text file, `grapple.log` in the data folder (Settings › Advanced › Open data folder).
//! What went wrong is written there and nothing leaves the computer. Tokens never belong in a message; the lines go
//! through [`redact_secrets`](crate::system::redact_secrets) all the same.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber, span};

/// At this size the file becomes `grapple.old.log` and a new one starts.
const MAX_BYTES: u64 = 1024 * 1024;

pub struct FileLog {
    path: PathBuf,
    max: u64,
    file: Mutex<Option<(File, u64)>>,
}

impl FileLog {
    pub fn new(path: PathBuf, max: u64) -> FileLog {
        FileLog { path, max, file: Mutex::new(None) }
    }

    fn open(path: &Path) -> std::io::Result<(File, u64)> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let f = OpenOptions::new().create(true).append(true).open(path)?;
        let len = f.metadata()?.len();
        Ok((f, len))
    }

    /// Writing the log never gets in the way: a full or read-only disk just means no line.
    fn write(&self, line: &str) {
        let mut slot = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|(_, len)| *len > self.max) {
            *slot = None;
            let _ = std::fs::rename(&self.path, self.path.with_extension("old.log"));
        }
        if slot.is_none() {
            *slot = FileLog::open(&self.path).ok();
        }
        if let Some((f, len)) = slot.as_mut()
            && f.write_all(line.as_bytes()).is_ok()
        {
            *len += line.len() as u64;
        }
    }
}

/// The message, then the fields.
#[derive(Default)]
struct Text {
    message: String,
    fields: String,
}

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = match field.name() {
            "message" => write!(self.message, " {value:?}"),
            name => write!(self.fields, " {name}={value:?}"),
        };
    }
}

impl Subscriber for FileLog {
    /// Everything grapple says from "info" up; of the libraries only warnings.
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        *m.level() <= if m.target().starts_with("grapple") { Level::INFO } else { Level::WARN }
    }

    fn event(&self, e: &Event<'_>) {
        let mut t = Text::default();
        e.record(&mut t);
        let m = e.metadata();
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let text = crate::system::redact_secrets(&(t.message + &t.fields)).replace('\n', " ");
        self.write(&format!("{now} {} {}:{text}\n", m.level(), m.target()));
    }

    // Spans are not used in the log.
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// Start the log, and write crashes to it too.
pub fn start() {
    let log = FileLog::new(crate::system::data_dir().join("grapple.log"), MAX_BYTES);
    if tracing::subscriber::set_global_default(log).is_err() {
        return;
    }
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("crash: {info}");
        before(info);
    }));
    tracing::info!("grapple {} started", env!("CARGO_PKG_VERSION"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_kept_small_and_without_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join("grapple.log");
        tracing::subscriber::with_default(FileLog::new(path.clone(), 300), || {
            tracing::warn!(target: "grapple::store", game = "x", "could not\nopen, access_token=abc123");
            tracing::debug!(target: "grapple::store", "too much detail");
            tracing::info!(target: "hyper", "somebody else's business");
        });
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains(" WARN grapple::store: could not open, access_token=<hidden> game=\"x\""), "{text}");

        tracing::subscriber::with_default(FileLog::new(path.clone(), 300), || {
            for i in 0..20 {
                tracing::info!(target: "grapple", "line {i}, long enough to fill the file a few times over");
            }
        });
        assert!(std::fs::metadata(&path).unwrap().len() < 450);
        assert!(path.with_extension("old.log").is_file());
        assert!(std::fs::read_to_string(&path).unwrap().contains("line 19"));
    }
}
