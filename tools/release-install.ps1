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
$DataDir        = [System.IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'lol-account-manager')).TrimEnd('\')
$InstallDir     = [System.IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
if ($InstallDir.Length -eq 2 -and $InstallDir[1] -eq ':') { $InstallDir += '\' }
$Exe            = Join-Path $InstallDir 'lam.exe'
$CompanionFiles = @('phone-access.ps1', 'LICENSE', 'Inter-LICENSE.txt', 'THIRD_PARTY_LICENSES.txt')
$ManagedFiles   = @('lam.exe', 'install.ps1') + $CompanionFiles
$Links          = @(
    (Join-Path $ProgramsDir $LinkName),
    (Join-Path $DesktopDir $LinkName)
)

function Assert-SafeInstallDir([string]$DirPath) {
    $norm = [System.IO.Path]::GetFullPath($DirPath).TrimEnd('\')
    $root = [System.IO.Path]::GetPathRoot($norm)
    if ($root -and ($norm -ieq $root.TrimEnd('\'))) {
        throw "拒絕操作不安全的安裝路徑：$DirPath（不可為磁碟根目錄）"
    }
    $forbidden = @(
        $DataDir,
        $env:USERPROFILE,
        $env:LOCALAPPDATA,
        $env:APPDATA,
        $env:TEMP,
        $env:TMP,
        $env:SystemRoot,
        $env:ProgramFiles,
        ${env:ProgramFiles(x86)}
    ) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | ForEach-Object {
        [System.IO.Path]::GetFullPath($_).TrimEnd('\')
    }
    foreach ($bad in $forbidden) {
        if ($norm -ieq $bad) {
            throw "拒絕操作不安全的安裝路徑：$DirPath（不可為系統、使用者或帳號資料目錄）"
        }
    }
    if ($DataDir.StartsWith($norm + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "拒絕操作不安全的安裝路徑：$DirPath（不可為帳號資料夾的上層目錄）"
    }
}

function Get-ExpectedBuild([string]$ExePath) {
    $v = & $ExePath --version | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw "無法執行 $ExePath --version（rc=$LASTEXITCODE）"
    }
    if ($v -match '\(([^)]+)\)') { return $Matches[1] }
    throw "無法從 $ExePath --version 讀取版本號：$($v.Trim())"
}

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

function Wait-Healthz([int]$Port, [string]$ExpectedBuild, [int]$TimeoutSeconds = 15) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    $mismatchBuild = $null
    while ((Get-Date) -lt $deadline) {
        try {
            $v = Invoke-RestMethod "http://127.0.0.1:$Port/healthz" -TimeoutSec 3
            if ($v -and ($v.app -eq 'lol-account-manager')) {
                if ([string]::IsNullOrWhiteSpace($ExpectedBuild) -or ($v.build -eq $ExpectedBuild)) {
                    return [pscustomobject]@{ Ok = $true; Health = $v; MismatchBuild = $null }
                }
                $mismatchBuild = [string]$v.build
            }
        } catch {}
        Start-Sleep -Milliseconds 500
    }
    return [pscustomobject]@{ Ok = $false; Health = $null; MismatchBuild = $mismatchBuild }
}

# ---------------------------------------------------------------- 解除安裝
if ($Uninstall) {
    Assert-SafeInstallDir -DirPath $InstallDir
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
        # 若目前工作目錄就在安裝資料夾內，先切出去以免 Windows 鎖住資料夾句柄導致無法刪除
        $cwd = [System.IO.Path]::GetFullPath((Get-Location).ProviderPath).TrimEnd('\')
        if (($cwd -ieq $InstallDir) -or $cwd.StartsWith($InstallDir + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
            $fallbackDir = if ($env:LOCALAPPDATA -and (Test-Path -LiteralPath $env:LOCALAPPDATA)) { $env:LOCALAPPDATA } else { [System.IO.Path]::GetTempPath() }
            Set-Location -LiteralPath $fallbackDir
        }
        foreach ($name in $ManagedFiles) {
            $item = Join-Path $InstallDir $name
            if (Test-Path -LiteralPath $item) {
                Remove-Item -LiteralPath $item -Force
            }
        }
        $remaining = @(Get-ChildItem -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue)
        if ($remaining.Count -eq 0) {
            try {
                Remove-Item -LiteralPath $InstallDir -Force
                Write-Host "已移除安裝資料夾 $InstallDir"
            } catch {
                Write-Host "已移除程式檔案，但無法刪除空資料夾 $InstallDir（可能被其他視窗占用）：$($_.Exception.Message)"
            }
        } else {
            Write-Host "已移除程式檔案；安裝資料夾 $InstallDir 尚有其他使用者檔案，因此保留該資料夾。"
        }
    }
    if (Test-Path -LiteralPath (Join-Path $DataDir 'remote.json')) {
        Write-Host "提醒：偵測到手機存取設定（remote.json）；若不再使用，請執行 tailscale serve --https=8443 off 並刪除該檔。"
    }
    Write-Host "解除安裝完成。帳號資料仍保留在：$DataDir"
    exit 0
}

# ---------------------------------------------------------------- 安裝／升級
Assert-SafeInstallDir -DirPath $InstallDir

$SourceExe = Join-Path $PSScriptRoot 'lam.exe'
if (-not (Test-Path -LiteralPath $SourceExe)) {
    throw "找不到 $SourceExe。請確認已完整解壓縮 Release ZIP，並從解壓後的資料夾執行此腳本。"
}

# 先驗證埠號設定與新版 exe 版本，避免停掉舊版後才失敗
$Port = Get-Port
$ExpectedBuild = Get-ExpectedBuild -ExePath $SourceExe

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
if ($LASTEXITCODE -ne 0) {
    throw "啟動排程 $Task 失敗（schtasks 結束碼：$LASTEXITCODE）。請檢查 Windows 工作排程器或直接點擊桌面捷徑啟動。"
}

$waitResult = Wait-Healthz -Port $Port -ExpectedBuild $ExpectedBuild -TimeoutSeconds 15
if ($waitResult.Ok) {
    $buildInfo = if ($waitResult.Health.build) { "（版本：$($waitResult.Health.build)）" } else { '' }
    Write-Host "助手已成功啟動並回應 http://127.0.0.1:$Port/healthz $buildInfo"
    Write-Host "之後可直接點擊桌面或開始功能表的「開啟帳號管理」捷徑開啟管理頁。"
    Write-Host "下載並解壓縮的安裝資料夾現在可以安全刪除。"
    Write-Host "升級：下載新版 Release 解壓縮後，再執行一次 install.ps1。"
    Write-Host "解除安裝：powershell -NoProfile -ExecutionPolicy Bypass -File `"$InstallDir\install.ps1`" -Uninstall"
    Write-Host "帳號資料儲存在：$DataDir"
    if ($copiedFiles -contains 'phone-access.ps1') {
        Write-Host "選用手機存取腳本已複製到：$InstallDir\phone-access.ps1"
    }
    exit 0
} else {
    if ($waitResult.MismatchBuild) {
        Write-Host "警告：http://127.0.0.1:$Port/healthz 回應的是另一個版本（$($waitResult.MismatchBuild)），而非剛安裝的版本（$ExpectedBuild）。"
        Write-Host "請檢查是否有從其他資料夾手動啟動的 lam.exe 正在占用埠 $Port，關閉後再重新啟動。"
    } else {
        Write-Host "警告：已註冊排程與捷徑，但 15 秒內 http://127.0.0.1:$Port/healthz 尚未回應預期版本（$ExpectedBuild）。"
    }
    Write-Host "請檢查記錄檔：$(Join-Path $DataDir 'lam.log')"
    Write-Host "也可以直接點擊桌面或開始功能表的「開啟帳號管理」捷徑手動啟動。"
    exit 1
}
