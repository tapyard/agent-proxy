# agent-netproxy

A small local HTTP proxy (Rust, ~0.5 MB) that coding agents — Claude Code, Codex, OpenCode,
Antigravity `agy`, anything that honours `HTTPS_PROXY` — use to reach the network. With every
agent going through it, one binary can:

- **drop telemetry** (403) — by default:

  | host | whose | also switched off by |
  |---|---|---|
  | `play.googleapis.com` | Antigravity CLI `agy` (Clearcut) | — (no working switch) |
  | `ab.chatgpt.com` | Codex Statsig metrics | `[analytics] enabled = false` |
  | `http-intake.logs.us5.datadoghq.com` | Claude Code Datadog logs | `DISABLE_TELEMETRY=1` |
  | `analytics.brew.sh` | Homebrew run by agents | `HOMEBREW_NO_ANALYTICS=1` |

  Codex analytics *events* go to `chatgpt.com`, the host of its model traffic, so only its config
  switch stops them. The installer sets all the switches in the right column;
- **tag traffic per agent** — the user part of the proxy URL is the tag:
  `HTTPS_PROXY=http://codex:x@127.0.0.1:18899`;
- **log one event per connection** and **report** what worked when: connections, failures,
  durations, bytes per agent and host.

TLS is tunnelled with `CONNECT` and never decrypted: the log holds tag, host, port, outcome,
timings and byte counts — no URLs, headers, credentials or payload.

## Install for a user

