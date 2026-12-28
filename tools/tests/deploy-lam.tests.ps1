# Runs the actual deploy CLI against an isolated filesystem and fake external commands.
# No Pester dependency; each case gets a separate PowerShell process.
[CmdletBinding()]
param([ValidateSet('stopped', 'healthy', 'outdated', 'startup-fails', 'prune', 'no-keys')][string]$Case)

$ErrorActionPreference = 'Stop'
if (-not $Case) {
    foreach ($scenario in @('stopped', 'healthy', 'outdated', 'startup-fails', 'prune', 'no-keys')) {
        & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $PSCommandPath -Case $scenario
        if ($LASTEXITCODE -ne 0) { throw "Deployment regression failed: $scenario" }
        Write-Host "PASS: $scenario"
    }
    exit 0
}

$projectRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$fixture = Join-Path $projectRoot ('lam\target\deploy-tests\' + [guid]::NewGuid().ToString('N'))
$fixtureTools = Join-Path $fixture 'tools'
$fixtureCrate = Join-Path $fixture 'lam'
$fixtureBin = Join-Path $fixture 'bin'
$env:LOCALAPPDATA = Join-Path $fixture 'localappdata'
$env:USERPROFILE = Join-Path $fixture 'profile'
$env:LAM_PORT = '41739'
New-Item -ItemType Directory -Force -Path $fixtureTools, $fixtureCrate, $fixtureBin | Out-Null
$fixtureScript = Join-Path $fixtureTools 'deploy-lam.ps1'
[System.IO.File]::WriteAllText(
    $fixtureScript,
    [System.IO.File]::ReadAllText((Join-Path $PSScriptRoot '..\deploy-lam.ps1')),
    [System.Text.UTF8Encoding]::new($true))

# Full-path command functions replace only the cargo/lam executables. The script's
# own Get-Build, Restart-Lam and Wait-Build run unchanged.
$cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
Set-Item -LiteralPath ('Function:\' + $cargo) -Value { $global:LASTEXITCODE = 0 }
foreach ($exe in @((Join-Path $fixtureBin 'lam.exe'), (Join-Path $fixtureCrate 'target\release\lam.exe'))) {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $exe) | Out-Null
    Set-Content -LiteralPath $exe -Value 'synthetic executable placeholder'
    Set-Item -LiteralPath ('Function:\' + $exe) -Value {
        'lam 0.0.0 (synthetic-build)'
        $global:LASTEXITCODE = 0
    }
}
if ($Case -in @('prune', 'no-keys')) {
    # bin\ 是舊版：走完整的換版（停掉、整份複製、換 exe、重啟），之後清掉較舊的部署前複本
    Set-Item -LiteralPath ('Function:\' + (Join-Path $fixtureBin 'lam.exe')) -Value {
        'lam 0.0.0 (synthetic-old-build)'
        $global:LASTEXITCODE = 0
    }
    New-Item -ItemType Directory -Force -Path (Join-Path $env:LOCALAPPDATA 'lol-account-manager') | Out-Null
    # 20990101、20990102：時鐘曾經跑快時留下的名字，排序在這次的複本之後；這次的仍然要留
    foreach ($name in @('20200101-000000', '20200102-000000', '20200103-000000', '20990101-000000', '20990102-000000', 'old')) {
        $dir = Join-Path $env:LOCALAPPDATA "lol-account-manager-backup-$name"
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Set-Content -LiteralPath (Join-Path $dir 'accounts.db') -Value 'synthetic'
        if ($name -ne '20200103-000000') { Set-Content -LiteralPath ($dir + '.complete') -Value 'done' }
    }
}

if ($Case -eq 'no-keys') {
    # 資料夾裡的金鑰檔（合成的內容）：部署前的複本不帶它們，資料庫、WAL 與 backups 照樣複製
    $data = Join-Path $env:LOCALAPPDATA 'lol-account-manager'
    New-Item -ItemType Directory -Force -Path (Join-Path $data 'backups') | Out-Null
    foreach ($f in @('accounts.db', 'accounts.db-wal', 'keyring.dpapi', 'keyring.dpapi.tmp', 'login-owner.stamp')) {
        Set-Content -LiteralPath (Join-Path $data $f) -Value 'synthetic'
    }
    Set-Content -LiteralPath (Join-Path $data 'backups\daily-2026-01-01.db') -Value 'synthetic'
}

$global:DeployTestRunning = $Case -in @('healthy', 'outdated')
$global:DeployTestBuild = if ($Case -eq 'outdated') { 'synthetic-old-build' } else { 'synthetic-build' }
$global:DeployTestStarts = 0
function git { $global:LASTEXITCODE = 0 }
function Start-Sleep {}
function Get-ScheduledTask { return $null }
function Get-CimInstance {
    if ($global:DeployTestRunning) {
        [pscustomobject]@{ ExecutablePath = (Join-Path $fixtureBin 'lam.exe'); ProcessId = 12345 }
    }
}
function Stop-Process { $global:DeployTestRunning = $false }
function New-CimInstance { [pscustomobject]@{} }
function Invoke-CimMethod {
    $global:DeployTestStarts++
    if ($Case -eq 'startup-fails') { return [pscustomobject]@{ ReturnValue = 1 } }
    $global:DeployTestRunning = $true
    $global:DeployTestBuild = 'synthetic-build'
    [pscustomobject]@{ ReturnValue = 0 }
}
function Invoke-RestMethod {
    if (-not $global:DeployTestRunning) { throw 'Synthetic helper is stopped' }
    [pscustomobject]@{ app = 'lol-account-manager'; build = $global:DeployTestBuild }
}

& $fixtureScript -SkipTests -AllowDirty
$expectedExit = if ($Case -eq 'startup-fails') { 1 } else { 0 }
if ($LASTEXITCODE -ne $expectedExit) { throw "Deploy returned $LASTEXITCODE; expected $expectedExit" }
if ($expectedExit -eq 0 -and (-not $global:DeployTestRunning -or $global:DeployTestBuild -ne 'synthetic-build')) {
    throw 'Deploy returned success but the expected helper is not running'
}
if ($Case -eq 'healthy' -and $global:DeployTestStarts -ne 0) { throw 'A healthy same-build helper was restarted' }
if ($Case -eq 'prune') {
    $left = @(Get-ChildItem -LiteralPath $env:LOCALAPPDATA -Filter 'lol-account-manager-backup-*' | ForEach-Object { $_.Name } | Sort-Object)
    $new = @($left | Where-Object { $_ -notmatch '-2020010\d-000000|-2099010\d-000000|-old' })
    # 留下：這次的複本與標記、其他完整的裡排最後的（20990102）與標記、手動取名的（old 與它的標記）。刪掉：0101、0102、20990101、沒有標記的 0103
    $expected = @('lol-account-manager-backup-20990102-000000', 'lol-account-manager-backup-20990102-000000.complete',
        'lol-account-manager-backup-old', 'lol-account-manager-backup-old.complete') + $new
    if ($new.Count -ne 2 -or (Compare-Object ($expected | Sort-Object) $left)) { throw "Unexpected backups left: $($left -join ', ')" }
}
if ($Case -eq 'no-keys') {
    $copy = @(Get-ChildItem -LiteralPath $env:LOCALAPPDATA -Directory -Filter 'lol-account-manager-backup-*' |
        Where-Object { $_.Name -notmatch '-2020010\d-000000|-2099010\d-000000|-old' })
    if ($copy.Count -ne 1) { throw "Expected one new copy: $($copy.Name -join ', ')" }
    $root = $copy[0].FullName
    $have = @(Get-ChildItem -LiteralPath $root -Recurse -File -Force | ForEach-Object { $_.FullName.Substring($root.Length + 1) } | Sort-Object)
    $want = @('accounts.db', 'accounts.db-wal', 'backups\daily-2026-01-01.db', 'deploy.log')
    if (Compare-Object $want $have) { throw "Unexpected files in the deploy copy: $($have -join ', ')" }
    if (-not (Test-Path -LiteralPath ($root + '.complete'))) { throw 'The copy has no complete mark' }
}
exit 0
