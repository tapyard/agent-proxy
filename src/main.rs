//! agent-netproxy — local HTTP CONNECT proxy for coding agents.
//!
//!   agent-netproxy serve  [--listen 127.0.0.1:18899] [--log-dir DIR] [--deny HOST]...
//!                         [--no-default-deny] [--retention-days 30] [--idle-timeout-secs 3600]
//!                         [--max-conns 1024]
//!   agent-netproxy report [--log-dir DIR] [--since 24h] [--by host|hour] [--provider TAG] [--json]
//!   agent-netproxy status | start | stop [--force] | restart | on | off | uninstall [--purge]
//!   agent-netproxy version
//!
//! Point an agent at it with HTTPS_PROXY=http://<provider-tag>:x@127.0.0.1:18899; the tag ends up
//! in the log. TLS is tunnelled, never decrypted: the log holds hosts, timing and byte counts only.

mod ctl;
mod event;
mod proxy;
mod report;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage:
  agent-netproxy serve  [--listen 127.0.0.1:18899] [--log-dir DIR] [--deny HOST]... [--no-default-deny]
                        [--retention-days 30] [--idle-timeout-secs 3600] [--max-conns 1024]
  agent-netproxy report [--log-dir DIR] [--since 24h] [--by host|hour] [--provider TAG] [--json]
  agent-netproxy status              installed service, whether the proxy answers, wired agents, log
  agent-netproxy start | restart     start / restart the service
  agent-netproxy stop [--force]      stop the service (refused while agents are wired: use off)
  agent-netproxy on                  start the service and wire the agents (T3 Code, Codex)
  agent-netproxy off                 unwire the agents, then stop the service
  agent-netproxy uninstall [--purge] remove the service, the wiring, the binary (--purge: the log too)
  agent-netproxy version";

fn default_log_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("AGENT_NETPROXY_LOG_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "macos") {
        home.join("Library/Logs/agent-netproxy")
    } else if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or(home)
            .join("agent-netproxy")
            .join("logs")
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"))
            .join("agent-netproxy")
    }
}

/// "90m", "24h", "7d", "45s" → Duration.
fn parse_span(s: &str) -> Option<Duration> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = num.parse().ok()?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    Some(Duration::from_secs(n.checked_mul(mult)?))
}

struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        match self.0.iter().position(|a| a == name) {
            Some(i) => {
                self.0.remove(i);
                true
            }
            None => false,
        }
    }
    fn values(&mut self, name: &str) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        while let Some(i) = self.0.iter().position(|a| a == name) {
            if i + 1 >= self.0.len() {
                return Err(format!("{name} needs a value"));
            }
            out.push(self.0.remove(i + 1));
            self.0.remove(i);
        }
        Ok(out)
    }
    fn value(&mut self, name: &str) -> Result<Option<String>, String> {
        Ok(self.values(name)?.pop())
    }
    fn done(&self) -> Result<(), String> {
        match self.0.first() {
            Some(a) => Err(format!("unknown argument {a}")),
            None => Ok(()),
        }
    }
}

