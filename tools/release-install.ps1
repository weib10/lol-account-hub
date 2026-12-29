# install.ps1（repo 內為 tools\release-install.ps1）—— GitHub Release 版的安裝、升級與解除安裝腳本。
#
# 用法（在解壓縮後的 Release 資料夾內執行）：
#   powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1              # 安裝或升級
#   powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall   # 解除安裝（保留帳號資料）
#
# 會做的事：
#   - 程式安裝到 %LOCALAPPDATA%\lol-account-hub\（與帳號資料夾 %LOCALAPPDATA%\lol-account-manager 分開，
#     安裝完刪除解壓縮的下載資料夾不影響使用）
#   - 複製 lam.exe 與隨附檔案（phone-access.ps1、LICENSE、Inter-LICENSE.txt、THIRD_PARTY_LICENSES.txt）
#   - 註冊／更新登入排程 LAM-AtLogon（目前使用者登入時背景啟動 lam.exe serve）
#   - 建立開始功能表與桌面「開啟帳號管理」捷徑（執行 lam.exe open）
#   - 啟動排程並等待 http://127.0.0.1:<port>/healthz 回應（最多 15 秒）
#
# 選用參數：
#   -InstallDir   覆蓋安裝資料夾（預設：%LOCALAPPDATA%\lol-account-hub）
#   -ProgramsDir  覆蓋開始功能表 Programs 資料夾（預設：系統 Programs）
#   -DesktopDir   覆蓋桌面資料夾（預設：系統 Desktop）

[CmdletBinding()]
param(
    [switch]$Uninstall,
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'lol-account-hub'),
    [string]$ProgramsDir = ([Environment]::GetFolderPath('Programs')),
    [string]$DesktopDir = ([Environment]::GetFolderPath('Desktop'))
)

$ErrorActionPreference = 'Stop'

