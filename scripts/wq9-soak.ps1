# WQ-9 T5.3 — 100k soak orchestrator (dry-run by default).
#
# Plan: 1k files, 10k memories, 100 QPS search, 100k accesses. It uses a
# dedicated synthetic store and ports (3032/18012) so it never touches the
# shadow window store or a personal store.
#
#   pwsh -NoProfile -File .\scripts\wq9-soak.ps1              # print the plan
#   pwsh -NoProfile -File .\scripts\wq9-soak.ps1 -Prepare     # create 1k files + git repo
#   pwsh -NoProfile -File .\scripts\wq9-soak.ps1 -Execute     # heavy run (20+ min)
#
# Do not run -Execute while the T3.5/T5.1 gates or another agent's build are
# running: the soak is intentionally CPU/IO heavy and is not part of the
# weekly shadow review.

[CmdletBinding()]
param(
    [string]$ShadowRoot = "C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9",
    [string]$RepoRoot = "C:\Users\fabio\.local\share\opencode\worktree\936ebc\wq9-t41",
    [int]$Port = 3032,
    [int]$SurrealPort = 18012,
    [int]$Files = 1000,
    [int]$Memories = 10000,
    [int]$Qps = 100,
    [int]$Accesses = 100000,
    [switch]$Prepare,
    [switch]$Execute,
    [switch]$Baseline,
    [switch]$Reset
)

$ErrorActionPreference = "Stop"

$SoakRoot = Join-Path $ShadowRoot "soak"
$SoakRepo = Join-Path $SoakRoot "repo"
$SoakConfig = Join-Path $SoakRoot "config.json"
$SoakBin = Join-Path $ShadowRoot "bin\ibis.exe"
$SoakPid = Join-Path $SoakRoot "daemon.pid"
$SoakLog = Join-Path $SoakRoot "plugin.log"
$Reports = Join-Path $SoakRoot "reports"
$Client = Join-Path $RepoRoot "scripts\wq9-soak-client.mjs"

function Test-TcpPort {
    param([string]$TargetHost, [int]$TargetPort, [int]$TimeoutMs = 400)
    $client = [System.Net.Sockets.TcpClient]::new()
    try {
        $task = $client.ConnectAsync($TargetHost, $TargetPort)
        if (-not $task.Wait($TimeoutMs)) { return $false }
        return $client.Connected
    } catch {
        return $false
    } finally {
        $client.Dispose()
    }
}

function Write-SoakConfig {
    param([string]$Mode)
    $config = [ordered]@{
        runtime_mode = "personal"
        mode = "sse"
        port = $Port
        bind_address = "127.0.0.1"
        db_url = "ws://127.0.0.1:$SurrealPort/rpc"
        db_data_path = "$($SoakRoot -replace '\\','/')/db"
        logs_root = "$($SoakRoot -replace '\\','/')/logs"
        log_file = "$($SoakRoot -replace '\\','/')/plugin.log"
        log_level = "INFO"
        auto_scan = $false
        discovery_root = $SoakRoot
        projects = @(
            @{
                name = "soak"
                # No workspace root: the synthetic seed must not write git
                # claim commits (10k team memories would mean 10k commits).
                working_repo_path = ""
            }
        )
        memory = @{
            git_store = @{ personal_claims = "db_only" }
            dynamics = @{
                enabled = $true
                mode = $Mode
                ingest = @{ enabled = ($Mode -eq "enforce") }
                retrieval = @{ enabled = ($Mode -eq "enforce") }
                promotion = @{ enabled = $false }
                decay_sweep = @{ enabled = $false }
                access_log = @{ enabled = $true; top_hits = 3; retention_days = 90 }
            }
        }
    }
    $config | ConvertTo-Json -Depth 8 | Set-Content -Path $SoakConfig -Encoding utf8
}

if (-not (Test-Path $Client)) { throw "Soak client missing: $Client" }

