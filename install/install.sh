#!/usr/bin/env bash
# install.sh — install agent-netproxy for the current user on macOS or Linux. No sudo. Idempotent:
# run it again to update.
#
#   install/install.sh                     # build from this checkout if needed, install, wire agents
#   install/install.sh --binary PATH       # install a binary built elsewhere
#   install/install.sh --port 18899        # a fixed port (also used in the agents' proxy URL)
#   install/install.sh --no-agent-env      # service only; leave T3 Code / Codex settings alone
#   install/install.sh --remove            # uninstall: unwire the agents, remove service, binary,
#                                          # PATH entry and this installer's copy (logs kept)
#   install/install.sh --remove --purge    # ... and the connection log
#
#  0. port: --port, else the port of the installed service (updates keep it), else 18899 if free,
#     else a random free port in 20000-52767;
#  1. copies the binary to ~/.local/bin/agent-netproxy (added to PATH in the login shell's profile
#     if missing) and this install/ folder to ~/.local/share/agent-netproxy/install, which
#     `agent-netproxy on|off|uninstall` use;
#  2. runs `agent-netproxy serve --listen 127.0.0.1:PORT` as a user service, restarted when it
#     exits: LaunchAgent `agent-netproxy` (macOS; log ~/Library/Logs/agent-netproxy) or
#     systemd --user `agent-netproxy.service` (Linux; log ~/.local/state/agent-netproxy);
#  3. runs install/agent-env.py add: T3 Code providers go through the proxy, telemetry opt-outs,
#     Codex analytics off (see that script);
#  4. checks that a request through the proxy works and that a telemetry host gets 403.
# Running agent sessions keep their old environment; new ones use the proxy.
# Afterwards: `agent-netproxy status | start | stop | restart | on | off | uninstall`.
set -euo pipefail

PORT=""
NAME=agent-netproxy
BIN_DIR="$HOME/.local/bin"
BIN="$BIN_DIR/$NAME"
SHARE="${XDG_DATA_HOME:-$HOME/.local/share}/$NAME"
PATH_BEGIN="# >>> agent-netproxy >>>"
PATH_END="# <<< agent-netproxy <<<"
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
OS="$(uname -s)"
SRC=""; REMOVE=0; PURGE=0; AGENT_ENV=1
CHECK_URL="https://example.com/"
while [ $# -gt 0 ]; do
  case "$1" in
    --binary) SRC="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --no-agent-env) AGENT_ENV=0; shift ;;
    --remove) REMOVE=1; shift ;;
    --purge) PURGE=1; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done

agent_env() { # add|remove
  [ $AGENT_ENV = 1 ] || return 0
  local py; py="$(command -v python3 || true)"
  [ -n "$py" ] || { echo "python3 not found: agents not wired (run install/agent-env.py later)" >&2; return 1; }
  "$py" -I "$HERE/agent-env.py" "$1" --port "$PORT"
}

# profiles where ~/.local/bin must be on PATH: the login shell's, and bash's interactive one
profiles() {
  case "$(basename "${SHELL:-}")" in
    zsh) echo "$HOME/.zprofile" ;;
    bash) if [ -f "$HOME/.bash_profile" ]; then echo "$HOME/.bash_profile"; else echo "$HOME/.profile"; fi
          echo "$HOME/.bashrc" ;;
    *) echo "$HOME/.profile" ;;
  esac
}

path_add() {
  local f
  case ":$PATH:" in *":$BIN_DIR:"*) ;; *) echo "note: $BIN_DIR is not on PATH in this shell" ;; esac
  for f in $(profiles); do
    if [ -f "$f" ] && grep -q '\.local/bin' "$f"; then continue; fi
    printf '\n%s\nexport PATH="$HOME/.local/bin:$PATH"\n%s\n' "$PATH_BEGIN" "$PATH_END" >> "$f"
    echo "added ~/.local/bin to PATH in $f (new terminals)"
  done
}

path_remove() {
  local f
  for f in "$HOME/.zprofile" "$HOME/.bash_profile" "$HOME/.profile" "$HOME/.bashrc"; do
    [ -f "$f" ] && grep -qF "$PATH_BEGIN" "$f" || continue
    awk -v b="$PATH_BEGIN" -v e="$PATH_END" '$0==b{skip=1;next} $0==e{skip=0;next} !skip' "$f" > "$f.agent-netproxy.tmp" \
      && cat "$f.agent-netproxy.tmp" > "$f" && rm -f "$f.agent-netproxy.tmp"
  done
}

remove_files() { # the binary, PATH entry and installer copy; the log only with --purge
  local logs
  if [ "$OS" = Darwin ]; then logs="$HOME/Library/Logs/$NAME"; else logs="${XDG_STATE_HOME:-$HOME/.local/state}/$NAME"; fi
  rm -f "$BIN"; path_remove; rm -rf "$SHARE"
  if [ $PURGE = 1 ]; then
    rm -rf "$logs"; echo "removed: service, agent wiring, $BIN, $SHARE, log $logs"
  else
    echo "removed: service, agent wiring, $BIN, $SHARE (log kept: $logs; --purge removes it)"
  fi
}

listening() { (exec 3<>"/dev/tcp/127.0.0.1/${1:-$PORT}") 2>/dev/null; }

# port of an installed service (current or earlier label), from its plist or unit
installed_port() {
  local f
  for f in "$@"; do
    [ -f "$f" ] && grep -Eo '127\.0\.0\.1:[0-9]+' "$f" | head -1 | cut -d: -f2 && return 0
  done
  return 0
}

