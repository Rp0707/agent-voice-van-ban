# 1-command zero-Rust Windows auto-setup & verification script for VNBot / AI Agents.
param(
    [string]$BindHost = $(if ($env:TINYASR_HOST) { $env:TINYASR_HOST } else { "127.0.0.1" }),
    [int]$Port = $(if ($env:TINYASR_PORT) { [int]$env:TINYASR_PORT } else { 8787 }),
    [int]$Threads = $(if ($env:TINYASR_THREADS) { [int]$env:TINYASR_THREADS } else { 4 })
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
$BaseUrl = "http://${BindHost}:${Port}"
$LogFile = Join-Path $env:TEMP "tinyasr-meeting.log"

function Test-Health {
    try {
        $r = Invoke-RestMethod -Uri "$BaseUrl/api/health" -TimeoutSec 2
        return ($null -ne $r)
    } catch {
        return $false
    }
}

if (Test-Health) {
    Write-Host "[auto-setup] Server da chay san tai $BaseUrl (tai su dung tien trinh hien tai)." -ForegroundColor Green
} else {
    Write-Host "[auto-setup] Dang khoi dong tinyasr-meeting nen tren Windows tai $BaseUrl..." -ForegroundColor Cyan
    $StartScript = Join-Path $PSScriptRoot "vnbot-start.ps1"
    Start-Process -FilePath "powershell.exe" `
        -ArgumentList @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $StartScript, "-BindHost", $BindHost, "-Port", "$Port", "-Threads", "$Threads") `
        -WindowStyle Hidden `
        -RedirectStandardError $LogFile

    $Ready = $false
    for ($i = 0; $i -lt 40; $i++) {
        Start-Sleep -Milliseconds 250
        if (Test-Health) { $Ready = $true; break }
    }
    if (-not $Ready) {
        Write-Error "[auto-setup] Server khong len duoc sau 10 giay. Xem log: $LogFile"
        exit 1
    }
}

$Health = Invoke-RestMethod -Uri "$BaseUrl/api/health" -TimeoutSec 3
$ModelsOk = "FAIL"
try {
    $m = Invoke-RestMethod -Uri "$BaseUrl/v1/models" -TimeoutSec 3
    if ($m.data.id -contains "tinyasr-auto") { $ModelsOk = "OK" }
} catch {}

$McpOk = "FAIL"
try {
    $mcpRes = Invoke-RestMethod -Method Post -Uri "$BaseUrl/mcp" -ContentType "application/json" -Body '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' -TimeoutSec 3
    if ($mcpRes.result.tools.name -contains "meeting_delta") { $McpOk = "OK" }
} catch {}

Write-Host ""
Write-Host "================ VNBOT WINDOWS AUTO-SETUP REPORT ================"
Write-Host "STATUS: READY (Windows)"
Write-Host "SERVER_URL: $BaseUrl"
Write-Host "VERSION: $($Health.version)"
Write-Host "HEALTH_CHECK: OK ($BaseUrl/api/health)"
Write-Host "OPENAI_STT_CHECK: $ModelsOk ($BaseUrl/v1/models & $BaseUrl/v1/audio/transcriptions)"
Write-Host "MCP_SERVER_CHECK: $McpOk ($BaseUrl/mcp)"
Write-Host "LOG_FILE: $LogFile"
Write-Host ""
Write-Host "--- HUONG DAN KET NOI TRONG VNBOT ---"
Write-Host "1. STT cuc bo (0 ton token LLM): Cai dat -> Giong noi -> Tu luu tru (Self-hosted)"
Write-Host "   - Base URL: $BaseUrl/v1"
Write-Host "   - Model:    tinyasr-auto (hoac tinyasr-vi)"
Write-Host "2. Cai Plugin MCP (Self-host / Desktop): Tich hop -> + -> Tu GitHub"
Write-Host "   - URL: https://github.com/Rp0707/agent-voice-van-ban#vnbot-plugin"
Write-Host "3. Man hinh doc phu de & bat tieng Tab Google Meet/Zoom:"
Write-Host "   - Mo trinh duyet: $BaseUrl/"
Write-Host "================================================================="
