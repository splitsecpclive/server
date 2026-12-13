# Starts the local game server with the environment this machine needs.
#
# The server reads environment variables only (it has no .env), and the local
# PostgreSQL is a portable install on port 5433 (see below), so the database
# URL must be explicit. Point the tray app on each machine at this one
# (server = 192.168.3.30:31120 in its settings) to use it. The race tunnel
# is what lets two games on this machine race: without it a guest accepts an
# invitation and then drops straight out of the lobby.
#
# Two processes: the lobby server, and the tunnels (`splitsecpclive tunnels`,
# both tunnels, recording the matches), so that restarting the lobby server
# leaves races and game-to-game traffic running. A gap there of a few seconds
# froze a guest when it left its lobby (2026-12-08). The tunnels are started
# when they are not running and otherwise left alone.
#
# Stop the lobby server with:   .\run-local.ps1 -Stop
# That asks it over its API to save its sessions and lobbies and exit, so the
# games carry on when it starts again. -Restart does that and then starts it.
# A force-kill (Get-Process ... | Stop-Process -Force) loses the lobbies.
# While players are online it refuses; -Force overrides that.
# -StopTunnels / -RestartTunnels do the same for the tunnels, which wait for
# the races under way to end first (SPLITSECPC_TUNNELS_DRAIN, 10 minutes).
# -NoStandin leaves the fake third player out, for a baseline with real players.
# -StandinPeer answers the stand-in as a real station itself (see
# SPLITSECPC_STANDIN_PEER): the race tunnel then runs in the lobby server,
# so the separate tunnels process is not started.
# -NoPollAnswer skips answering, after a restart, the poll each game is
# assumed to have sent while the server was down.
# -DebugLog logs every packet and call (addresses included: local use only).
#
# It builds first, into target-next (the running exes lock theirs), and only
# then stops the old process, copies the new exe over and starts it: a game
# whose friends-list poll goes unanswered for 0.6 s freezes, so the gap must be
# short. The new server also answers the poll each game most likely sent while
# it was down.
param(
    [switch]$Restart, [switch]$Stop, [switch]$Force,
    [switch]$RestartTunnels, [switch]$StopTunnels,
    [switch]$NoStandin, [switch]$StandinPeer, [switch]$DebugLog, [switch]$NoPollAnswer
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$serverExe = Join-Path $root 'target-fixed\debug\splitsecpclive.exe'
# Each tunnels build gets its own name: Windows keeps an exe locked for a
# moment after its process exits, which made copying over it fail.
$tunnelsDir = Join-Path $root 'target-fixed\tunnels'
$logs = Join-Path $env:TEMP 'ssr-inspect'

# Shared by both processes, and by `tunnels stop`.
$env:SPLITSECPC_DATABASE = 'host=127.0.0.1 port=5433 user=splitsecpclive dbname=splitsecpclive'
$env:SPLITSECPC_RACE_TUNNEL = '192.168.3.30'
$env:SPLITSECPC_TUNNELS = '127.0.0.1:9466'
$env:SPLITSECPC_TUNNELS_TOKEN = 'test'
$env:SPLITSECPC_LOG = if ($DebugLog) { 'debug' } else { 'info' }

function Get-Status {
    try {
        Invoke-RestMethod -Uri 'http://127.0.0.1:9470/api/v1/status' `
            -Headers @{ Authorization = 'Bearer test' } `
            -TimeoutSec 3
    } catch {
        $null
    }
}

# By path: the tray app's process is called splitsecpclive too.
function Get-DevProcess([string]$exe) {
    Get-Process -Name splitsecpclive -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }
}

function Get-DevTunnels {
    Get-Process -Name splitsecpclive -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and (Split-Path $_.Path) -eq $tunnelsDir }
}

