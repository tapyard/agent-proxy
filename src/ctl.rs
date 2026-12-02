//! Managing an installed agent-netproxy from a terminal: status, start/stop/restart of the user
//! service, on/off (service plus agent wiring), uninstall. The service definitions and the copy of
//! `install/` come from the installers; this module only drives them.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

const NAME: &str = "agent-netproxy";

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Where the installer keeps its own copy of `install/` (used by on/off/uninstall).
pub fn install_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(home)
            .join(NAME)
            .join("install")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".local/share"))
            .join(NAME)
            .join("install")
    }
}

fn service_file() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        Some(home().join(format!("Library/LaunchAgents/{NAME}.plist")))
    } else if cfg!(windows) {
        None
    } else {
        Some(home().join(format!(".config/systemd/user/{NAME}.service")))
    }
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e}"))?;
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{cmd} {}: {}", args.join(" "), text.trim()))
    }
}

fn powershell(script: &str) -> Result<String, String> {
    run(
        "powershell",
        &[
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ],
    )
}

fn uid() -> String {
    run("id", &["-u"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// The `127.0.0.1:PORT` the installed service listens on.
pub fn installed_port() -> Option<u16> {
    let text = match service_file() {
        Some(f) => std::fs::read_to_string(f).ok()?,
        None => powershell(&format!(
            "(Get-ScheduledTask -TaskName {NAME} -ErrorAction Stop).Actions[0].Arguments"
        ))
        .ok()?,
    };
    let i = text.find("127.0.0.1:")? + "127.0.0.1:".len();
    text[i..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()
}

/// Asks the proxy for a tunnel to itself: a running proxy (0.3.0+) answers 403 without any
/// outside traffic. Returns the status line, or None when nothing answers.
fn probe(port: u16) -> Option<String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    // user "status", password "x"
    let req = format!(
        "CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nProxy-Authorization: Basic c3RhdHVzOng=\r\n\r\n"
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut buf = [0u8; 256];
    let n = s.read(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf[..n]);
    text.lines().next().map(|l| l.trim().to_string())
}

fn wait_listening(port: u16, up: bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if probe(port).is_some() == up {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

fn service_state() -> String {
    if cfg!(target_os = "macos") {
        match run("launchctl", &["print", &format!("gui/{}/{NAME}", uid())]) {
            Ok(t) => t
                .lines()
                .find_map(|l| l.trim().strip_prefix("state = ").map(str::to_string))
                .unwrap_or_else(|| "loaded".into()),
            Err(_) => "not loaded".into(),
        }
    } else if cfg!(windows) {
        powershell(&format!(
            "(Get-ScheduledTask -TaskName {NAME} -ErrorAction Stop).State"
        ))
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_else(|_| "not installed".into())
    } else {
        // is-active exits non-zero for "inactive"/"failed": read stdout either way
        Command::new("systemctl")
            .args(["--user", "is-active", NAME])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into())
    }
}

fn service_label() -> String {
    if cfg!(target_os = "macos") {
        format!("LaunchAgent {NAME}")
    } else if cfg!(windows) {
        format!("Scheduled Task {NAME}")
    } else {
        format!("systemd --user {NAME}.service")
    }
}

fn t3_settings() -> PathBuf {
    home().join(".t3").join("userdata").join("settings.json")
}

/// T3 Code providers wired to `port`, and the ones that are not.
fn t3_wiring(port: u16) -> Option<(Vec<String>, Vec<String>)> {
    let text = std::fs::read_to_string(t3_settings()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let needle = format!("@127.0.0.1:{port}");
    let (mut on, mut off) = (Vec::new(), Vec::new());
    for (id, inst) in v.get("providerInstances")?.as_object()? {
        let wired = inst
            .get("environment")
            .and_then(|e| e.as_array())
            .map(|env| {
                env.iter().any(|e| {
                    e.get("name").and_then(|n| n.as_str()) == Some("HTTPS_PROXY")
                        && e.get("value")
                            .and_then(|v| v.as_str())
                            .is_some_and(|v| v.ends_with(&needle))
                })
            })
            .unwrap_or(false);
        if wired { &mut on } else { &mut off }.push(id.clone());
    }
    Some((on, off))
}

fn ago(t: SystemTime) -> String {
    let s = SystemTime::now()
        .duration_since(t)
        .unwrap_or_default()
        .as_secs();
    match s {
        0..=119 => format!("{s}s ago"),
        120..=7199 => format!("{}m ago", s / 60),
        _ => format!("{}h ago", s / 3600),
    }
}

pub fn status(log_dir: &std::path::Path) -> Result<(), String> {
    println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
    let Some(port) = installed_port() else {
        println!("service   not installed (run install/install.sh or install\\install.ps1 from the repo)");
        return Ok(());
    };
    println!("service   {} ({})", service_state(), service_label());
    match probe(port) {
        Some(l) if l.contains(" 403") => println!("proxy     127.0.0.1:{port} answering"),
        Some(l) => println!("proxy     127.0.0.1:{port} answers oddly: {l}"),
        None => println!("proxy     127.0.0.1:{port} NOT ANSWERING"),
    }
    match t3_wiring(port) {
        Some((on, off)) if off.is_empty() => {
            println!(
                "T3 Code   all {} providers wired: {}",
                on.len(),
                on.join(" ")
            )
        }
        Some((on, off)) => println!(
            "T3 Code   wired: {} | not wired: {}",
            if on.is_empty() {
                "-".into()
            } else {
                on.join(" ")
            },
            off.join(" ")
        ),
        None => println!("T3 Code   no settings found"),
    }
    let today = crate::event::file_for(log_dir, crate::event::now_ms());
    match std::fs::metadata(&today) {
        Ok(m) => println!(
            "log       {} (last event {})",
            log_dir.display(),
            m.modified().map(ago).unwrap_or_else(|_| "?".into())
        ),
        Err(_) => println!("log       {} (nothing today)", log_dir.display()),
    }
    let wired = t3_wiring(port).is_some_and(|(on, _)| !on.is_empty());
    if wired && probe(port).is_none() {
        println!("\nAgents are wired to a proxy that does not answer: they have no network.");
        println!("Fix: agent-netproxy start   (or take the proxy out: agent-netproxy off)");
    }
    Ok(())
}

pub fn start() -> Result<(), String> {
    let port = installed_port().ok_or("service not installed")?;
    if cfg!(target_os = "macos") {
        let plist = service_file().unwrap();
        let domain = format!("gui/{}", uid());
        if run("launchctl", &["print", &format!("{domain}/{NAME}")]).is_err() {
            run(
                "launchctl",
                &["bootstrap", &domain, &plist.to_string_lossy()],
            )?;
        } else {
            run("launchctl", &["kickstart", &format!("{domain}/{NAME}")])?;
        }
    } else if cfg!(windows) {
        powershell(&format!("Start-ScheduledTask -TaskName {NAME}"))
            .map_err(|e| format!("{e}\n(run from an elevated PowerShell)"))?;
    } else {
        run("systemctl", &["--user", "start", NAME])?;
    }
    if !wait_listening(port, true) {
        return Err(format!(
            "started, but 127.0.0.1:{port} does not answer — see the service log"
        ));
    }
    println!("{NAME} running on 127.0.0.1:{port}");
    Ok(())
}

pub fn stop(force: bool) -> Result<(), String> {
    let port = installed_port().ok_or("service not installed")?;
    if let Some((on, _)) = t3_wiring(port) {
        if !on.is_empty() && !force {
            return Err(format!(
                "T3 Code providers are wired to this proxy ({}): stopping it leaves them without network.\n\
                 Use `{NAME} off` to stop it and unwire them, or `{NAME} stop --force`.",
                on.join(" ")
            ));
        }
    }
    if cfg!(target_os = "macos") {
        // KeepAlive restarts a killed process: unload the service instead
        let _ = run("launchctl", &["bootout", &format!("gui/{}/{NAME}", uid())]);
    } else if cfg!(windows) {
        // ends the task's process; this CLI is another process of the same name and stays
        powershell(&format!("Stop-ScheduledTask -TaskName {NAME}"))
            .map_err(|e| format!("{e}\n(run from an elevated PowerShell)"))?;
    } else {
        run("systemctl", &["--user", "stop", NAME])?;
    }
    if !wait_listening(port, false) {
        return Err(format!("127.0.0.1:{port} still answers"));
    }
    println!("{NAME} stopped");
    Ok(())
}

pub fn restart() -> Result<(), String> {
    let port = installed_port().ok_or("service not installed")?;
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", uid());
        if run(
            "launchctl",
            &["kickstart", "-k", &format!("{domain}/{NAME}")],
        )
        .is_err()
        {
            return start();
        }
    } else if cfg!(windows) {
        powershell(&format!(
            "Stop-ScheduledTask -TaskName {NAME}; Start-Sleep -Milliseconds 500; Start-ScheduledTask -TaskName {NAME}"
        ))
        .map_err(|e| format!("{e}\n(run from an elevated PowerShell)"))?;
    } else {
        run("systemctl", &["--user", "restart", NAME])?;
    }
    if !wait_listening(port, true) {
        return Err(format!(
            "restarted, but 127.0.0.1:{port} does not answer — see the service log"
        ));
    }
    println!("{NAME} restarted on 127.0.0.1:{port}");
    Ok(())
}

fn python() -> Result<(String, Vec<String>), String> {
    let candidates: &[(&str, &[&str])] = if cfg!(windows) {
        &[("py", &["-3"]), ("python", &[]), ("python3", &[])]
    } else {
        &[("python3", &[]), ("python", &[])]
    };
    for (cmd, pre) in candidates {
        let mut args: Vec<&str> = pre.to_vec();
        args.push("--version");
        if let Ok(v) = run(cmd, &args) {
            if v.contains("Python 3") {
                return Ok((cmd.to_string(), pre.iter().map(|s| s.to_string()).collect()));
            }
        }
    }
    Err("Python 3 not found (needed to change the agents' settings)".into())
}

fn agent_env(action: &str, port: u16) -> Result<(), String> {
    let script = install_dir().join("agent-env.py");
    if !script.exists() {
        return Err(format!(
            "{} is missing — reinstall from the repo",
            script.display()
        ));
    }
    let (py, mut args) = python()?;
    args.extend([
        "-I".into(),
        script.to_string_lossy().to_string(),
        action.into(),
        "--port".into(),
        port.to_string(),
    ]);
    let status = Command::new(&py)
        .args(&args)
        .status()
        .map_err(|e| format!("{py}: {e}"))?;
    if !status.success() {
        return Err("agent-env.py failed".into());
    }
    Ok(())
}

/// Service up, then the agents wired to it.
pub fn on() -> Result<(), String> {
    let port = installed_port().ok_or("service not installed")?;
    if probe(port).is_none() {
        start()?;
    }
    agent_env("add", port)?;
    println!("on: new agent sessions go through 127.0.0.1:{port}");
    Ok(())
}

/// Agents unwired first (so none is left pointing at a dead port), then the service stopped.
pub fn off() -> Result<(), String> {
    let port = installed_port().ok_or("service not installed")?;
    agent_env("remove", port)?;
    stop(true)?;
    println!("off: new agent sessions go direct; running ones keep the old proxy setting until restarted");
    Ok(())
}

/// Runs the installed copy of the installer with --remove / -Remove (and --purge / -Purge: the
/// connection log too).
pub fn uninstall(purge: bool) -> Result<(), String> {
    let dir = install_dir();
    let status = if cfg!(windows) {
        let script = dir.join("install.ps1");
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .arg("-Remove");
        if purge {
            cmd.arg("-Purge");
        }
        cmd.status()
    } else {
        let mut cmd = Command::new("bash");
        cmd.arg(dir.join("install.sh")).arg("--remove");
        if purge {
            cmd.arg("--purge");
        }
        cmd.status()
    };
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err("uninstall failed (see above)".into()),
        Err(e) => Err(format!(
            "cannot run the installer in {}: {e}",
            dir.display()
        )),
    }
}
