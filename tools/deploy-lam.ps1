# deploy-lam.ps1 —— 帳號管理助手（lam.exe）的建置、部署、換版、回退。
#
# 慣例：
#   - 跑的永遠是 bin\lam.exe，不是 lam\target\release\ 那份。
#   - 每個部署的版本都對得上一個 commit：lam.exe --version 與 /healthz 的 build 欄位帶 git commit；
#     crate 底下有沒 commit 的改動就拒絕部署（-AllowDirty 只給試跑）。
#   - 換版靠改名：舊版改名成 lam.prev.exe、新版放上去、重啟，確認 /healthz 回新 build，不對就自動換回。
#   - 換版前先停掉助手、把資料夾複製一份到 %LOCALAPPDATA%\lol-account-manager-backup-<時間>：新版第一次開資料庫就會
#     升級格式，舊版打不開升級後的資料庫，所以回退不能只換 exe，要把這份換回 lol-account-manager（-Rollback 會提示）。
#     複本不含金鑰檔（keyring.dpapi）：銷毀憑證＝刪金鑰，
#     複本裡留著金鑰的話，部署之後銷毀的密碼與快速登入在複本裡還解得開。換回複本時，金鑰檔留現在的那份。
#     複製完整才在資料夾旁邊寫 <資料夾名>.complete；-Rollback 只認有這個標記的。複製失敗就重新啟動舊版、不換 exe。
#     新版健康後只留最近 2 份複製完整的，較舊的與沒有標記的自動刪掉（手動取名的不碰）。
#     資料庫格式升級前的那份不另外保留：助手升級前自己會在 backups 裡存一份 snap-*-before-upgrade.db。
#
# 用法：
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\deploy-lam.ps1              # 檢查＋建置＋換版
#   ... -Rollback       換回上一版（lam.prev.exe）並重啟
#   ... -AllowDirty     允許部署沒 commit 的版本（build 會帶 -dirty）
#   ... -SkipTests      跳過 fmt／clippy／測試，只建置換版
#   ... -CheckOnly      只跑部署前的全部檢查（fmt／clippy／Rust／前端／部署回歸），不建置、不換版、不碰正在跑的助手；
#                       沒 commit 的改動也照跑（commit 或開 PR 前用）
#
# 啟動：換版後一定啟動新版（換版前為了複製資料夾已經停掉助手）。有排程 LAM-AtLogon（install-lam.ps1 建的）就交給它，
# 否則用 WMI 起，不繼承任何 handle。

[CmdletBinding()]
param(
    [switch]$Rollback,
    [switch]$AllowDirty,
    [switch]$SkipTests,
    [switch]$CheckOnly
)

$ErrorActionPreference = 'Stop'

$Root  = Split-Path -Parent $PSScriptRoot
$Crate = Join-Path $Root 'lam'
$Built = Join-Path $Crate 'target\release\lam.exe'
$Bin   = Join-Path $Root 'bin'
$Exe   = Join-Path $Bin 'lam.exe'
$Prev  = Join-Path $Bin 'lam.prev.exe'
$New   = Join-Path $Bin 'lam.new.exe'
$Bad   = Join-Path $Bin 'lam.bad.exe'
$Cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
$Data  = Join-Path $env:LOCALAPPDATA 'lol-account-manager'
$Task  = 'LAM-AtLogon'

New-Item -ItemType Directory -Force -Path $Bin, $Data | Out-Null

function Write-Log {
    param([string]$Msg)
    $line = "{0} {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $Msg
    Write-Host $line
    # 記不進 deploy.log（磁碟滿、檔案被鎖）不能丟例外：失敗處理裡也在記 log，丟出去的話舊版就沒被叫回來
    try { Add-Content -Path (Join-Path $Data 'deploy.log') -Value $line -Encoding utf8 -ErrorAction Stop }
    catch { Write-Host "（這行沒記進 deploy.log：$($_.Exception.Message)）" }
}

function Invoke-Step {
    param([string]$Name, [scriptblock]$Body)
    Write-Log "[check] $Name"
    & $Body
    if ($LASTEXITCODE -ne 0) { Write-Log "[check] $Name 失敗（rc=$LASTEXITCODE），不部署"; exit 1 }
}

# exe 自己報的 commit：`lam 0.1.0 (abc1234)` 括號裡那段
function Get-Build([string]$Path) {
    $v = & $Path --version | Out-String
    if ($v -match '\(([^)]+)\)') { return $Matches[1] }
    throw "讀不到 $Path 的版本：$v"
}

