# Zero-Rust Windows launcher for Agent Voice Van Ban (tinyasr-meeting)
# 1. Uses .\bin\tinyasr-meeting.exe or .\target\release\tinyasr-meeting.exe if present.
# 2. Otherwise downloads prebuilt Windows binary from GitHub Releases (no Rust/cargo needed!).
# 3. Falls back to `cargo build --release` only if cargo is installed.
param(
    [string]$BindHost = $(if ($env:TINYASR_HOST) { $env:TINYASR_HOST } else { "127.0.0.1" }),
    [int]$Port = $(if ($env:TINYASR_PORT) { [int]$env:TINYASR_PORT } else { 8787 }),
    [int]$Threads = $(if ($env:TINYASR_THREADS) { [int]$env:TINYASR_THREADS } else { 4 }),
    [string]$ModelsDir = ""
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($ModelsDir)) {
    $ModelsDir = Join-Path $RootDir "models"
}

$Repo = "Rp0707/agent-voice-van-ban"
$BinDir = Join-Path $RootDir "bin"
$BinLocal = Join-Path $BinDir "tinyasr-meeting.exe"
$BinTarget = Join-Path $RootDir "target\release\tinyasr-meeting.exe"
$Bin = $null

if (Test-Path $BinLocal) {
    $Bin = $BinLocal
} elseif (Test-Path $BinTarget) {
    $Bin = $BinTarget
} else {
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    $Url = "https://github.com/$Repo/releases/latest/download/tinyasr-meeting-windows-x86_64.exe"
    Write-Host "[vnbot-start] Dang tai ban dung san Windows (khong can cai Rust/cargo)..." -ForegroundColor Cyan
    try {
        Invoke-WebRequest -Uri $Url -OutFile $BinLocal -UseBasicParsing
        if ((Test-Path $BinLocal) -and ((Get-Item $BinLocal).Length -gt 100000)) {
            $Bin = $BinLocal
        } else {
            Remove-Item -Force -ErrorAction SilentlyContinue $BinLocal
        }
    } catch {
        Remove-Item -Force -ErrorAction SilentlyContinue $BinLocal
    }
}

if (-not $Bin) {
    if (Get-Command cargo -ErrorAction SilentlyContinue) {
        Write-Host "[vnbot-start] Chua co ban release, dang tu build bang cargo --release..." -ForegroundColor Yellow
        Push-Location $RootDir
        try {
            & cargo build --release --bin tinyasr-meeting
        } finally {
            Pop-Location
        }
        $Bin = $BinTarget
    } else {
        Write-Error "[vnbot-start] Khong tim thay bin\tinyasr-meeting.exe va may chua cai Rust/cargo. Hay tai file tinyasr-meeting-windows-x86_64.exe tai https://github.com/$Repo/releases"
        exit 1
    }
}

& $Bin --host $BindHost --port $Port --models-dir $ModelsDir --threads $Threads