choose_port() { # existing service files...
  [ -n "$PORT" ] && return 0
  PORT="$(installed_port "$@")"
  [ -n "$PORT" ] && return 0
  if ! listening 18899; then PORT=18899; return 0; fi
  for _ in $(seq 1 50); do
    PORT=$((20000 + RANDOM))
    listening "$PORT" || { echo "port 18899 is taken: using $PORT"; return 0; }
  done
  echo "no free port found; pass --port" >&2; exit 1
}

if [ "$OS" = Darwin ]; then
  LABEL="$NAME"
  PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
  DOMAIN="gui/$(id -u)"
  choose_port "$PLIST"
  if [ $REMOVE = 1 ]; then
    agent_env remove || true  # unwire first: no agent is left pointing at a stopped proxy
    launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true; rm -f "$PLIST"
    remove_files; exit 0
  fi
elif [ "$OS" = Linux ]; then
  UNIT="$HOME/.config/systemd/user/$NAME.service"
  choose_port "$UNIT"
  command -v systemctl >/dev/null && systemctl --user show-environment >/dev/null 2>&1 \
    || { echo "no systemd --user session: run '$BIN serve' from your own supervisor" >&2; exit 1; }
  if [ $REMOVE = 1 ]; then
    agent_env remove || true  # unwire first: no agent is left pointing at a stopped proxy
    systemctl --user disable --now "$NAME.service" 2>/dev/null || true; rm -f "$UNIT"
    systemctl --user daemon-reload; remove_files; exit 0
  fi
else
  echo "unsupported OS $OS (Windows: install/install.ps1)" >&2; exit 1
fi

if [ -z "$SRC" ]; then
  SRC="$REPO/target/release/$NAME"
  if command -v cargo >/dev/null; then
    (cd "$REPO" && cargo build --release --quiet)  # a no-op when up to date
  elif [ ! -x "$SRC" ]; then
    echo "cargo not found: install Rust (https://rustup.rs) or pass --binary" >&2; exit 1
  fi
fi
[ -x "$SRC" ] || { echo "no executable at $SRC" >&2; exit 2; }
"$SRC" version >/dev/null || { echo "$SRC does not run on this machine" >&2; exit 2; }

mkdir -p "$BIN_DIR" "$SHARE"
cp "$SRC" "$BIN.new" && chmod 755 "$BIN.new" && mv "$BIN.new" "$BIN"
if [ "$HERE" != "$SHARE/install" ]; then
  rm -rf "$SHARE/install.new" && mkdir -p "$SHARE/install.new"
  cp "$HERE/install.sh" "$HERE/install.ps1" "$HERE/agent-env.py" "$SHARE/install.new/"
  rm -rf "$SHARE/install" && mv "$SHARE/install.new" "$SHARE/install"
fi
path_add

if [ "$OS" = Darwin ]; then
  LOGS="$HOME/Library/Logs/$NAME"
  mkdir -p "$HOME/Library/LaunchAgents" "$LOGS"
  cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array><string>$BIN</string><string>serve</string><string>--listen</string><string>127.0.0.1:$PORT</string>
    <string>--log-dir</string><string>$LOGS</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>5</integer>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>8192</integer></dict>
  <key>StandardOutPath</key><string>$LOGS/service.log</string>
  <key>StandardErrorPath</key><string>$LOGS/service.log</string>
</dict>
</plist>
EOF
  plutil -lint "$PLIST" >/dev/null
  # bootout is asynchronous: a bootstrap right after it can fail with "Bootstrap failed: 5:
  # Input/output error" and leave the service unloaded — and every agent without network.
  launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
  for _ in $(seq 1 50); do launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 || break; sleep 0.2; done
  ok=0
  for _ in 1 2 3 4 5; do
    if launchctl bootstrap "$DOMAIN" "$PLIST" 2>/dev/null; then ok=1; break; fi
    launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 && { ok=1; break; }
    sleep 1
  done
  [ $ok = 1 ] || { echo "launchctl bootstrap $PLIST failed: the service is not loaded" >&2; exit 1; }
else
  mkdir -p "$(dirname "$UNIT")"
  cat > "$UNIT" <<EOF
[Unit]
Description=agent-netproxy — local proxy for coding agents

[Service]
ExecStart=$BIN serve --listen 127.0.0.1:$PORT
Restart=always
RestartSec=2
LimitNOFILE=8192
UMask=0077

[Install]
WantedBy=default.target
EOF
  systemctl --user daemon-reload
  systemctl --user enable "$NAME.service" >/dev/null 2>&1
  systemctl --user restart "$NAME.service"
  if [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)" != yes ]; then
    echo "note: linger is off — the proxy runs only while you are logged in (sudo loginctl enable-linger $(id -un))"
  fi
fi

up=0
for _ in $(seq 1 25); do listening && { up=1; break; }; sleep 0.2; done
[ $up = 1 ] || { echo "$NAME is not listening on 127.0.0.1:$PORT — see its log" >&2; exit 1; }
agent_env add
code=$(curl -s -o /dev/null -w '%{http_code}' -x "http://install-check:x@127.0.0.1:$PORT" "$CHECK_URL" || true)
# %{http_connect} is the proxy's own answer to CONNECT: 403 = refused by the deny list. (%{http_code}
# is 000 both for a refusal and for a dead proxy, so it cannot tell them apart.)
deny=$(curl -s -o /dev/null -w '%{http_connect}' -x "http://install-check:x@127.0.0.1:$PORT" https://play.googleapis.com/log 2>/dev/null || true)
echo "manage it with: agent-netproxy status | start | stop | restart | on | off | uninstall"
echo "$("$BIN" version) on 127.0.0.1:$PORT — check: $CHECK_URL via proxy=$code (want 2xx/3xx), telemetry CONNECT=$deny (want 403)"
case "$code" in 2*|3*) ;; *) exit 1 ;; esac
[ "$deny" = 403 ]