function Test-PlayersOnline {
    if ($Force) {
        return $false
    }
    $status = Get-Status
    if ($status -and $status.players -gt 0) {
        # Write-Host: anything written to the output would become part of
        # the return value, which the caller tests, and never be shown.
        Write-Host "Refusing to stop: $(@($status.players).Count) player(s) online, $($status.lobbies) lobby/lobbies. Add -Force."
        return $true
    }
    return $false
}

function Stop-Server {
    if (-not (Get-DevProcess $serverExe)) {
        return $true
    }
    if (Test-PlayersOnline) {
        return $false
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
        Get-DevProcess $serverExe | Wait-Process -Timeout 10 -ErrorAction Stop
    } catch {
        Write-Host 'The server did not stop; forcing it.'
        Get-DevProcess $serverExe | Stop-Process -Force
        Get-DevProcess $serverExe | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
    }
    return $true
}

function Stop-Tunnels {
    $running = Get-DevTunnels
    if (-not $running) {
        return $true
    }
    if (Test-PlayersOnline) {
        return $false
    }
    & $running.Path tunnels stop | Out-Host
    Write-Host 'Asked the tunnels to stop once the races under way have ended.'
    $running | Wait-Process
    return $true
}

if ($Stop -or $StopTunnels) {
    if ($Stop -and -not (Stop-Server)) {
        exit 1
    }
    if ($StopTunnels -and -not (Stop-Tunnels)) {
        exit 1
    }
    exit
}

$env:CARGO_TARGET_DIR = Join-Path $root 'target-next'
cargo build --quiet
$built = $LASTEXITCODE
Remove-Item Env:CARGO_TARGET_DIR
if ($built -ne 0) {
    throw 'The build failed; the running processes were left alone.'
}
$built = Join-Path $root 'target-next\debug\splitsecpclive.exe'
New-Item -ItemType Directory -Force -Path $logs, (Split-Path $serverExe), $tunnelsDir | Out-Null

# Start the database if it is not up; it is a portable install, not a service.
# Postgres runs natively on Windows (no WSL, so it cannot idle out): the
# portable 17 install in D:\Prog\PostgreSQL-17, on port 5433 so that it never
# fights a WSL instance on 5432.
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