Everything is per-user, no root (Windows: an elevated PowerShell only to register the task).
Requirements: Rust (`cargo`, from https://rustup.rs) to build, or a binary built elsewhere for the
same OS/CPU; Python 3 to wire the agents; `curl` for the self-check.

**macOS, Linux**

```sh
git clone https://github.com/tapyard/agent-proxy.git && cd agent-proxy
install/install.sh            # builds, installs the service, wires the agents, self-checks
```

**Windows** (PowerShell as administrator, or ssh as an administrator)

```powershell
git clone https://github.com/tapyard/agent-proxy.git; cd agent-proxy
powershell -NoProfile -ExecutionPolicy Bypass -File install\install.ps1
```

The last line printed must end with `want 2xx/3xx` and `telemetry CONNECT=403 (want 403)`, and the
exit code must be 0. Options: `--binary PATH` / `-Binary` (no build), `--port N` / `-Port`,
`--no-agent-env` / `-NoAgentEnv` (service only), `--remove` / `-Remove` (uninstall; add `--purge` /
`-Purge` to delete the log too). Run it again
to update: the port and settings are kept. From then on `agent-netproxy` is on `PATH` (in new
terminals) and manages itself — see [Manage](#manage).

What it sets up:

| | macOS | Linux | Windows |
|---|---|---|---|
| binary | `~/.local/bin/agent-netproxy` | `~/.local/bin/agent-netproxy` | `%LOCALAPPDATA%\agent-netproxy\agent-netproxy.exe` |
| service | LaunchAgent `agent-netproxy` (KeepAlive) | `systemd --user` `agent-netproxy.service` (`Restart=always`) | Scheduled Task `agent-netproxy` (at startup, S4U, restart on failure) |
| log | `~/Library/Logs/agent-netproxy/` | `~/.local/state/agent-netproxy/` | `%LOCALAPPDATA%\agent-netproxy\logs\` |
| installer copy | `~/.local/share/agent-netproxy/install/` | same | `%LOCALAPPDATA%\agent-netproxy\install\` |
| `PATH` | `~/.local/bin` added to `~/.zprofile` / `~/.bash_profile` / `~/.profile` (+ `~/.bashrc`) if missing | same | `%LOCALAPPDATA%\agent-netproxy` added to the user `Path` |

**Port.** `--port` if given; else the port of an installed service (updates keep it); else 18899
if free; else a random free port in 20000–52767 (printed). Use the printed port in the manual
wiring below.

**Linux:** without lingering (`sudo loginctl enable-linger $USER`) the user service runs only
while the user is logged in; the installer says so.

### Wiring the agents

`install/agent-env.py` (run by the installer; also on its own: `python3 install/agent-env.py add
--port N`) does this for the current user:

- **T3 Code** (`~/.t3/userdata/settings.json`, skipped if absent): every provider instance gets
  `HTTPS_PROXY`/`HTTP_PROXY` (and lowercase) = `http://<instance id>:x@127.0.0.1:PORT`,
  `NO_PROXY=localhost,127.0.0.1,::1`, `HOMEBREW_NO_ANALYTICS=1`; Claude instances also
  `DISABLE_TELEMETRY=1`, `DISABLE_ERROR_REPORTING=1`. The instance id is the tag in the log;
- **Codex** (`~/.codex`, `$CODEX_HOME`, T3 codex instances' homes): `[analytics] enabled = false`.

Files are replaced atomically, no backups are left (T3's settings hold API keys). New agent
sessions use the proxy; running ones keep their old environment until they end. A long-lived
helper started before the install (e.g. a Codex `app-server --managed-daemon`) also keeps its old
environment — restart it.

**Agents run from a shell** (no T3) need the variables themselves. Claude Code reads them from
`~/.claude/settings.json`:

```json
{ "env": { "HTTPS_PROXY": "http://claude:x@127.0.0.1:18899", "HTTP_PROXY": "http://claude:x@127.0.0.1:18899",
           "NO_PROXY": "localhost,127.0.0.1,::1", "DISABLE_TELEMETRY": "1", "DISABLE_ERROR_REPORTING": "1" } }
```

Others — a wrapper in `~/.zshrc` / `~/.bashrc`, one tag per tool:

```sh
codex()    { HTTPS_PROXY=http://codex:x@127.0.0.1:18899 HTTP_PROXY=http://codex:x@127.0.0.1:18899 NO_PROXY=localhost,127.0.0.1,::1 command codex "$@"; }
opencode() { HTTPS_PROXY=http://opencode:x@127.0.0.1:18899 HTTP_PROXY=http://opencode:x@127.0.0.1:18899 NO_PROXY=localhost,127.0.0.1,::1 command opencode "$@"; }
agy()      { HTTPS_PROXY=http://agy:x@127.0.0.1:18899 HTTP_PROXY=http://agy:x@127.0.0.1:18899 NO_PROXY=localhost,127.0.0.1,::1 command agy "$@"; }
```

Commands an agent runs (git, npm, curl) inherit the variables, so their traffic shows up too —
under the agent's tag, or `-` for clients that send proxy credentials only after a `407`.

## Manage

```
agent-netproxy status              # service state, whether the proxy answers, wired agents, last log event
agent-netproxy report --since 1h   # per agent and host (--by hour: per hour and agent)
agent-netproxy restart             # e.g. after a change of its service definition
agent-netproxy off                 # take it out of the path: unwire the agents, then stop the service
agent-netproxy on                  # back: start the service, then wire the agents
agent-netproxy start | stop        # the service alone
agent-netproxy uninstall           # unwire, remove service, binary, PATH entry, installer copy (log kept)
agent-netproxy uninstall --purge   # ... and the connection log
```

On Windows `start`, `stop`, `restart`, `off` and `uninstall` need an elevated PowerShell (the task
is registered elevated). Running agent sessions keep the proxy setting they started with: after
`off`/`on` restart them to switch.

**Never just stop the service while agents are wired** — they lose the network. `stop` refuses
when T3 Code providers point at the proxy (`--force` overrides); use `off`. `status` says
`NOT ANSWERING` and prints the fix when wired agents point at a proxy that is down. If the
`agent-netproxy` command itself is gone, bring the service back by hand:

- macOS: `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/agent-netproxy.plist`
  (state: `launchctl print gui/$(id -u)/agent-netproxy | grep 'state ='`; log: `service.log`);
- Linux: `systemctl --user restart agent-netproxy` (`journalctl --user -u agent-netproxy`);
- Windows: `Start-ScheduledTask agent-netproxy`.

To check by hand, ask for a tunnel to the proxy itself — a running proxy answers `403` without
any outside traffic: `curl -s --noproxy '' -o /dev/null -w '%{http_connect}\n' -x
http://check:x@127.0.0.1:18899 https://127.0.0.1:18899/` (`--noproxy ''`: agents' shells have
`NO_PROXY=127.0.0.1`, which would make curl skip the proxy). Never judge it by `%{http_code}` of a denied host: that is `000` both
for a refusal and for a dead proxy.

## Security model

There is **no authentication**: the tag is a label, the password is ignored. That is fine only on
loopback, where the proxy grants nothing a local process could not do directly, so `serve`
refuses a `--listen` address that is not a loopback IP. Web pages cannot use it: browsers do not
send `CONNECT`, and origin-form requests get `400`. On a machine shared by several OS users, any
of them can use it and put any tag in the log.

What it guards is availability — every agent depends on it:

- tunnels to the proxy's own port (any loopback or unspecified address, IPv4-mapped included,
  checked after DNS) get `403`, so chained `CONNECT`s cannot multiply connections;
- at most `--max-conns` (1024) connections at once, the rest are closed; the request head must
  arrive within 10 s;
- strict request heads: bare CRs, nameless header lines, odd methods or versions, both
  `Content-Length` and `Transfer-Encoding` → `400`; hosts limited to DNS/IP characters, so neither
  the log nor `report` output can carry terminal escapes (`report` also replaces control
  characters);
- plain `http://`: one request per connection (`Connection: close`), `Host` rewritten from the
  request target, hop-by-hop headers dropped, client bytes past the request's `Content-Length`
  (none for a body-less request) never forwarded — a pipelined second request goes nowhere.

On Unix the log directory is `0700` and the files `0600`. The deny list is for agents' built-in
telemetry, not an adversary: a client can always reach a denied service by IP or through an
allowed host on the same front end.

## Reference

```
agent-netproxy serve  [--listen 127.0.0.1:18899] [--log-dir DIR] [--deny HOST]... [--no-default-deny]
                      [--retention-days 30] [--idle-timeout-secs 3600] [--max-conns 1024]
agent-netproxy report [--log-dir DIR] [--since 24h] [--by host|hour] [--provider TAG] [--json]
agent-netproxy status [--log-dir DIR] | start | stop [--force] | restart | on | off | uninstall [--purge]
agent-netproxy version
```

A denied host matches itself and its subdomains and gets `403`; `--deny` adds hosts,
`--no-default-deny` drops the built-in list. A failed upstream connect gets `502` (`504` on
timeout). Upstream connects try the resolved addresses with IPv6/IPv4 interleaved, 3 s per
address, 20 s in all. An `accept` failure (for example, out of file descriptors) is logged and
retried; it never stops the service.

Default log directory: macOS `~/Library/Logs/agent-netproxy`, Linux
`$XDG_STATE_HOME/agent-netproxy` (`~/.local/state/agent-netproxy`), Windows
`%LOCALAPPDATA%\agent-netproxy\logs`; `AGENT_NETPROXY_LOG_DIR` overrides it. Files are
`events-YYYY-MM-DD.jsonl` (UTC), deleted after `--retention-days`.

### Event

```json
{"ts":1796171400000,"provider":"codex","host":"api.example.com","port":443,"method":"CONNECT",
 "outcome":"ok","dur_ms":81234,"ttfb_ms":412,"up":18234,"down":220931}
```

`outcome`: `ok`, `denied`, `connect_error`, `connect_timeout`, `idle` (closed after the idle
timeout, 60 min by default), `bad_request` (400/431 answered). `ttfb_ms` is the time to the first
upstream byte — for TLS that is the handshake reply, not the model's first token. A tunnel is one
TCP connection: keep-alive and streaming clients send many requests over one, so counts are
connections, not requests. HTTP status codes live inside TLS; take them from the upstream's logs.

### Report

```
$ agent-netproxy report --since 24h
key                                     conns     ok  silent   fail denied  idle     p50     p95  hshake   MB down  last failure (UTC)
codex  api.example.com:443                412    409       1      2      0     1    9.8s    4.1m   310ms     81.20  2026-12-02T09:14:02Z
antigravity  play.googleapis.com:443       57      0       0      0     57     0     0ms     0ms       -      0.00
```

`silent` counts tunnels where the upstream never sent a byte, not even a TLS handshake reply; a
request that hangs inside TLS is invisible here. `fail` — connect errors and timeouts. `p50`/`p95`
are durations of `ok` connections (idle ones are left out: their length is mostly the timeout);
`hshake` is the median handshake time. `--by hour` gives the same per hour and provider.

## Build

```
cargo build --release          # native; the installers do this when no --binary is given
cargo test
```

Release builds are size-optimised (`opt-level = "z"`, LTO, stripped). Build on the target OS (or
cross-compile): a Linux binary built against a newer glibc than the target's will not start —
build in a container with an older distro then. Service managers must raise the open-file limit
(launchd `SoftResourceLimits.NumberOfFiles`, systemd `LimitNOFILE`; the installers set 8192):
every tunnel holds two descriptors, and launchd's default soft limit is 256.

## License

MIT