if (-not $Prepare -and -not $Execute) {
    Write-Host "WQ-9 T5.3 soak plan (dry run)"
    Write-Host ""
    Write-Host "  synthetic store   $SoakRoot"
    Write-Host "  synthetic repo    $SoakRepo ($Files files)"
    Write-Host "  HTTP MCP          http://127.0.0.1:$Port/mcp"
    Write-Host "  SurrealDB         ws://127.0.0.1:$SurrealPort/rpc"
    Write-Host "  memories          $Memories (memory_add, 50 QPS seed phase)"
    Write-Host "  accesses          $Accesses (memory_search, $Qps QPS search phase)"
    Write-Host ""
    Write-Host "Steps:"
    Write-Host "  1. pwsh -File scripts\wq9-soak.ps1 -Prepare"
    Write-Host "  2. pwsh -File scripts\wq9-soak.ps1 -Execute -Baseline -Reset  # clean baseline"
    Write-Host "  3. pwsh -File scripts\wq9-soak.ps1 -Execute -Reset           # clean dynamics"
    Write-Host ""
    Write-Host "  -Reset removes only <soak>\db and the soak logs, so each pass seeds"
    Write-Host "  the same 10k rows; reports are kept."
    Write-Host ""
    Write-Host "Gates (compare baseline vs dynamics):"
    Write-Host "  - search p95 +<= 5 ms; ingest p95 +<= 10%"
    Write-Host "  - error rate < 0.1%; no OOM; DB growth bounded"
    Write-Host "  - buffer flush p95 <= 200 ms; no lost accesses"
    Write-Host "  - cluster write bytes/event <= 4 KB (T3.3 measured 14 B/event)"
    Write-Host ""
    Write-Host "The soak is not run automatically and must not overlap the A/B gates."
    exit 0
}

if ($Prepare) {
    if (-not (Test-Path $SoakRoot)) { New-Item -ItemType Directory -Force -Path $SoakRoot | Out-Null }
    if (-not (Test-Path $SoakRepo)) { New-Item -ItemType Directory -Force -Path $SoakRepo | Out-Null }
    if (-not (Test-Path $Reports)) { New-Item -ItemType Directory -Force -Path $Reports | Out-Null }
    Write-Host "Creating $Files synthetic files under $SoakRepo ..."
    for ($i = 1; $i -le $Files; $i++) {
        $pkg = "pkg{0:D3}" -f ($i % 100)
        $dir = Join-Path $SoakRepo "src\$pkg"
        if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
        $file = Join-Path $dir ("mod{0:D4}.rs" -f $i)
        $body = @"
// WQ-9 soak fixture file $i
// Subsystem: $($i % 10); package: $pkg
pub fn soak_$($i)(input: u64) -> u64 {
    let scale = $($i % 97 + 1);
    input.wrapping_mul(scale).wrapping_add($i)
}

#[cfg(test)]
mod tests {
    #[test]
    fn soak_$($i)_smoke() {
        assert!(super::soak_$($i)(1) >= 1);
    }
}
"@
        Set-Content -Path $file -Value $body -Encoding utf8
    }
    if (-not (Test-Path (Join-Path $SoakRepo ".git"))) {
        Push-Location $SoakRepo
        try {
            & git init -q
            & git add -A
            & git -c user.name="wq9-soak" -c user.email="wq9-soak@example.invalid" commit -q -m "wq9 soak fixture"
        } finally {
            Pop-Location
        }
    }
    Write-Host "Prepared $Files files in $SoakRepo"
    exit 0
}

# ---------------------------------------------------------------------------
# -Execute
# ---------------------------------------------------------------------------
if (-not (Test-Path $SoakRepo)) { throw "Run -Prepare first: $SoakRepo is missing." }
if (-not (Test-Path $SoakBin)) { throw "Shadow binary missing: $SoakBin" }
if (-not (Test-Path $Reports)) { New-Item -ItemType Directory -Force -Path $Reports | Out-Null }

if (Test-Path $SoakPid) {
    $old = Get-Content $SoakPid -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($old -and (Get-Process -Id ([int]$old) -ErrorAction SilentlyContinue)) {
        throw "Soak daemon already running (pid $old); stop it first."
    }
    Remove-Item $SoakPid -Force -ErrorAction SilentlyContinue
}
if (Test-TcpPort "127.0.0.1" $Port) { throw "Port $Port is already in use." }
if (Test-TcpPort "127.0.0.1" $SurrealPort) { throw "Port $SurrealPort is already in use." }