# 跟 lam::port()（lam\src\lib.rs）同一套規則，兩邊要一起改：LAM_PORT 優先，其次 port.txt（UTF-8 可帶 BOM，或帶 BOM 的 UTF-16），
# 最後是 41739。有設定卻不是 1–65535 的整數就丟例外：助手那邊也會拒絕啟動，不能讓腳本打錯埠、誤判換版失敗。
function Get-Port {
    $f = Join-Path $Data 'port.txt'
    if ($null -ne $env:LAM_PORT) { $text = $env:LAM_PORT; $from = '環境變數 LAM_PORT' }
    elseif (Test-Path -LiteralPath $f) { $text = [System.IO.File]::ReadAllText($f); $from = $f }   # ReadAllText 會認 UTF-8／UTF-16 的 BOM
    else { return 41739 }
    $t = $text.Trim()
    $n = 0
    if ($t -notmatch '^[0-9]+$' -or -not [int]::TryParse($t, [ref]$n) -or $n -lt 1 -or $n -gt 65535) {
        throw "$from 的內容「$t」不是埠號，要是 1–65535 的整數；先修好再部署（還沒動到執行中的助手）"
    }
    return $n
}

function Get-Running {
    @(Get-CimInstance Win32_Process -Filter "Name='lam.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -and ($_.ExecutablePath -ieq $Exe) })
}

function Wait-Build([string]$Want, [int]$Seconds = 20) {
    $port = Get-Port
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        try {
            $v = Invoke-RestMethod "http://127.0.0.1:$port/healthz" -TimeoutSec 3
            if ($v.build -eq $Want) { return $true }
        } catch {}
        Start-Sleep -Milliseconds 500
    }
    return $false
}

# 停掉 bin\lam.exe 並等它真的結束（資料庫檔案關掉了才能整份複製）
function Stop-Lam {
    foreach ($p in Get-Running) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
    $deadline = (Get-Date).AddSeconds(10)
    while (@(Get-Running).Count -gt 0) {
        if ((Get-Date) -gt $deadline) { throw '10 秒內停不掉 bin\lam.exe，不部署（還沒換 exe）' }
        Start-Sleep -Milliseconds 300
    }
}

# 部署前的複製：複製完整才在資料夾旁邊寫 <資料夾名>.complete，-Rollback 只認有標記的（複製到一半失敗的資料夾可能缺 backups）。
# 標記放在資料夾外面：照回退提示把備份換回 lol-account-manager 時，標記不會跟著進去，之後的複製也不會把舊標記一起帶過去
$CompleteMark = '.complete'

# 最近一次部署前複製、而且複製完整的資料夾（沒有就是 $null）。只認腳本自己取的名字（-backup-yyyyMMdd-HHmmss，同一秒重複時加 -2…），
# 手動建的 lol-account-manager-backup-old 之類不算
function Get-DataBackup {
    Get-ChildItem -LiteralPath (Split-Path -Parent $Data) -Directory -Filter 'lol-account-manager-backup-*' -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^lol-account-manager-backup-\d{8}-\d{6}(-\d+)?$' -and (Test-Path -LiteralPath ($_.FullName + $CompleteMark)) } |
        Sort-Object Name | Select-Object -Last 1
}