fn run() -> Result<(), String> {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        return Err(USAGE.into());
    }
    let cmd = argv.remove(0);
    let mut args = Args(argv);
    match cmd.as_str() {
        "version" | "--version" => {
            println!("agent-netproxy {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "status" => {
            let log_dir = args
                .value("--log-dir")?
                .map(PathBuf::from)
                .unwrap_or_else(default_log_dir);
            args.done()?;
            ctl::status(&log_dir)
        }
        "start" => args.done().and_then(|_| ctl::start()),
        "restart" => args.done().and_then(|_| ctl::restart()),
        "stop" => {
            let force = args.flag("--force");
            args.done()?;
            ctl::stop(force)
        }
        "on" => args.done().and_then(|_| ctl::on()),
        "off" => args.done().and_then(|_| ctl::off()),
        "uninstall" => {
            let purge = args.flag("--purge");
            args.done()?;
            ctl::uninstall(purge)
        }
        "serve" => {
            let listen = args
                .value("--listen")?
                .unwrap_or_else(|| "127.0.0.1:18899".into());
            let log_dir = args
                .value("--log-dir")?
                .map(PathBuf::from)
                .unwrap_or_else(default_log_dir);
            let extra: Vec<String> = args
                .values("--deny")?
                .iter()
                .map(|d| proxy::normalize_host(d))
                .filter(|d| !d.is_empty())
                .collect();
            let no_default = args.flag("--no-default-deny");
            let retention_days: u64 = args
                .value("--retention-days")?
                .map(|v| v.parse().map_err(|_| "--retention-days: not a number"))
                .transpose()?
                .unwrap_or(30);
            let idle: u64 = args
                .value("--idle-timeout-secs")?
                .map(|v| v.parse().map_err(|_| "--idle-timeout-secs: not a number"))
                .transpose()?
                .unwrap_or(3600);
            let max_conns: usize = args
                .value("--max-conns")?
                .map(|v| v.parse().map_err(|_| "--max-conns: not a number"))
                .transpose()?
                .unwrap_or(1024);
            args.done()?;
            // There is no authentication: off loopback this would be an open proxy into the LAN.
            match listen.parse::<std::net::SocketAddr>() {
                Ok(a) if a.ip().is_loopback() => {}
                _ => {
                    return Err(format!(
                    "--listen {listen}: must be a loopback ip:port (127.0.0.1:18899, [::1]:18899)"
                ))
                }
            }
            let mut cfg = proxy::Config::default();
            if no_default {
                cfg.deny.clear();
            }
            cfg.deny.extend(extra);
            cfg.idle_timeout = Duration::from_secs(idle.max(1));
            cfg.max_conns = max_conns.max(1);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async move {
                let sink = event::spawn_writer(
                    log_dir.clone(),
                    Duration::from_secs(retention_days.saturating_mul(86_400)),
                )
                .map_err(|e| format!("log dir {}: {e}", log_dir.display()))?;
                let listener = tokio::net::TcpListener::bind(&listen)
                    .await
                    .map_err(|e| format!("listen {listen}: {e}"))?;
                eprintln!(
                    "agent-netproxy {} listening on {listen}, log {}, deny: {}",
                    env!("CARGO_PKG_VERSION"),
                    log_dir.display(),
                    if cfg.deny.is_empty() {
                        "-".into()
                    } else {
                        cfg.deny.join(" ")
                    }
                );
                // A failed Ctrl-C registration (a Windows task without a console) must not stop
                // the service: then only the process kill ends it.
                let shutdown = async {
                    if tokio::signal::ctrl_c().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                tokio::select! {
                    _ = proxy::serve(listener, cfg, sink) => Ok(()),
                    _ = shutdown => Ok(()),
                }
            })
        }
        "report" => {
            let log_dir = args
                .value("--log-dir")?
                .map(PathBuf::from)
                .unwrap_or_else(default_log_dir);
            let since = args.value("--since")?.unwrap_or_else(|| "24h".into());
            let span = parse_span(&since)
                .ok_or_else(|| format!("--since {since}: use e.g. 90m, 24h, 7d"))?;
            let by = args.value("--by")?.unwrap_or_else(|| "host".into());
            let provider = args.value("--provider")?;
            let json = args.flag("--json");
            args.done()?;
            let since_ms = event::now_ms().saturating_sub(span.as_millis() as u64);
            let mut events = report::load(&log_dir, since_ms);
            if let Some(p) = &provider {
                events.retain(|e| &e.provider == p);
            }
            let rows = match by.as_str() {
                "host" => report::group(&events, report::by_provider_host),
                "hour" => report::group(&events, report::by_hour),
                other => return Err(format!("--by {other}: use host or hour")),
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?
                );
            } else {
                let title = format!(
                    "{} connections since {} ({}), log {}",
                    events.len(),
                    event::utc_datetime(since_ms),
                    since,
                    log_dir.display()
                );
                print!("{}", report::render(&rows, &title));
            }
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans() {
        assert_eq!(parse_span("90m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_span("7d"), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_span("24"), None);
        assert_eq!(parse_span("h"), None);
        assert_eq!(parse_span("99999999999999999999d"), None);
        assert_eq!(parse_span("9999999999999999999d"), None);
    }
}
