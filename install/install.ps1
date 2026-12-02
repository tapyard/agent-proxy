# install.ps1 — install agent-netproxy for the current user on Windows. Idempotent: run it again to
# update. Needs an elevated PowerShell (registering an S4U task), e.g. "Run as administrator" or ssh
# as an administrator:
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File install\install.ps1                 # build if needed
#   powershell -NoProfile -ExecutionPolicy Bypass -File install\install.ps1 -Binary <exe>
#   ... -Port 18899      a fixed port (also used in the agents' proxy URL)
#   ... -NoAgentEnv      service only; leave T3 Code / Codex settings alone
#   ... -Remove          uninstall: unwire the agents, remove the task, exe, PATH entry and the
#                        installer copy (logs kept)
#   ... -Remove -Purge   ... and the connection log (the whole %LOCALAPPDATA%\agent-netproxy)
#
#  0. port: -Port, else the port of the installed task (updates keep it), else 18899 if free, else
#     a random free port in 20000-52767;
#  1. copies the exe to %LOCALAPPDATA%\agent-netproxy\agent-netproxy.exe (log in ...\logs), adds that
#     folder to the user's PATH and copies install\ to ...\install (used by
#     `agent-netproxy on|off|uninstall`);
#  2. Scheduled Task "agent-netproxy": at startup, as the current user (S4U: no stored password,
#     runs without a logon), not elevated, restarted on failure;
#  3. install\agent-env.py add (Python 3 via py.exe / python.exe): T3 Code providers go through the
#     proxy, telemetry opt-outs, Codex analytics off;
#  4. checks that a request through the proxy works and that a telemetry host gets 403.
# Afterwards (new terminal): agent-netproxy status | start | stop | restart | on | off | uninstall
# (start/stop/restart/off/uninstall need an elevated PowerShell: the task is registered elevated).
param([string]$Binary, [int]$Port = 0, [switch]$NoAgentEnv, [switch]$Remove, [switch]$Purge)
$ErrorActionPreference = 'Stop'
$Name = 'agent-netproxy'
$Dir = Join-Path $env:LOCALAPPDATA $Name
$Exe = Join-Path $Dir "$Name.exe"
$Repo = Split-Path -Parent $PSScriptRoot
$CheckUrl = 'https://example.com/'
$Share = Join-Path $Dir 'install'

function Get-UserPath { $p = [Environment]::GetEnvironmentVariable('Path', 'User'); if ($p) { $p -split ';' | Where-Object { $_ } } else { @() } }
function Add-UserPath {
  $parts = @(Get-UserPath)
  if ($parts -notcontains $Dir) {
    [Environment]::SetEnvironmentVariable('Path', (($parts + $Dir) -join ';'), 'User')
    Write-Output "added $Dir to the user PATH (new terminals)"
  }
}
function Remove-UserPath {
  $parts = @(Get-UserPath)
  if ($parts -contains $Dir) { [Environment]::SetEnvironmentVariable('Path', (($parts | Where-Object { $_ -ne $Dir }) -join ';'), 'User') }
}

function Test-Listening([int]$P) {
  [bool](Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort $P -State Listen -ErrorAction SilentlyContinue)
}

function Invoke-AgentEnv([string]$Action) {  # see agent-env.py
  if ($NoAgentEnv) { return }
  $py = $null; $pre = @()
  if (Get-Command py -ErrorAction SilentlyContinue) { $py = 'py'; $pre = @('-3') }
  elseif (Get-Command python -ErrorAction SilentlyContinue) { $py = 'python' }
  elseif (Get-Command python3 -ErrorAction SilentlyContinue) { $py = 'python3' }
  else {
    $guess = Get-ChildItem (Join-Path $env:LOCALAPPDATA 'Programs\Python') -Filter python.exe -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($guess) { $py = $guess.FullName }
  }
  if (-not $py) { throw 'Python 3 not found: agents not wired (install Python, then run install\agent-env.py)' }
  & $py @pre -I (Join-Path $PSScriptRoot 'agent-env.py') $Action --port "$Port"
  if ($LASTEXITCODE -ne 0) { throw 'agent-env.py failed' }
}

# port
if ($Port -eq 0) {
  $task = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
  if ($task -and ($task.Actions[0].Arguments -match '127\.0\.0\.1:(\d+)')) { $Port = [int]$Matches[1] }
}
if ($Port -eq 0) {
  if (-not (Test-Listening 18899)) { $Port = 18899 }
  else {
    for ($i = 0; $i -lt 50 -and $Port -eq 0; $i++) {
      $p = Get-Random -Minimum 20000 -Maximum 52768
      if (-not (Test-Listening $p)) { $Port = $p; Write-Output "port 18899 is taken: using $Port" }
    }
    if ($Port -eq 0) { throw 'no free port found; pass -Port' }
  }
}