# 新版確認健康之後呼叫：部署前的複本只留最近 $Keep 份複製完整的（含這次的），其他腳本取名的（較舊的、沒有完整標記的）連同標記刪掉。
# 回退只退得回 lam.prev.exe 那一版，更舊的複本用不到。手動取名的資料夾不碰；刪不掉就記下來、不讓部署失敗
# 這次剛做的（$Just）一定留，不靠名稱排序（時鐘曾經跑快時，較舊的名字可能排在它後面）；連結（junction）不跟進去刪
function Remove-OldDataBackups([string]$Just, [int]$Keep = 2) {
    $all = @(Get-ChildItem -LiteralPath (Split-Path -Parent $Data) -Directory -Filter 'lol-account-manager-backup-*' -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^lol-account-manager-backup-\d{8}-\d{6}(-\d+)?$' } | Sort-Object Name)
    $kept = @($Just) + @($all | Where-Object { $_.FullName -ne $Just -and (Test-Path -LiteralPath ($_.FullName + $CompleteMark)) } |
        Select-Object -Last ($Keep - 1) | ForEach-Object { $_.FullName })
    foreach ($d in $all) {
        if ($kept -contains $d.FullName) { continue }
        if ($d.Attributes -band [IO.FileAttributes]::ReparsePoint) { Write-Log "[deploy] $($d.Name) 是連結，不刪"; continue }
        if (Get-ChildItem -LiteralPath $d.FullName -Recurse -Force -Attributes ReparsePoint -ErrorAction SilentlyContinue) {
            Write-Log "[deploy] $($d.Name) 裡面有連結，不自動刪（確認後手動刪）"; continue
        }
        try {
            Remove-Item -LiteralPath $d.FullName -Recurse -Force -ErrorAction Stop
            Remove-Item -LiteralPath ($d.FullName + $CompleteMark) -Force -ErrorAction SilentlyContinue
            Write-Log "[deploy] 刪掉較舊的部署前複本 $($d.Name)"
        } catch {
            Write-Log "[deploy] 刪不掉 $($d.FullName)（之後部署會再試）：$($_.Exception.Message)"
        }
    }
}

# 停掉 bin\lam.exe 的指令（回退提示裡照抄就能用）
$StopCommand = "Get-CimInstance Win32_Process -Filter `"Name='lam.exe'`" | Where-Object { `$_.ExecutablePath -ieq '$Exe' } | ForEach-Object { Stop-Process -Id `$_.ProcessId -Force }"

# 金鑰檔：不進部署前的複本（見檔頭）。暫存檔也不帶（寫到一半的金鑰圈）
$KeyFiles = @('keyring.dpapi', 'keyring.dpapi.tmp')
# login-owner.stamp is left out too: a copy swapped back in then starts without it, so the assistant knows its record of
# whose login file sits in the Riot Client may be stale (see App::owner_unknown)
$NotCopied = $KeyFiles + @('login-owner.stamp')

# 換版前複製資料夾（金鑰檔除外）。目的地已存在時另取名字。
# 成功回傳路徑並寫上完整標記；任何一個檔案複製失敗（磁碟滿、被別的程式獨占）都丟例外，留下的不完整資料夾沒有標記
function Copy-DataFolder([string]$From, [string]$To) {
    $dest = $To
    for ($n = 2; Test-Path -LiteralPath $dest; $n++) { $dest = "$To-$n" }
    # 同名的舊標記（資料夾早就被改名換走了）不能算到這次頭上
    Remove-Item -LiteralPath ($dest + $CompleteMark) -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $dest -ErrorAction Stop | Out-Null
    Get-ChildItem -LiteralPath $From -Force | Where-Object { $NotCopied -notcontains $_.Name } | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination $dest -Recurse -ErrorAction Stop
    }
    Set-Content -LiteralPath ($dest + $CompleteMark) -Value (Get-Date -Format 'yyyy-MM-dd HH:mm:ss') -Encoding utf8
    return $dest
}

# 回退之後要做的事：只換回 exe 不夠，新版開過資料庫就可能已經升級成舊版打不開的格式
function Write-RollbackHint {
    $b = Get-DataBackup
    $where = if ($b) { $b.FullName } else { '（找不到複製完整的 lol-account-manager-backup-* 資料夾）' }
    Write-Log '[rollback] 注意：新版開過資料庫就已經升級格式，舊版可能起不來（lam.log 會寫「較新版本」）。這時要把資料夾換回部署前那份：'
    Write-Log "[rollback]   1. 停掉助手（回退剛啟動了舊版，不停的話第 2 步改名會失敗）：$StopCommand"
    Write-Log "[rollback]   2. 把 $Data 改名留著（例如加 -after-deploy）  3. 把 $where 改名成 lol-account-manager"
    Write-Log "[rollback]   4. 金鑰檔留現在的：把改名留著的那份裡的 keyring.dpapi 複製進換回來的 lol-account-manager  5. schtasks /Run /TN $Task"
    Write-Log '[rollback] 換回的是部署前的資料：部署之後新增、修改的帳號與設定都會不見；部署之後銷毀的密碼與快速登入不會回來（金鑰已刪）。舊版起得來就不必換。'
}

function Restart-Lam([string]$Want) {
    foreach ($p in Get-Running) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 500
    $started = $false
    if (Get-ScheduledTask -TaskName $Task -ErrorAction SilentlyContinue) {
        # 排程是 MultipleInstances=IgnoreNew：剛砍掉的那一份在排程裡還算「執行中」時，/Run 會被默默忽略
        # （2026-11-03 實測：砍掉 0.5 秒後 /Run，新版根本沒起來）。等排程回到 Ready 再跑，還是沒起來就改用 WMI。
        $deadline = (Get-Date).AddSeconds(10)
        while ((Get-ScheduledTask -TaskName $Task).State -eq 'Running' -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 300 }
        & schtasks.exe /Run /TN $Task | Out-Null
        $deadline = (Get-Date).AddSeconds(5)
        while (-not $started -and (Get-Date) -lt $deadline) { $started = @(Get-Running).Count -gt 0; if (-not $started) { Start-Sleep -Milliseconds 300 } }
        if (-not $started) { Write-Log "[restart] 排程 $Task 沒把助手叫起來，改用 WMI 啟動" }
    }
    if (-not $started) {
        $si = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ ShowWindow = [uint16]0 }
        $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
            CommandLine = "`"$Exe`" serve"; CurrentDirectory = $Bin; ProcessStartupInformation = $si }
        if ($r.ReturnValue -ne 0) { Write-Log "[restart] 起不來（Win32_Process.Create 回 $($r.ReturnValue)）"; return $false }
    }
    if (Wait-Build $Want) { Write-Log "[restart] 已換成 $Want"; return $true }
    Write-Log "[restart] 20 秒內 /healthz 沒回 build=$Want（看 $Data\lam.log）"
    return $false
}