if ($Reset) {
    $dbDir = Join-Path $SoakRoot "db"
    if (Test-Path $dbDir) {
        $resolved = [System.IO.Path]::GetFullPath($dbDir).TrimEnd('\')
        $expected = [System.IO.Path]::GetFullPath((Join-Path $SoakRoot "db")).TrimEnd('\')
        if ($resolved -ne $expected -or -not $resolved.StartsWith([System.IO.Path]::GetFullPath($ShadowRoot).TrimEnd('\') + '\')) {
            throw "Refusing to reset unexpected path: $resolved"
        }
        Remove-Item -LiteralPath $dbDir -Recurse -Force
    }
    foreach ($name in @("plugin.log", "daemon.stdout.log", "daemon.stderr.log")) {
        $path = Join-Path $SoakRoot $name
        if (Test-Path $path) { Remove-Item -LiteralPath $path -Force }
    }
    Write-Host "Soak store reset (db + logs); reports kept."
}

$mode = if ($Baseline) { "shadow" } else { "enforce" }
$label = if ($Baseline) { "baseline" } else { "dynamics" }
Write-SoakConfig -Mode $mode

$env:IBIS_DATA_DIR = $SoakRoot
$env:IBIS_MCP_URL = "http://127.0.0.1:$Port/mcp"
$env:PORT = "$Port"
$env:SURREAL_URL = "ws://127.0.0.1:$SurrealPort/rpc"
$env:RUNTIME_MODE = "personal"

Write-Host "Starting soak daemon ($label, mode=$mode) ..."
$proc = Start-Process -FilePath $SoakBin `
    -ArgumentList @("run", "--mode", "sse", "--port", "$Port", "--log-level", "INFO") `
    -WorkingDirectory $SoakRoot `
    -RedirectStandardOutput (Join-Path $SoakRoot "daemon.stdout.log") `
    -RedirectStandardError (Join-Path $SoakRoot "daemon.stderr.log") `
    -PassThru -WindowStyle Hidden
Set-Content -Path $SoakPid -Value $proc.Id -Encoding ascii

$deadline = (Get-Date).AddSeconds(120)
$ready = $false
while ((Get-Date) -lt $deadline) {
    if ($proc.HasExited) { break }
    if (Test-TcpPort "127.0.0.1" $Port 500) { $ready = $true; break }
    Start-Sleep -Milliseconds 500
}
if (-not $ready) {
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    Remove-Item $SoakPid -Force -ErrorAction SilentlyContinue
    throw "Soak daemon did not answer on port $Port."
}

try {
    Write-Host "Indexing $SoakRepo ..."
    & $SoakBin ingest code --path $SoakRepo 2>&1 | Select-Object -Last 10
    $ingestCode = $LASTEXITCODE

    $seedOut = Join-Path $Reports "seed-$label.json"
    Write-Host "Seeding $Memories memories at 50 QPS ..."
    & node $Client --url "http://127.0.0.1:$Port/mcp" --mode seed --total $Memories --qps 50 --concurrency 10 --project soak --out $seedOut
    $seedCode = $LASTEXITCODE

    $searchOut = Join-Path $Reports "search-$label.json"
    Write-Host "Running $Accesses accesses at $Qps QPS ..."
    & node $Client --url "http://127.0.0.1:$Port/mcp" --mode search --total $Accesses --qps $Qps --concurrency 20 --project soak --out $searchOut
    $searchCode = $LASTEXITCODE

    $dbSize = 0
    if (Test-Path (Join-Path $SoakRoot "db")) {
        $dbSize = (Get-ChildItem (Join-Path $SoakRoot "db") -Recurse -File -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum
    }
    $logSize = if (Test-Path $SoakLog) { (Get-Item $SoakLog).Length } else { 0 }
    $summary = [ordered]@{
        label = $label
        mode = $mode
        ingest_exit = $ingestCode
        seed_exit = $seedCode
        search_exit = $searchCode
        db_bytes = $dbSize
        log_bytes = $logSize
        search_report = $searchOut
    }
    $summaryPath = Join-Path $Reports "summary-$label.json"
    $summary | ConvertTo-Json -Depth 4 | Set-Content -Path $summaryPath -Encoding utf8
    Write-Host "Soak summary: $summaryPath"
} finally {
    Write-Host "Stopping soak daemon ..."
    & taskkill.exe /PID $proc.Id /T /F 2>&1 | Out-Null
    Remove-Item $SoakPid -Force -ErrorAction SilentlyContinue
}
