# Starts the local game server with the environment this machine needs.
#
# The server reads environment variables only (it has no .env), and the local
# PostgreSQL is a portable install on port 5433 (see below), so the database
# URL must be explicit. Point the tray app on each machine at this one
# (server = 192.168.3.30:31120 in its settings) to use it. The race tunnel
# is what lets two games on this machine race: without it a guest accepts an
# invitation and then drops straight out of the lobby.
#
# Stop it with:   .\run-local.ps1 -Stop
# That asks the running server over its API to save its sessions and lobbies
# and exit, so the games carry on when it starts again. -Restart does that and
# then starts it. A force-kill (Get-Process ... | Stop-Process -Force) loses the
# lobbies. While players are online it refuses; -Force overrides that, but a
# restart in the middle of a race can freeze the games when they leave it.
# -NoStandin leaves the fake third player out, for a baseline with real players.
# -DebugLog logs every packet and call (addresses included: local use only).
#
# It builds first, into target-next (the running exe locks target-fixed), and
# only then stops the old server, copies the new exe over and starts it: a
# game whose friends-list poll goes unanswered for 0.6 s freezes, so the gap
# must be short. The new server also answers the poll each game most likely
# sent while it was down.
param([switch]$Restart, [switch]$Stop, [switch]$Force, [switch]$NoStandin, [switch]$DebugLog)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path

function Get-Status {
    try {
        Invoke-RestMethod -Uri 'http://127.0.0.1:9470/api/v1/status' `
            -Headers @{ Authorization = 'Bearer test' } `
            -TimeoutSec 3
    } catch {
        $null
    }
}

# The dev server only: the tray app's process is called splitsecpclive too.
function Get-DevServer {
    $exe = Join-Path $root 'target-fixed\debug\splitsecpclive.exe'
    Get-Process -Name splitsecpclive -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }
}

function Stop-Server {
    if (-not (Get-DevServer)) {
        return $true
    }
    if (-not $Force) {
        $status = Get-Status
        if ($status -and $status.players -gt 0) {
            # Write-Host: anything written to the output would become part of
            # the return value, which the caller tests, and never be shown.
            Write-Host "Refusing to stop: $(@($status.players).Count) player(s) online, $($status.lobbies) lobby/lobbies."
            Write-Host 'A restart now can freeze them when they leave the race. Restart between sessions, or add -Force.'
            return $false
        }
    }
    try {
        Invoke-RestMethod -Method Post `
            -Uri 'http://127.0.0.1:9470/api/v1/shutdown' `
            -Headers @{ Authorization = 'Bearer test' } `
            -TimeoutSec 5 | Out-Null
        Write-Host 'Asked the server to save and stop.'
    } catch {
        Write-Host 'The API did not answer; its lobbies cannot be saved.'
    }
    try {
        Get-DevServer | Wait-Process -Timeout 10 -ErrorAction Stop
    } catch {
        Write-Host 'The server did not stop; forcing it.'
        Get-DevServer | Stop-Process -Force
        Get-DevServer | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
    }
    return $true
}

if ($Stop) {
    if (-not (Stop-Server)) {
        exit 1
    }
    exit
}

$env:CARGO_TARGET_DIR = Join-Path $root 'target-next'
cargo build --quiet
$built = $LASTEXITCODE
Remove-Item Env:CARGO_TARGET_DIR
if ($built -ne 0) {
    throw 'The build failed; the running server was left alone.'
}

# Postgres runs natively on Windows (no WSL, so it cannot idle out): the
# portable 17 install in D:\Prog\PostgreSQL-17, on port 5433 so that it never
# fights a WSL instance on 5432.
$env:SPLITSECPC_DATABASE = 'host=127.0.0.1 port=5433 user=splitsecpclive dbname=splitsecpclive'
$env:SPLITSECPC_API = '127.0.0.1:9470'
$env:SPLITSECPC_API_TOKEN = 'test'
$env:SPLITSECPC_ADDRESS = '192.168.3.30'
$env:SPLITSECPC_REPLAY_DIR = Join-Path $env:TEMP 'ssr-inspect\replays'
$env:SPLITSECPC_RACE_TUNNEL = '192.168.3.30'
$env:SPLITSECPC_NOTIFICATIONS = '1'
$env:SPLITSECPC_LOG = if ($DebugLog) { 'debug' } else { 'info' }
if ($NoStandin) {
    Remove-Item Env:SPLITSECPC_STANDIN -ErrorAction SilentlyContinue
} else {
    $env:SPLITSECPC_STANDIN = 'Stand-in'
}

$logs = Join-Path $env:TEMP 'ssr-inspect'
New-Item -ItemType Directory -Force -Path $logs, $env:SPLITSECPC_REPLAY_DIR | Out-Null

# Start the database if it is not up; it is a portable install, not a service.
function Test-Port([int]$port) {
    $client = New-Object Net.Sockets.TcpClient
    try { $client.Connect('127.0.0.1', $port); $true } catch { $false } finally { $client.Dispose() }
}
$postgres = 'D:\Prog\PostgreSQL-17'
if (-not (Test-Port 5433)) {
    if (-not (Test-Path (Join-Path $postgres 'bin\pg_ctl.exe'))) {
        throw "The game database is not running and $postgres is missing."
    }
    & (Join-Path $postgres 'bin\pg_ctl.exe') -D (Join-Path $postgres 'data') `
        -l (Join-Path $postgres 'data\server.log') -w start | Out-Null
    'Started the game database on port 5433.'
}

if ($Restart -and -not (Stop-Server)) {
    exit 1
}
$exe = Join-Path $root 'target-fixed\debug\splitsecpclive.exe'
New-Item -ItemType Directory -Force -Path (Split-Path $exe) | Out-Null
Copy-Item (Join-Path $root 'target-next\debug\splitsecpclive.exe') $exe -Force
Start-Process `
    -FilePath (Join-Path $root 'target-fixed\debug\splitsecpclive.exe') `
    -ArgumentList 'server', '0.0.0.0:31120' `
    -WorkingDirectory $root `
    -WindowStyle Hidden `
    -RedirectStandardOutput (Join-Path $logs 'server-fixed.log') `
    -RedirectStandardError (Join-Path $logs 'server-fixed.err.log')

Start-Sleep -Seconds 3
Get-Content (Join-Path $logs 'server-fixed.log') -TotalCount 4