# 埠號在動任何東西之前就先讀：看不懂就在這裡中止，不會砍了舊版才發現
$null = Get-Port

# -CheckOnly 只檢查：跟跳過檢查、回退一起用沒有意義（前者什麼都沒跑卻報通過，後者會真的換版）
if ($CheckOnly -and ($SkipTests -or $Rollback)) {
    Write-Log '[check] -CheckOnly 不能跟 -SkipTests 或 -Rollback 一起用'
    exit 1
}

# ---------------------------------------------------------------- 回退
if ($Rollback) {
    if (-not (Test-Path $Prev)) { Write-Log '[rollback] 沒有 lam.prev.exe 可以換回去'; exit 1 }
    $wasRunning = @(Get-Running).Count -gt 0
    $want = Get-Build $Prev
    if (Test-Path $Bad) { Remove-Item $Bad -Force }
    if (Test-Path $Exe) { Move-Item $Exe $Bad }
    Move-Item $Prev $Exe
    Write-Log "[rollback] bin\lam.exe 換回 $want（壞的那份留在 lam.bad.exe）"
    # 部署失敗時新版根本沒起來，這裡就看不到在跑的助手；有裝排程（平常就該在跑）就照樣重啟，免得回退完什麼都沒在跑
    $installed = [bool](Get-ScheduledTask -TaskName $Task -ErrorAction SilentlyContinue)
    if (($wasRunning -or $installed) -and -not (Restart-Lam $want)) { Write-RollbackHint; exit 1 }
    Write-RollbackHint
    exit 0
}

