# phone-access.ps1 —— 開關手機存取。
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\phone-access.ps1 -Enable    # 開啟
#   ... -Disable    關閉（停掉 tailscale serve、刪 remote.json；配對過的手機留著，下次開啟照樣能用）
#   ... -Status     看目前狀態
#
# 開啟會做的事：
#   - 從 tailscale status --json 讀這台電腦的 Tailscale 名稱與登入帳號，寫成資料夾裡的 remote.json（助手只接受這個帳號）
#   - tailscale serve --bg --https=8443 把 https://<名稱>:8443 轉到助手的手機代理埠（助手埠 + 1）
#     代理只接受 Tailscale 服務的連線，並補上 serve.secret；直接打助手埠並偽造 Tailscale 標頭會被擋
# 這是這台電腦的常駐網路設定，不併進 deploy-lam.ps1。

[CmdletBinding(DefaultParameterSetName = 'Status')]
param(
    [Parameter(ParameterSetName = 'Enable')][switch]$Enable,
    [Parameter(ParameterSetName = 'Disable')][switch]$Disable,
    [Parameter(ParameterSetName = 'Status')][switch]$Status
)

$ErrorActionPreference = 'Stop'

$ServePort = 8443
$DataDir   = Join-Path $env:LOCALAPPDATA 'lol-account-manager'
$Remote    = Join-Path $DataDir 'remote.json'

function Get-Tailscale {
    $cmd = Get-Command tailscale -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $default = Join-Path $env:ProgramFiles 'Tailscale\tailscale.exe'
    if (Test-Path $default) { return $default }
    throw '找不到 tailscale：先安裝 Tailscale 並登入'
}

# 跟助手同一個順序：環境變數 LAM_PORT、資料夾的 port.txt、預設 41739
function Get-HelperPort {
    if ($env:LAM_PORT) { return [int]$env:LAM_PORT.Trim() }
    $file = Join-Path $DataDir 'port.txt'
    if (Test-Path $file) { return [int]((Get-Content -Raw -Encoding UTF8 $file).Trim()) }
    return 41739
}

$ts = Get-Tailscale
# tailscale 輸出 UTF-8：主控台是 cp950 時，裝置名稱裡的中文會被解成亂碼、讓 ConvertFrom-Json 失敗
[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false

if ($Enable) {
    if (-not (Test-Path $DataDir)) { throw "找不到資料夾 $DataDir：助手還沒裝" }
    $st = & $ts status --json | Out-String | ConvertFrom-Json
    if ($st.BackendState -ne 'Running') { throw "Tailscale 沒有在跑（$($st.BackendState)）" }
    $host_ = ($st.Self.DNSName).TrimEnd('.')
    if (-not $host_) { throw 'Tailscale 沒有給這台電腦名稱：要在 tailnet 開 MagicDNS' }
    if (-not ($st.CertDomains -contains $host_)) { throw "tailnet 沒有開 HTTPS 憑證（$host_ 不在 CertDomains）：到 Tailscale 管理頁的 DNS 開啟 HTTPS Certificates" }
    $login = $st.User.([string]$st.Self.UserID).LoginName
    if (-not $login) { throw '讀不到這台電腦登入的 Tailscale 帳號' }
    $helperPort = Get-HelperPort
    $proxyPort = $helperPort + 1
    $secretPath = Join-Path $DataDir 'serve.secret'
    if (-not (Test-Path $secretPath)) {
        $bytes = New-Object byte[] 32
        [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
        $secret = -join ($bytes | ForEach-Object { $_.ToString('x2') })
        [IO.File]::WriteAllText($secretPath, $secret, (New-Object Text.UTF8Encoding $false))
    }
    & $ts serve --bg "--https=$ServePort" "http://127.0.0.1:$proxyPort" | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "tailscale serve 失敗（$LASTEXITCODE），沒有開啟" }
    # serve 成功才寫 remote.json。不帶 BOM 的 UTF-8（PowerShell 5.1 的 Set-Content -Encoding UTF8 會加 BOM；助手兩種都讀得懂）
    $json = [ordered]@{ host = $host_; port = $ServePort; owner_login = $login } | ConvertTo-Json -Compress
    [IO.File]::WriteAllText($Remote, $json, (New-Object Text.UTF8Encoding $false))
    Write-Host "已開啟：手機開著 Tailscale，用 Safari 開 https://${host_}:$ServePort/m/"
    Write-Host '接著在管理頁「設定 → 手機」按「配對手機」'
    exit 0
}

if ($Disable) {
    & $ts serve "--https=$ServePort" off | Out-Host
    if (Test-Path $Remote) { Remove-Item $Remote -Force }
    $secretPath = Join-Path $DataDir 'serve.secret'
    if (Test-Path $secretPath) { Remove-Item $secretPath -Force }
    Write-Host '已關閉手機存取（配對過的手機留著；要移除到管理頁「設定 → 手機」）'
    exit 0
}

Write-Host "remote.json：$(if (Test-Path $Remote) { Get-Content -Raw -Encoding UTF8 $Remote } else { '沒有（手機存取關閉）' })"
& $ts serve status | Out-Host