# The tunnels: replays, and the lobby API for patched-game pairs.
if ($RestartTunnels -and -not (Stop-Tunnels)) {
    exit 1
}
if ($StandinPeer) {
    # The stand-in station lives in the lobby server's own race tunnel.
    'Stand-in peer mode: the lobby server carries the race tunnel itself; the tunnels process is not started.'
} elseif (-not (Get-DevTunnels)) {
    Get-ChildItem $tunnelsDir -Filter '*.exe' | Remove-Item -ErrorAction SilentlyContinue
    $tunnelsExe = Join-Path $tunnelsDir ('splitsecpclive-{0}.exe' -f (Get-Date -Format 'yyyyMMddHHmmss'))
    Copy-Item $built $tunnelsExe
    # Keep the last run's log: it says what a stop waited for.
    $log = Join-Path $logs 'tunnels.log'
    if (Test-Path $log) { Copy-Item $log (Join-Path $logs 'tunnels.prev.log') -Force }
    $env:SPLITSECPC_TUNNELS_CONTROL = '127.0.0.1:9466'
    $env:SPLITSECPC_REPLAY_DIR = Join-Path $logs 'replays'
    # Lobby traffic capture, per run: kept even when no race is
    # played (match replays are dropped then), so failed joins
    # and syncs stay diagnosable.
    $env:SPLITSECPC_CAPTURE_RACE = Join-Path $logs ("capture-{0}.log" -f (Get-Date -Format 'yyyyMMddHHmmss'))
    $env:SPLITSECPC_LOBBY_API = '127.0.0.1:9470'
    $env:SPLITSECPC_API_TOKEN = 'test'
    $env:SPLITSECPC_METRICS = '127.0.0.1:9467'
    New-Item -ItemType Directory -Force -Path $env:SPLITSECPC_REPLAY_DIR | Out-Null
    Start-Process -FilePath $tunnelsExe -ArgumentList 'tunnels' `
        -WorkingDirectory $root -WindowStyle Hidden `
        -RedirectStandardOutput (Join-Path $logs 'tunnels.log') `
        -RedirectStandardError (Join-Path $logs 'tunnels.err.log')
    # The lobby server, started from this session, must not inherit them.
    'SPLITSECPC_TUNNELS_CONTROL', 'SPLITSECPC_REPLAY_DIR', 'SPLITSECPC_CAPTURE_RACE', 'SPLITSECPC_LOBBY_API', 'SPLITSECPC_METRICS' |
        ForEach-Object { Remove-Item "Env:$_" -ErrorAction SilentlyContinue }
    'Started the tunnels (metrics on 127.0.0.1:9467).'
}

# The lobby server.
$env:SPLITSECPC_API = '127.0.0.1:9470'
$env:SPLITSECPC_API_TOKEN = 'test'
# Read-only here (the tunnels write it): the API serves replays and folds them into road maps.
$env:SPLITSECPC_REPLAY_DIR = Join-Path $logs 'replays'
# In stand-in peer mode the lobby server carries the tunnel (and
# its capture); with a separate tunnels process it removed the
# variable above so only the tunnels capture. Per-run file.
if (-not (Test-Path Env:SPLITSECPC_CAPTURE_RACE)) {
    $env:SPLITSECPC_CAPTURE_RACE = Join-Path $logs ("capture-{0}.log" -f (Get-Date -Format 'yyyyMMddHHmmss'))
}
$env:SPLITSECPC_ADDRESS = '192.168.3.30'
$env:SPLITSECPC_NOTIFICATIONS = '1'
if ($NoStandin) {
    Remove-Item Env:SPLITSECPC_STANDIN -ErrorAction SilentlyContinue
    Remove-Item Env:SPLITSECPC_STANDIN_NAME -ErrorAction SilentlyContinue
} elseif (-not (Test-Path Env:SPLITSECPC_STANDIN) -and -not (Test-Path Env:SPLITSECPC_STANDIN_NAME)) {
    # A name set in the environment (SPLITSECPC_STANDIN or
    # SPLITSECPC_STANDIN_NAME, even an empty one) is kept; this is only
    # the default ("1" = the server's default invisible name).
    $env:SPLITSECPC_STANDIN = '1'
}
if (-not (Test-Path Env:SPLITSECPC_STANDIN_START_DELAY_SECS)) {
    # Hold the stand-in's sync toward the host (its countdown gate)
    # for two minutes after it joins: time to join and settle with
    # three players in the lobby before the race autostarts.
    $env:SPLITSECPC_STANDIN_START_DELAY_SECS = '120'
}
if ($StandinPeer -and -not $NoStandin) {
    $env:SPLITSECPC_STANDIN_PEER = '1'
    # The lobby server must not hand the race tunnel to a tunnels process.
    Remove-Item Env:SPLITSECPC_TUNNELS -ErrorAction SilentlyContinue
} else {
    Remove-Item Env:SPLITSECPC_STANDIN_PEER -ErrorAction SilentlyContinue
}
if ($NoPollAnswer) {
    $env:SPLITSECPC_NO_POLL_ANSWER = '1'
} else {
    Remove-Item Env:SPLITSECPC_NO_POLL_ANSWER -ErrorAction SilentlyContinue
}
if ($Restart -and -not (Stop-Server)) {
    exit 1
}
if (-not (Get-DevProcess $serverExe)) {
    Copy-Item $built $serverExe -Force
    Start-Process -FilePath $serverExe -ArgumentList 'server', '0.0.0.0:31120' `
        -WorkingDirectory $root -WindowStyle Hidden `
        -RedirectStandardOutput (Join-Path $logs 'server-fixed.log') `
        -RedirectStandardError (Join-Path $logs 'server-fixed.err.log')
    'Started the lobby server.'
}
