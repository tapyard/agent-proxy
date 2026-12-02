#!/usr/bin/env python3
"""agent-env.py — point this user's coding agents at agent-netproxy and switch off their telemetry.

  python3 agent-env.py add    [--port 18899] [--t3-settings PATH]
  python3 agent-env.py remove [--port 18899] [--t3-settings PATH]

Called by install.sh / install.ps1; safe to run on its own and to run again (idempotent).
Only the current user's files are touched.

add:
  * T3 Code (~/.t3/userdata/settings.json, skipped when absent): every providerInstances entry gets
      HTTPS_PROXY / HTTP_PROXY / https_proxy / http_proxy = http://<instance id>:x@127.0.0.1:PORT
      NO_PROXY / no_proxy = localhost,127.0.0.1,::1
      HOMEBREW_NO_ANALYTICS = 1
    and claudeAgent-driver instances also DISABLE_TELEMETRY = 1, DISABLE_ERROR_REPORTING = 1.
    The instance id becomes the provider tag in the proxy log. New agent sessions pick it up.
  * Codex (~/.codex, $CODEX_HOME and every T3 codex instance's config.homePath, when they exist):
    `[analytics] enabled = false` in config.toml. Codex analytics events share chatgpt.com with
    model traffic, so only this switch stops them (the proxy drops the Statsig host ab.chatgpt.com).
remove: drops those env entries from T3 again; Codex analytics stays off (harmless).

No backups are written: T3's settings.json holds API keys. Each file is replaced atomically (an
owner-only temp file in the same directory, then rename), so a failed run leaves the old file.
Backups left by earlier versions (*.backup-*-netproxy, *.backup-*-agy-proxy) are deleted.
"""
import argparse
import glob
import json
import os
import re
import tempfile
import urllib.parse

ENV_PROXY = ("HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "https_proxy", "http_proxy", "no_proxy")
ENV_ALL = ENV_PROXY + ("HOMEBREW_NO_ANALYTICS",)
ENV_CLAUDE = ("DISABLE_TELEMETRY", "DISABLE_ERROR_REPORTING")
NO_PROXY = "localhost,127.0.0.1,::1"
OLD_BACKUPS = (".backup-*-netproxy", ".backup-*-agy-proxy")


def atomic_write(path, text):
    """Owner-only temp file (mkstemp: 0600) in the same directory, then rename over `path`."""
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path) or ".", prefix=".agent-env-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as f:
            f.write(text)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def drop_old_backups(path):
    gone = 0
    for suffix in OLD_BACKUPS:
        for b in glob.glob(glob.escape(path) + suffix):
            try:
                os.unlink(b)
                gone += 1
            except OSError:
                pass
    return gone


def codex_analytics_off(home):
    """Ensures `[analytics] enabled = false` in <home>/config.toml. Returns a status, None if no home."""
    home = os.path.expanduser(home)
    if not os.path.isdir(home):
        return None
    path = os.path.join(home, "config.toml")
    drop_old_backups(path)
    text = ""
    if os.path.exists(path):
        with open(path, encoding="utf-8") as f:
            text = f.read()
    lines = text.splitlines()
    start = next((i for i, l in enumerate(lines) if re.match(r"\s*\[analytics\]\s*(#.*)?$", l)), None)
    if start is None:
        new = text.rstrip("\n") + ("\n\n" if text.strip() else "") + "[analytics]\nenabled = false\n"
    else:
        end = next((i for i in range(start + 1, len(lines)) if re.match(r"\s*\[", lines[i])), len(lines))
        key = next((i for i in range(start + 1, end) if re.match(r"\s*enabled\s*=", lines[i])), None)
        if key is not None and re.match(r"\s*enabled\s*=\s*false\b", lines[key]):
            return "already off"
        if key is not None:
            lines[key] = "enabled = false"
        else:
            lines.insert(start + 1, "enabled = false")
        new = "\n".join(lines) + "\n"
    atomic_write(path, new)
    return "turned off"


def patch_t3(action, settings, port):
    """Returns the codex homes named by T3 instances."""
    if not os.path.exists(settings):
        print("T3 Code: no %s — skipped" % settings)
        return set()
    gone = drop_old_backups(settings)
    if gone:
        print("T3 Code: deleted %d old settings.json backup(s)" % gone)
    with open(settings, encoding="utf-8") as f:
        d = json.load(f)
    homes, done = set(), []
    for iid, inst in (d.get("providerInstances") or {}).items():
        driver = inst.get("driver", "")
        drop = ENV_ALL + (ENV_CLAUDE if driver == "claudeAgent" else ())
        env = [e for e in inst.get("environment", []) if e.get("name") not in drop]
        if action == "add":
            url = "http://%s:x@127.0.0.1:%s" % (urllib.parse.quote(iid, safe=""), port)
            add = [("HTTPS_PROXY", url), ("HTTP_PROXY", url), ("NO_PROXY", NO_PROXY),
                   ("https_proxy", url), ("http_proxy", url), ("no_proxy", NO_PROXY),
                   ("HOMEBREW_NO_ANALYTICS", "1")]
            if driver == "claudeAgent":
                add += [("DISABLE_TELEMETRY", "1"), ("DISABLE_ERROR_REPORTING", "1")]
            env += [{"name": n, "value": v, "sensitive": False} for n, v in add]
        inst["environment"] = env
        if driver == "codex":
            homes.add((inst.get("config") or {}).get("homePath") or "~/.codex")
        done.append(iid)
    atomic_write(settings, json.dumps(d, indent=2, ensure_ascii=False) + "\n")
    print("T3 Code providers %s: %s" % ("routed through the proxy" if action == "add" else "proxy env removed",
                                        " ".join(done) or "(none)"))
    return homes


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("action", choices=("add", "remove"))
    ap.add_argument("--port", type=int, default=18899)
    ap.add_argument("--t3-settings", default=os.path.join("~", ".t3", "userdata", "settings.json"))
    a = ap.parse_args()
    homes = {"~/.codex"} | ({os.environ["CODEX_HOME"]} if os.environ.get("CODEX_HOME") else set())
    homes |= patch_t3(a.action, os.path.expanduser(a.t3_settings), a.port)
    if a.action == "add":
        for home in sorted({os.path.normpath(os.path.expanduser(h)) for h in homes}):
            status = codex_analytics_off(home)
            if status:
                print("Codex analytics %s: %s" % (status, home))


if __name__ == "__main__":
    main()
