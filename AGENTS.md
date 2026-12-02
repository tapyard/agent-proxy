# AGENTS.md

## Installing agent-netproxy for a user

Follow [README → Install for a user](README.md#install-for-a-user). In short:

1. On the user's machine, as that user: clone the repo, then run `install/install.sh` (macOS,
   Linux) or `install\install.ps1` from an elevated PowerShell (Windows). Give `--port` only if the
   user asks for one.
2. Success is exit code 0 and a last line ending in `want 2xx/3xx` and
   `telemetry CONNECT=403 (want 403)`; then `agent-netproxy status` shows the proxy answering and
   the wired agents. Anything else: read the service log (README → Manage) and fix it, or run
   `agent-netproxy off` / the installer's `--remove` before you leave. Never leave the agents wired
   to a proxy that is not answering — they lose the network.
3. Tell the user the port, the commands (`agent-netproxy status | on | off | uninstall`, in a
   new terminal; elevated PowerShell on Windows for all but `status`), which agents were wired (the installer prints T3 Code providers and
   Codex homes), and that running agent sessions pick the proxy up only when restarted. For agents
   started from a shell, add the wiring from README → Wiring the agents with the printed port.
4. Remote install over ssh works the same way: copy the repo (or `install/` plus a binary built
   for that OS/CPU) and run the installer there; on Windows ssh in as an administrator.

Care points:

- If your own session goes through this proxy, a reinstall restarts it under you. The installer
  waits for the service and checks the port, but run it as one command and check the result in
  the same command — and have the bring-back command from the README at hand.
- Check the proxy with `agent-netproxy status`. Do not judge it by `curl -w '%{http_code}'`
  against a denied host: `000` is also what a dead proxy returns.
- To take the proxy out of the agents' path use `agent-netproxy off`, never a bare service stop.
- `install/agent-env.py` writes only the current user's T3 Code settings and Codex `config.toml`.
  It keeps no backups on purpose (they hold API keys); do not add any.

## Changing the code

- `cargo fmt`, `cargo test` (all green) and `cargo build --release` before a commit.
- Bump `version` in `Cargo.toml` for every behaviour change; the version is in `serve`'s start line
  and the installers' output, which is how a deployment is checked.
- Keep README in step with flags, commands, defaults, the deny list and the installers.
- Test service changes on all three systems: install, `status`, `stop` (refused), `restart`, `off`,
  `on`, `uninstall`, install again.
- Never log more than the event fields: no URLs, headers, credentials or payload.
- `gitleaks dir --redact .` and `gitleaks git --redact` must pass (`.gitleaks.toml`; CI runs both):
  no secrets, real home paths, e-mail or IP addresses — examples use `example.com`, `/home/me`,
  `127.0.0.1` and the RFC 5737 ranges.
- The repo stays generic: no machine names, hosts or accounts of any particular user.
