# install-lam.ps1 —— 讓助手隨 Windows 登入啟動，並建立「開啟帳號管理」捷徑。
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\install-lam.ps1             # 安裝（先跑 deploy-lam.ps1 產生 bin\lam.exe）
#   ... -Uninstall    移除排程與捷徑（資料夾 %LOCALAPPDATA%\lol-account-manager 保留，裡面是帳號資料）
#
# 會做的事：
#   - 排程 LAM-AtLogon：目前使用者登入時跑 bin\lam.exe serve（lam.exe 是 windows 子系統，沒有主控台視窗）
#   - 開始功能表與桌面各一個「開啟帳號管理」捷徑：跑 bin\lam.exe open（助手沒在跑會先啟動它，再開瀏覽器分頁）
#   - 立刻啟動一次助手

[CmdletBinding()]
param([switch]$Uninstall)

$ErrorActionPreference = 'Stop'

$Root  = Split-Path -Parent $PSScriptRoot
$Exe   = Join-Path $Root 'bin\lam.exe'
$Task  = 'LAM-AtLogon'
$Name  = '開啟帳號管理.lnk'
$Links = @(
    (Join-Path ([Environment]::GetFolderPath('Programs')) $Name),
    (Join-Path ([Environment]::GetFolderPath('Desktop')) $Name)
)

if ($Uninstall) {
    if (Get-ScheduledTask -TaskName $Task -ErrorAction SilentlyContinue) {
        Unregister-ScheduledTask -TaskName $Task -Confirm:$false
        Write-Host "已移除排程 $Task"
    }
    foreach ($l in $Links) { if (Test-Path $l) { Remove-Item $l -Force; Write-Host "已移除 $l" } }
    Get-CimInstance Win32_Process -Filter "Name='lam.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -ieq $Exe } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
    Write-Host '帳號資料保留在' (Join-Path $env:LOCALAPPDATA 'lol-account-manager')
    exit 0
}

if (-not (Test-Path $Exe)) { throw "找不到 $Exe，先跑 tools\deploy-lam.ps1" }

$action    = New-ScheduledTaskAction -Execute $Exe -Argument 'serve' -WorkingDirectory (Split-Path $Exe)
$trigger   = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
# 排程預設 Priority 7＝低於標準＋低 I/O 優先權：助手啟動要 17–20 秒（直接跑 0.5 秒，2026-11-03 實測），改成一般的 4
$settings  = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -Priority 4
$principal = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType Interactive -RunLevel Limited
Register-ScheduledTask -TaskName $Task -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force | Out-Null
Write-Host "已建立排程 $Task（登入時啟動助手）"

$shell = New-Object -ComObject WScript.Shell
foreach ($l in $Links) {
    $s = $shell.CreateShortcut($l)
    $s.TargetPath = $Exe
    $s.Arguments = 'open'
    $s.WorkingDirectory = Split-Path $Exe
    $s.Description = '開啟 LoL 帳號管理頁'
    $s.Save()
    Write-Host "已建立捷徑 $l"
}

& schtasks.exe /Run /TN $Task | Out-Null
Write-Host '助手已啟動。用「開啟帳號管理」捷徑開一次管理頁，之後可以把那一頁加入書籤。'