# ---------------------------------------------------------------- 檢查＋建置
Push-Location $Crate
try {
    $dirty = & git status --porcelain -- .
    if ($dirty -and -not $AllowDirty -and -not $CheckOnly) {
        Write-Log '[check] lam\ 有沒 commit 的改動，不部署（先 commit；試跑才用 -AllowDirty）'
        exit 1
    }
    if (-not $SkipTests) {
        Invoke-Step 'cargo fmt --check' { & $Cargo fmt --check }
        # 前端沒有建置步驟，只拿 TypeScript 檢查 app.js 的 JSDoc 型別（快，所以排在 cargo 之前）。
        # 版本鎖在 package.json（必須是精確版本）與 package-lock.json；TS 7 的執行檔在平台套件裡，
        # 兩個都在、版本對才跳過 npm ci（第一次要連網）。檢查直接跑 node_modules 裡的 tsc，不會臨時下載、也不會用到全域的
        $tscWant = (Get-Content -Raw -Encoding UTF8 (Join-Path $Crate 'package.json') | ConvertFrom-Json).devDependencies.typescript
        $tscPkg = Join-Path $Crate 'node_modules\typescript\package.json'
        $tscNative = Join-Path $Crate 'node_modules\@typescript\typescript-win32-x64\package.json'
        $tscHave = if ((Test-Path -LiteralPath $tscPkg) -and (Test-Path -LiteralPath $tscNative)) { (Get-Content -Raw -Encoding UTF8 $tscPkg | ConvertFrom-Json).version } else { $null }
        if ($tscHave -ne $tscWant) {
            Invoke-Step "npm ci（typescript $tscWant）" { & npm.cmd ci --no-fund --no-audit --loglevel=error }
        }
        Invoke-Step 'web type check (tsc)' { & (Join-Path $Crate 'node_modules\.bin\tsc.cmd') -p tsconfig.json }
        Invoke-Step 'cargo clippy'      { & $Cargo clippy --locked --release --all-targets --quiet -- -D warnings }
        Invoke-Step 'cargo test'        { & $Cargo test --locked --release --quiet }
        Invoke-Step 'web regression tests' { & node --test tests/web.test.cjs tests/web.adversarial.test.cjs }
        Invoke-Step 'deployment regression tests' {
            & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $Root 'tools\tests\deploy-lam.tests.ps1')
        }
        Invoke-Step 'release install regression tests' {
            & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $Root 'tools\tests\release-install.tests.ps1')
        }
    }
    if ($CheckOnly) {
        Write-Log '[check] 全部通過（-CheckOnly：不建置、不換版）'
        exit 0
    }
    Invoke-Step 'cargo build --release' { & $Cargo build --release --locked --quiet }
} finally {
    Pop-Location
}

# ---------------------------------------------------------------- 換版
$want = Get-Build $Built
if ((Test-Path $Exe) -and ((Get-Build $Exe) -eq $want)) {
    # bin\ 已是新版，仍要確認助手健康；上次重啟可能失敗，或助手已經停止。
    $live = $null
    try { $live = (Invoke-RestMethod "http://127.0.0.1:$(Get-Port)/healthz" -TimeoutSec 3).build } catch {}
    if ($live -ne $want) {
        $state = if ($live) { "跑著的是 $live" } else { '助手沒有回應' }
        Write-Log "[deploy] bin\ 已經是 $want，但$state，重啟"
        if (-not (Restart-Lam $want)) { exit 1 }
    } else { Write-Log "[deploy] bin\ 已經是 $want，不用換" }
    exit 0
}
# 換版前：停掉助手、複製資料夾（含 accounts.db-wal／-shm 與 backups，不含金鑰檔）
$oldBuild = if (Test-Path $Exe) { Get-Build $Exe } else { $null }
Write-Log '[deploy] 停掉助手，準備複製資料夾（不含金鑰檔）'
Stop-Lam
try {
    $Backup = Copy-DataFolder $Data ('{0}-backup-{1}' -f $Data, (Get-Date -Format 'yyyyMMdd-HHmmss'))
} catch {
    # 還沒動 exe：把舊版叫回來就好。沒有完整標記的資料夾 -Rollback 不會用，確認後手動刪掉（可能含部分密文）
    Write-Log "[deploy] 複製資料夾失敗，不部署（還沒換 exe）：$($_.Exception.Message)"
    if ($oldBuild -and -not (Restart-Lam $oldBuild)) { Write-Log "[deploy] 舊版也沒起來，看 $Data\lam.log" }
    Write-Log '[deploy] 複製到一半的 lol-account-manager-backup-* 資料夾沒有完整標記，-Rollback 不會用它；確認後可以刪掉'
    exit 1
}
Write-Log "[deploy] 資料夾（不含金鑰檔）複製到 $Backup"
Copy-Item $Built $New -Force
if (Test-Path $Exe) {
    if (Test-Path $Prev) { Remove-Item $Prev -Force }
    Move-Item $Exe $Prev          # 跑著的 exe 可以改名、不能覆蓋
}
Move-Item $New $Exe
Write-Log "[deploy] bin\lam.exe 換成 $want（上一版留在 lam.prev.exe）"

# 換版前已經停掉助手：不管原本有沒有在跑，一定啟動新版
if (-not (Restart-Lam $want)) {
    Write-Log '[deploy] 新版沒起來，自動回退'
    & powershell -NoProfile -ExecutionPolicy Bypass -File $PSCommandPath -Rollback
    exit 1
}
Remove-OldDataBackups $Backup
Write-Log "[deploy] 完成。部署前的複本只留最近 2 份（這次的是 $Backup，裡面有密文、沒有金鑰檔）"