$Task           = 'LAM-AtLogon'
$LinkName       = '開啟帳號管理.lnk'
$DataDir        = Join-Path $env:LOCALAPPDATA 'lol-account-manager'
$InstallDir     = [System.IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
if ($InstallDir.Length -eq 2 -and $InstallDir[1] -eq ':') { $InstallDir += '\' }
$Exe            = Join-Path $InstallDir 'lam.exe'
$CompanionFiles = @('phone-access.ps1', 'LICENSE', 'Inter-LICENSE.txt', 'THIRD_PARTY_LICENSES.txt')
$Links          = @(
    (Join-Path $ProgramsDir $LinkName),
    (Join-Path $DesktopDir $LinkName)
)

# 與 lam::port()（lam\src\lib.rs）及 tools\deploy-lam.ps1 同一套規則：
# LAM_PORT 優先，其次 %LOCALAPPDATA%\lol-account-manager\port.txt，預設 41739。
function Get-Port {
    $f = Join-Path $DataDir 'port.txt'
    if ($null -ne $env:LAM_PORT) { $text = $env:LAM_PORT; $from = '環境變數 LAM_PORT' }
    elseif (Test-Path -LiteralPath $f) { $text = [System.IO.File]::ReadAllText($f); $from = $f }
    else { return 41739 }
    $t = $text.Trim()
    $n = 0
    if ($t -notmatch '^[0-9]+$' -or -not [int]::TryParse($t, [ref]$n) -or $n -lt 1 -or $n -gt 65535) {
        throw "$from 的內容「$t」不是埠號，必須是 1–65535 的整數。"
    }
    return $n
}

function Get-LamProcessesByPath([string]$TargetPath) {
    if ([string]::IsNullOrWhiteSpace($TargetPath)) { return @() }
    @(Get-CimInstance Win32_Process -Filter "Name='lam.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -and ($_.ExecutablePath -ieq $TargetPath) })
}

function Stop-LamAtPath([string]$TargetPath, [int]$TimeoutSeconds = 10) {
    $procs = Get-LamProcessesByPath $TargetPath
    if ($procs.Count -eq 0) { return }
    foreach ($p in $procs) {
        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
    }
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while (@(Get-LamProcessesByPath $TargetPath).Count -gt 0) {
        if ((Get-Date) -gt $deadline) {
            throw "無法在 $TimeoutSeconds 秒內停止 $TargetPath，請先關閉它再重試。"
        }
        Start-Sleep -Milliseconds 300
    }
}

function Get-ExistingTaskExePaths {
    $existing = Get-ScheduledTask -TaskName $Task -ErrorAction SilentlyContinue
    if (-not $existing -or -not $existing.Actions) { return @() }
    $paths = @()
    foreach ($a in $existing.Actions) {
        if ($a.Execute) {
            $cleaned = $a.Execute.Trim().Trim('"')
            if ($cleaned) { $paths += $cleaned }
        }
    }
    return $paths
}

function Wait-Healthz([int]$Port, [int]$TimeoutSeconds = 15) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        try {
            $v = Invoke-RestMethod "http://127.0.0.1:$Port/healthz" -TimeoutSec 3
            if ($v -and ($v.app -eq 'lol-account-manager')) {
                return $v
            }
        } catch {}
        Start-Sleep -Milliseconds 500
    }
    return $null
}

# ---------------------------------------------------------------- 解除安裝
if ($Uninstall) {
    if (Get-ScheduledTask -TaskName $Task -ErrorAction SilentlyContinue) {
        Unregister-ScheduledTask -TaskName $Task -Confirm:$false
        Write-Host "已移除排程 $Task"
    }
    foreach ($link in $Links) {
        if (Test-Path -LiteralPath $link) {
            Remove-Item -LiteralPath $link -Force
            Write-Host "已移除捷徑 $link"
        }
    }
    Stop-LamAtPath -TargetPath $Exe
    if (Test-Path -LiteralPath $InstallDir) {
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "已移除安裝資料夾 $InstallDir"
    }
    Write-Host "解除安裝完成。帳號資料仍保留在：$DataDir"
    exit 0
}

# ---------------------------------------------------------------- 安裝／升級
$SourceExe = Join-Path $PSScriptRoot 'lam.exe'
if (-not (Test-Path -LiteralPath $SourceExe)) {
    throw "找不到 $SourceExe。請確認已完整解壓縮 Release ZIP，並從解壓後的資料夾執行此腳本。"
}

# 先驗證埠號設定，避免停掉舊版後才失敗
$Port = Get-Port

# 停止目標安裝路徑及舊排程指向的任何 lam.exe（例如從原始碼 bin\ 遷移過來）
$stopTargets = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
[void]$stopTargets.Add($Exe)
foreach ($taskExe in Get-ExistingTaskExePaths) {
    [void]$stopTargets.Add($taskExe)
}
foreach ($target in $stopTargets) {
    Stop-LamAtPath -TargetPath $target
}

# 建立安裝資料夾並複製程式與隨附檔案
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$srcExeFull = [System.IO.Path]::GetFullPath($SourceExe)
if ($srcExeFull -ine [System.IO.Path]::GetFullPath($Exe)) {
    Copy-Item -LiteralPath $srcExeFull -Destination $Exe -Force
}
$copiedFiles = @('lam.exe')
$selfDest = Join-Path $InstallDir 'install.ps1'
if ($PSCommandPath) {
    $srcSelfFull = [System.IO.Path]::GetFullPath($PSCommandPath)
    if ($srcSelfFull -ine [System.IO.Path]::GetFullPath($selfDest)) {
        Copy-Item -LiteralPath $srcSelfFull -Destination $selfDest -Force
    }
    $copiedFiles += 'install.ps1'
}
foreach ($name in $CompanionFiles) {
    $src = Join-Path $PSScriptRoot $name
    if (Test-Path -LiteralPath $src) {
        $dst = Join-Path $InstallDir $name
        if ([System.IO.Path]::GetFullPath($src) -ine [System.IO.Path]::GetFullPath($dst)) {
            Copy-Item -LiteralPath $src -Destination $dst -Force
        }
        $copiedFiles += $name
    }
}
Write-Host "已安裝檔案至 $InstallDir（$($copiedFiles -join '、')）"

# 註冊／更新排程（與 tools\install-lam.ps1 相同設定；Priority 4 避免登入啟動變慢）
$userId    = "$env:USERDOMAIN\$env:USERNAME"
$action    = New-ScheduledTaskAction -Execute $Exe -Argument 'serve' -WorkingDirectory $InstallDir
$trigger   = New-ScheduledTaskTrigger -AtLogOn -User $userId
$settings  = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -Priority 4
$principal = New-ScheduledTaskPrincipal -UserId $userId -LogonType Interactive -RunLevel Limited
Register-ScheduledTask -TaskName $Task -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force | Out-Null
Write-Host "已建立／更新排程 $Task（登入時啟動助手）"

# 建立開始功能表與桌面捷徑（WScript.Shell 在非繁中語系的 Windows 上對非 ASCII 檔名會變成 ???.lnk，
# 因此先存成暫存 ASCII 檔名，再用 Move-Item 以 Unicode 改名）
$shell = New-Object -ComObject WScript.Shell
foreach ($link in $Links) {
    $linkParent = Split-Path -Parent $link
    if ($linkParent -and -not (Test-Path -LiteralPath $linkParent)) {
        New-Item -ItemType Directory -Force -Path $linkParent | Out-Null
    }
    $tmpLink = Join-Path $linkParent ("lam-shortcut-{0}.lnk" -f [guid]::NewGuid().ToString('N'))
    try {
        $shortcut = $shell.CreateShortcut($tmpLink)
        $shortcut.TargetPath = $Exe
        $shortcut.Arguments = 'open'
        $shortcut.WorkingDirectory = $InstallDir
        $shortcut.Description = '開啟 LoL 帳號管理頁'
        $shortcut.Save()
        Move-Item -LiteralPath $tmpLink -Destination $link -Force
    } finally {
        if (Test-Path -LiteralPath $tmpLink) {
            Remove-Item -LiteralPath $tmpLink -Force -ErrorAction SilentlyContinue
        }
    }
    Write-Host "已建立捷徑 $link"
}

# MultipleInstances=IgnoreNew：若排程剛結束還沒從 Running 回到 Ready，/Run 會被略過，先等一下
$waitTaskDeadline = (Get-Date).AddSeconds(10)
while ($true) {
    $currentTask = Get-ScheduledTask -TaskName $Task -ErrorAction SilentlyContinue
    if (-not $currentTask -or $currentTask.State -ne 'Running' -or (Get-Date) -ge $waitTaskDeadline) {
        break
    }
    Start-Sleep -Milliseconds 300
}

& schtasks.exe /Run /TN $Task | Out-Null

$health = Wait-Healthz -Port $Port -TimeoutSeconds 15
if ($health) {
    $buildInfo = if ($health.build) { "（版本：$($health.build)）" } else { '' }
    Write-Host "助手已成功啟動並回應 http://127.0.0.1:$Port/healthz $buildInfo"
    Write-Host "之後可直接點擊桌面或開始功能表的「開啟帳號管理」捷徑開啟管理頁。"
    Write-Host "下載並解壓縮的安裝資料夾現在可以安全刪除。"
    Write-Host "升級：下載新版 Release 解壓縮後，再執行一次 install.ps1。"
    Write-Host "解除安裝：powershell -NoProfile -ExecutionPolicy Bypass -File `"$InstallDir\install.ps1`" -Uninstall（或從新版解壓資料夾執行 .\install.ps1 -Uninstall）"
    Write-Host "帳號資料儲存在：$DataDir"
    if ($copiedFiles -contains 'phone-access.ps1') {
        Write-Host "選用手機存取腳本已複製到：$InstallDir\phone-access.ps1"
    }
    exit 0
} else {
    Write-Host "警告：已註冊排程與捷徑，但 15 秒內 http://127.0.0.1:$Port/healthz 尚未回應。"
    Write-Host "請檢查記錄檔：$(Join-Path $DataDir 'lam.log')"
    Write-Host "也可以直接點擊桌面或開始功能表的「開啟帳號管理」捷徑手動啟動。"
    exit 1
}