if ($Remove) {
  try { Invoke-AgentEnv 'remove' } catch { Write-Output "warning: $_" }  # unwire first
  Stop-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
  Unregister-ScheduledTask -TaskName $Name -Confirm:$false -ErrorAction SilentlyContinue
  # the task's process; `agent-netproxy uninstall` (the caller, same name) is left to exit by itself
  $caller = (Get-CimInstance Win32_Process -Filter "ProcessId=$PID").ParentProcessId
  Get-Process $Name -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $caller } |
    Stop-Process -Force -ErrorAction SilentlyContinue
  Remove-UserPath
  $Logs = Join-Path $Dir 'logs'
  $targets = @($Exe, "$Exe.new", $Share) + $(if ($Purge) { @($Dir) } else { @() })
  $gone = $true
  foreach ($f in $targets) {
    try { Remove-Item -Recurse -Force $f -ErrorAction Stop } catch { if (Test-Path $f) { $gone = $false } }
  }
  if (-not $gone) {  # the calling exe is still running: delete once it has exited
    $later = if ($Purge) { "rmdir /s /q `"$Dir`"" } else { "del /f /q `"$Exe`" & rmdir /s /q `"$Share`"" }
    Start-Process -WindowStyle Hidden cmd.exe -ArgumentList "/c ping -n 4 127.0.0.1 >nul & $later"
  }
  if ($Purge) { Write-Output "removed: task, agent wiring, PATH entry, $Dir with the log" }
  else { Write-Output "removed: task, agent wiring, $Exe, PATH entry, $Share (log kept: $Logs; -Purge removes it)" }
  exit 0
}

if (-not $Binary) {
  $Binary = Join-Path $Repo "target\release\$Name.exe"
  if (Get-Command cargo -ErrorAction SilentlyContinue) {
    Push-Location $Repo; try { cargo build --release --quiet; if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' } } finally { Pop-Location }
  } elseif (-not (Test-Path $Binary)) { throw 'cargo not found: install Rust (https://rustup.rs) or pass -Binary' }
}
if (-not (Test-Path $Binary)) { throw "no exe at $Binary" }

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
Copy-Item $Binary "$Exe.new" -Force
if ($PSScriptRoot -ne $Share) {
  New-Item -ItemType Directory -Force -Path $Share | Out-Null
  foreach ($f in 'install.ps1', 'install.sh', 'agent-env.py') { Copy-Item (Join-Path $PSScriptRoot $f) (Join-Path $Share $f) -Force }
}
Add-UserPath
# A killed process keeps its exe locked for a moment: wait, retry, and if the swap still fails
# start the old exe again so the agents are not left without the proxy.
Stop-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
Get-Process $Name -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
for ($i = 0; $i -lt 40 -and (Get-Process $Name -ErrorAction SilentlyContinue); $i++) { Start-Sleep -Milliseconds 250 }
$swapped = $false
for ($i = 0; $i -lt 20 -and -not $swapped; $i++) {
  try { Move-Item "$Exe.new" $Exe -Force; $swapped = $true } catch { Start-Sleep -Milliseconds 500 }
}
if (-not $swapped) {
  if (Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue) { Start-ScheduledTask -TaskName $Name }
  throw "cannot replace $Exe (still in use); the previous version was started again"
}
# "DOMAIN\user" from an ssh session may not resolve; the bare name does
$action = New-ScheduledTaskAction -Execute $Exe -Argument "serve --listen 127.0.0.1:$Port" -WorkingDirectory $Dir
$trigger = New-ScheduledTaskTrigger -AtStartup
$principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType S4U -RunLevel Limited
$set = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) `
  -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew
Register-ScheduledTask -TaskName $Name -Action $action -Trigger $trigger -Principal $principal -Settings $set -Force | Out-Null
Start-ScheduledTask -TaskName $Name
$up = $false
for ($i = 0; $i -lt 20 -and -not $up; $i++) { Start-Sleep -Milliseconds 500; $up = Test-Listening $Port }
if (-not $up) { throw "$Name is not listening on 127.0.0.1:$Port - see $Dir\logs and the task's history" }
Invoke-AgentEnv 'add'
$code = & curl.exe -s -o NUL -w '%{http_code}' -x "http://install-check:x@127.0.0.1:$Port" $CheckUrl
# %{http_connect}: the proxy's own answer to CONNECT (403 = deny list; a dead proxy gives 000)
$deny = & curl.exe -s -o NUL -w '%{http_connect}' -x "http://install-check:x@127.0.0.1:$Port" https://play.googleapis.com/log
Write-Output 'manage it with: agent-netproxy status | start | stop | restart | on | off | uninstall'
Write-Output "$(& $Exe version) on 127.0.0.1:$Port - check: $CheckUrl via proxy=$code (want 2xx/3xx), telemetry CONNECT=$deny (want 403)"
if ($code -notmatch '^[23]' -or $deny -ne '403') { exit 1 }
