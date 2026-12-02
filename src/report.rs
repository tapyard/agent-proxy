//! Summaries over the event logs: per provider/host and per hour.

use crate::event::{utc_date, utc_datetime, Event, Outcome};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// Reads every event with `ts >= since_ms` from the daily files in `dir`.
pub fn load(dir: &Path, since_ms: u64) -> Vec<Event> {
    let first_date = utc_date(since_ms);
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let date = name
                .strip_prefix("events-")?
                .strip_suffix(".jsonl")?
                .to_string();
            (date >= first_date).then_some((date, e.path()))
        })
        .collect();
    files.sort();
    let mut events = Vec::new();
    for (_, path) in files {
        let Ok(f) = fs::File::open(&path) else {
            continue;
        };
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            if let Ok(ev) = serde_json::from_str::<Event>(&line) {
                if ev.ts >= since_ms {
                    events.push(ev);
                }
            }
        }
    }
    events
}

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Row {
    pub key: String,
    pub conns: u64,
    pub ok: u64,
    /// Tunnel established but the upstream never sent a byte — not even a TLS handshake reply.
    /// A request that hangs inside TLS does not show here (TLS hides it); see the gateway logs.
    pub silent: u64,
    pub denied: u64,
    pub connect_fail: u64,
    pub idle: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    /// Median time to the first upstream byte: for TLS that is the handshake reply, not the
    /// model's first token.
    pub p50_handshake_ms: Option<u64>,
    pub mb_up: f64,
    pub mb_down: f64,
    pub last_fail: Option<String>,
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub fn group<F: Fn(&Event) -> String>(events: &[Event], key: F) -> Vec<Row> {
    let mut groups: BTreeMap<String, Vec<&Event>> = BTreeMap::new();
    for ev in events {
        groups.entry(key(ev)).or_default().push(ev);
    }
    groups
        .into_iter()
        .map(|(k, evs)| {
            let mut row = Row {
                key: k,
                ..Default::default()
            };
            let mut durs = Vec::new();
            let mut ttfbs = Vec::new();
            let mut last_fail = 0u64;
            for ev in &evs {
                row.conns += 1;
                match ev.outcome {
                    Outcome::Ok | Outcome::Idle => {
                        if ev.outcome == Outcome::Ok {
                            row.ok += 1;
                            // idle tunnels' durations are mostly the idle timeout: left out
                            durs.push(ev.dur_ms);
                        } else {
                            row.idle += 1;
                        }
                        if ev.down == 0 && ev.method == "CONNECT" {
                            row.silent += 1;
                            last_fail = last_fail.max(ev.ts);
                        }
                        if let Some(t) = ev.ttfb_ms {
                            ttfbs.push(t);
                        }
                    }
                    Outcome::Denied => row.denied += 1,
                    Outcome::ConnectError | Outcome::ConnectTimeout => {
                        row.connect_fail += 1;
                        last_fail = last_fail.max(ev.ts);
                    }
                    Outcome::BadRequest => {}
                }
                row.mb_up += ev.up as f64 / 1e6;
                row.mb_down += ev.down as f64 / 1e6;
            }
            durs.sort_unstable();
            ttfbs.sort_unstable();
            row.p50_ms = percentile(&durs, 0.5);
            row.p95_ms = percentile(&durs, 0.95);
            row.p50_handshake_ms = (!ttfbs.is_empty()).then(|| percentile(&ttfbs, 0.5));
            row.last_fail = (last_fail > 0).then(|| utc_datetime(last_fail));
            row.mb_up = (row.mb_up * 100.0).round() / 100.0;
            row.mb_down = (row.mb_down * 100.0).round() / 100.0;
            row
        })
        .collect()
}

pub fn by_provider_host(ev: &Event) -> String {
    format!("{}  {}:{}", ev.provider, ev.host, ev.port)
}

pub fn by_hour(ev: &Event) -> String {
    let dt = utc_datetime(ev.ts);
    format!("{}:00Z  {}", &dt[..13], ev.provider)
}

fn ms_text(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{:.1}m", ms as f64 / 60_000.0)
    } else if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

/// Control characters (terminal escapes) from a log line never reach the terminal.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

pub fn render(rows: &[Row], title: &str) -> String {
    let keys: Vec<String> = rows.iter().map(|r| printable(&r.key)).collect();
    let width = keys
        .iter()
        .map(|k| k.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let mut out = format!("{title}\n");
    out.push_str(&format!(
        "{:<width$}  {:>6} {:>6} {:>7} {:>6} {:>6} {:>5} {:>7} {:>7} {:>7} {:>9}  {}\n",
        "key",
        "conns",
        "ok",
        "silent",
        "fail",
        "denied",
        "idle",
        "p50",
        "p95",
        "hshake",
        "MB down",
        "last failure (UTC)"
    ));
    for (r, key) in rows.iter().zip(&keys) {
        out.push_str(&format!(
            "{:<width$}  {:>6} {:>6} {:>7} {:>6} {:>6} {:>5} {:>7} {:>7} {:>7} {:>9.2}  {}\n",
            key,
            r.conns,
            r.ok,
            r.silent,
            r.connect_fail,
            r.denied,
            r.idle,
            ms_text(r.p50_ms),
            ms_text(r.p95_ms),
            r.p50_handshake_ms
                .map(ms_text)
                .unwrap_or_else(|| "-".into()),
            r.mb_down,
            r.last_fail.clone().unwrap_or_default()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ts: u64, provider: &str, host: &str, outcome: Outcome, down: u64, dur: u64) -> Event {
        Event {
            ts,
            provider: provider.into(),
            host: host.into(),
            port: 443,
            method: "CONNECT".into(),
            outcome,
            error: None,
            dur_ms: dur,
            ttfb_ms: (down > 0).then_some(dur / 2),
            up: 100,
            down,
        }
    }

    #[test]
    fn groups_and_counts() {
        let t = 1_796_171_400_000;
        let events = vec![
            ev(t, "codex", "a.example", Outcome::Ok, 5000, 1000),
            ev(t + 1, "codex", "a.example", Outcome::Ok, 0, 30_000),
            ev(t + 2, "codex", "a.example", Outcome::ConnectError, 0, 5),
            ev(
                t + 3,
                "antigravity",
                "play.googleapis.com",
                Outcome::Denied,
                0,
                1,
            ),
        ];
        let rows = group(&events, by_provider_host);
        assert_eq!(rows.len(), 2);
        let codex = rows.iter().find(|r| r.key.starts_with("codex")).unwrap();
        assert_eq!(
            (codex.conns, codex.ok, codex.silent, codex.connect_fail),
            (3, 2, 1, 1)
        );
        assert_eq!(codex.last_fail.as_deref(), Some("2026-12-02T00:30:00Z"));
        let ag = rows
            .iter()
            .find(|r| r.key.starts_with("antigravity"))
            .unwrap();
        assert_eq!((ag.denied, ag.ok), (1, 0));
        let hours = group(&events, by_hour);
        assert_eq!(hours[0].key, "2026-12-02T00:00Z  antigravity");
    }

    #[test]
    fn loads_only_window() {
        let dir = tempfile::tempdir().unwrap();
        let t = 1_796_171_400_000;
        let old = ev(t - 3 * 86_400_000, "x", "h", Outcome::Ok, 1, 1);
        let new = ev(t, "x", "h", Outcome::Ok, 1, 1);
        std::fs::write(
            dir.path()
                .join(format!("events-{}.jsonl", utc_date(old.ts))),
            serde_json::to_string(&old).unwrap() + "\n",
        )
        .unwrap();
        std::fs::write(
            dir.path()
                .join(format!("events-{}.jsonl", utc_date(new.ts))),
            serde_json::to_string(&new).unwrap() + "\nnot json\n",
        )
        .unwrap();
        let loaded = load(dir.path(), t - 86_400_000);
        assert_eq!(loaded, vec![new]);
    }

    #[test]
    fn render_strips_terminal_escapes() {
        let rows = group(
            &[ev(1, "-", "\u{1b}[31mx", Outcome::ConnectError, 0, 1)],
            by_provider_host,
        );
        let out = render(&rows, "t");
        assert!(!out.contains('\u{1b}'));
        assert!(out.contains("?[31mx"));
    }
}
