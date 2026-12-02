//! One JSON line per proxied connection, appended to `events-YYYY-MM-DD.jsonl` (UTC date) in the
//! log directory. Files older than the retention period are deleted.

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

/// How a connection ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Tunnel (or forwarded request) established and closed normally.
    Ok,
    /// Host is on the deny list; answered 403.
    Denied,
    /// Could not connect to the upstream host (DNS, refused, unreachable).
    ConnectError,
    /// Upstream connect did not finish in time.
    ConnectTimeout,
    /// Tunnel closed after the idle timeout.
    Idle,
    /// The client sent something that is not a proxy request.
    BadRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    /// Connection start, unix milliseconds.
    pub ts: u64,
    /// Provider tag from the proxy URL user (`http://<tag>:x@127.0.0.1:port`), "-" when absent.
    pub provider: String,
    pub host: String,
    pub port: u16,
    /// "CONNECT" or the plain-HTTP method.
    pub method: String,
    pub outcome: Outcome,
    /// Error text for connect failures (no payload data, ever).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// Whole connection duration.
    pub dur_ms: u64,
    /// Time from tunnel start to the first upstream byte; None when upstream sent nothing.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ttfb_ms: Option<u64>,
    /// Bytes client → upstream and upstream → client (TLS payload, not decrypted).
    pub up: u64,
    pub down: u64,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Civil date (UTC) of a unix-milliseconds timestamp, as `YYYY-MM-DD`.
pub fn utc_date(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYY-MM-DDTHH:MM:SSZ` for a unix-milliseconds timestamp.
pub fn utc_datetime(ms: u64) -> String {
    let secs = (ms / 1000) % 86_400;
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        utc_date(ms),
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

pub fn file_for(dir: &Path, ms: u64) -> PathBuf {
    dir.join(format!("events-{}.jsonl", utc_date(ms)))
}

/// Deletes `events-*.jsonl` whose date is older than `retention` before `now_ms`.
pub fn prune(dir: &Path, now_ms: u64, retention: Duration) {
    let cutoff = utc_date(now_ms.saturating_sub(retention.as_millis() as u64));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(date) = name
            .strip_prefix("events-")
            .and_then(|s| s.strip_suffix(".jsonl"))
        {
            if date < cutoff.as_str() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Handle for submitting events; the writer runs on its own thread so file I/O never blocks the
/// proxy. A full queue drops the event rather than stalling traffic; drops are counted and
/// reported on stderr (at 1, 2, 4, 8, … drops).
#[derive(Clone)]
pub struct Sink {
    tx: mpsc::Sender<Event>,
    dropped: Arc<AtomicU64>,
}

impl Sink {
    pub fn send(&self, event: Event) {
        if self.tx.try_send(event).is_err() {
            let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                eprintln!("agent-netproxy: event queue full, {n} events dropped so far");
            }
        }
    }
}

/// Events go to the file of the date they are written (UTC wall clock), so a tunnel that spans
/// midnight never makes the writer flip between files. Old files are pruned when the date changes.
/// The log says which hosts the agents talk to: owner-only on Unix (dir 0700, files 0600).
fn private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        Ok(())
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)
}

fn open_log(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(0o600);
        let f = opts.open(path)?;
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600)); // files from older versions
        Ok(f)
    }
    #[cfg(not(unix))]
    opts.open(path)
}

pub fn spawn_writer(dir: PathBuf, retention: Duration) -> std::io::Result<Sink> {
    private_dir(&dir)?;
    let (tx, mut rx) = mpsc::channel::<Event>(10_000);
    std::thread::Builder::new()
        .name("event-writer".into())
        .spawn(move || {
            let mut current: Option<(String, File)> = None;
            let mut open_errors = 0u64;
            while let Some(event) = rx.blocking_recv() {
                let now = now_ms();
                let date = utc_date(now);
                if current.as_ref().map(|(d, _)| d != &date).unwrap_or(true) {
                    prune(&dir, now, retention);
                    match open_log(&file_for(&dir, now)) {
                        Ok(f) => current = Some((date, f)),
                        Err(e) => {
                            open_errors += 1;
                            if open_errors.is_power_of_two() {
                                eprintln!("agent-netproxy: cannot open event log ({open_errors} times): {e}");
                            }
                            current = None;
                            continue;
                        }
                    }
                }
                if let (Some((_, f)), Ok(mut line)) = (current.as_mut(), serde_json::to_vec(&event))
                {
                    line.push(b'\n');
                    if f.write_all(&line).is_err() {
                        current = None; // reopen on the next event
                    }
                }
            }
        })?;
    Ok(Sink {
        tx,
        dropped: Arc::new(AtomicU64::new(0)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(utc_date(0), "1970-01-01");
        // 2026-12-02T00:30:00Z
        assert_eq!(utc_date(1_796_171_400_000), "2026-12-02");
        assert_eq!(utc_datetime(1_796_171_400_000), "2026-12-02T00:30:00Z");
        // leap day 2028-02-29T12:00:00Z
        assert_eq!(utc_date(1_835_438_400_000), "2028-02-29");
    }

    #[test]
    fn prune_keeps_recent() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["2026-10-01", "2026-11-30", "2026-12-02"] {
            fs::write(dir.path().join(format!("events-{d}.jsonl")), "").unwrap();
        }
        fs::write(dir.path().join("other.txt"), "").unwrap();
        prune(
            dir.path(),
            1_796_171_400_000,
            Duration::from_secs(30 * 86_400),
        );
        let mut left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "events-2026-11-30.jsonl",
                "events-2026-12-02.jsonl",
                "other.txt"
            ]
        );
    }
}
