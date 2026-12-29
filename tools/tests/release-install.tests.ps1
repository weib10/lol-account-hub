# Runs tools\release-install.ps1 against isolated temp directories and fake task/process/HTTP commands.
# No Pester dependency; each case runs in its own PowerShell process.
[CmdletBinding()]
param([ValidateSet('fresh-install', 'upgrade', 'upgrade-from-other-task', 'uninstall', 'uninstall-from-cwd', 'uninstall-unsafe-dir', 'uninstall-keeps-extra-files', 'wrong-build-running', 'healthz-timeout', 'missing-exe')][string]$Case)

$ErrorActionPreference = 'Stop'
$AllCases = @('fresh-install', 'upgrade', 'upgrade-from-other-task', 'uninstall', 'uninstall-from-cwd', 'uninstall-unsafe-dir', 'uninstall-keeps-extra-files', 'wrong-build-running', 'healthz-timeout', 'missing-exe')
if (-not $Case) {
    foreach ($scenario in $AllCases) {
        & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $PSCommandPath -Case $scenario
        if ($LASTEXITCODE -ne 0) { throw "Release install regression failed: $scenario" }
        Write-Host "PASS: $scenario"
    }
    exit 0
}

$projectRoot  = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$fixtureBase  = Join-Path $projectRoot 'lam\target\release-install-tests'
$fixture      = Join-Path $fixtureBase ([guid]::NewGuid().ToString('N'))
$releaseDir   = Join-Path $fixture 'downloaded-zip'
$installDir   = Join-Path $fixture 'localappdata\lol-account-hub'
$dataDir      = Join-Path $fixture 'localappdata\lol-account-manager'
$otherBinDir  = Join-Path $fixture 'old-source-build\bin'
$programsDir  = Join-Path $fixture 'start-menu\Programs'
$desktopDir   = Join-Path $fixture 'desktop'

$env:LOCALAPPDATA = Join-Path $fixture 'localappdata'
$env:LAM_PORT     = '41749'

New-Item -ItemType Directory -Force -Path $releaseDir, $dataDir, $programsDir, $desktopDir | Out-Null

# Synthetic user data that must always be preserved.
$sentinelFile = Join-Path $dataDir 'accounts.db'
Set-Content -LiteralPath $sentinelFile -Value 'synthetic-account-data' -Encoding utf8

# Verify tools\release-install.ps1 actually has a UTF-8 BOM (required by Windows PowerShell 5.1 for Traditional Chinese text),
# then copy raw bytes so BOM regressions cannot be masked by the test harness.
$sourceInstallScript = Join-Path $PSScriptRoot '..\release-install.ps1'
$bomBytes = [System.IO.File]::ReadAllBytes($sourceInstallScript)
if ($bomBytes.Length -lt 3 -or $bomBytes[0] -ne 0xEF -or $bomBytes[1] -ne 0xBB -or $bomBytes[2] -ne 0xBF) {
    throw "tools\release-install.ps1 must be saved with UTF-8 BOM for Windows PowerShell 5.1"
}
$fixtureInstallScript = Join-Path $releaseDir 'install.ps1'
Copy-Item -LiteralPath $sourceInstallScript -Destination $fixtureInstallScript -Force

$releaseExe = Join-Path $releaseDir 'lam.exe'
if ($Case -ne 'missing-exe') {
    Set-Content -LiteralPath $releaseExe -Value 'new-lam-exe' -Encoding ascii
    Set-Item -LiteralPath ('Function:\' + $releaseExe) -Value {
        'lam 0.1.1 (abc1234)'
        $global:LASTEXITCODE = 0
    }
    Set-Content -LiteralPath (Join-Path $releaseDir 'phone-access.ps1') -Value '# synthetic phone-access' -Encoding ascii
    Set-Content -LiteralPath (Join-Path $releaseDir 'LICENSE') -Value 'MIT' -Encoding ascii
    Set-Content -LiteralPath (Join-Path $releaseDir 'Inter-LICENSE.txt') -Value 'OFL-1.1' -Encoding ascii
    Set-Content -LiteralPath (Join-Path $releaseDir 'THIRD_PARTY_LICENSES.txt') -Value 'third-party' -Encoding ascii
}

$installedExe = Join-Path $installDir 'lam.exe'
$otherExe     = Join-Path $otherBinDir 'lam.exe'
$linkName     = '開啟帳號管理.lnk'
$programsLink = Join-Path $programsDir $linkName
$desktopLink  = Join-Path $desktopDir $linkName

$global:TestTask = $null
$global:TestRegistered = $null
$global:TestUnregistered = 0
$global:TestProcesses = @()
$global:TestStoppedPids = @()
$global:TestTaskRuns = 0
$global:TestTaskState = 'Ready'
$global:TestHealthRunning = $false
$global:TestHealthPolls = 0

if ($Case -eq 'upgrade') {
    New-Item -ItemType Directory -Force -Path $installDir | Out-Null
    Set-Content -LiteralPath $installedExe -Value 'old-lam-exe' -Encoding ascii
    $global:TestTask = [pscustomobject]@{
        TaskName = 'LAM-AtLogon'
        State    = 'Running'
        Actions  = @([pscustomobject]@{ Execute = $installedExe; Arguments = 'serve'; WorkingDirectory = $installDir })
    }
    $global:TestProcesses = @([pscustomobject]@{ ProcessId = 1001; ExecutablePath = $installedExe })
}

if ($Case -eq 'upgrade-from-other-task') {
    New-Item -ItemType Directory -Force -Path $otherBinDir | Out-Null
    Set-Content -LiteralPath $otherExe -Value 'source-build-lam-exe' -Encoding ascii
    $global:TestTask = [pscustomobject]@{
        TaskName = 'LAM-AtLogon'
        State    = 'Ready'
        Actions  = @([pscustomobject]@{ Execute = "`"$otherExe`""; Arguments = 'serve'; WorkingDirectory = $otherBinDir })
    }
    $global:TestProcesses = @([pscustomobject]@{ ProcessId = 2002; ExecutablePath = $otherExe })
}

if ($Case -in @('uninstall', 'uninstall-from-cwd', 'uninstall-keeps-extra-files')) {
    New-Item -ItemType Directory -Force -Path $installDir | Out-Null
    $installedScript = Join-Path $installDir 'install.ps1'
    Copy-Item -LiteralPath $fixtureInstallScript -Destination $installedScript -Force
    Set-Content -LiteralPath $installedExe -Value 'installed-lam-exe' -Encoding ascii
    Set-Content -LiteralPath (Join-Path $installDir 'phone-access.ps1') -Value '# phone' -Encoding ascii
    if ($Case -eq 'uninstall-keeps-extra-files') {
        Set-Content -LiteralPath (Join-Path $installDir 'user-notes.txt') -Value 'keep-me' -Encoding ascii
    }
    Set-Content -LiteralPath $programsLink -Value 'fake-shortcut' -Encoding ascii
    Set-Content -LiteralPath $desktopLink -Value 'fake-shortcut' -Encoding ascii
    $global:TestTask = [pscustomobject]@{
        TaskName = 'LAM-AtLogon'
        State    = 'Running'
        Actions  = @([pscustomobject]@{ Execute = $installedExe; Arguments = 'serve'; WorkingDirectory = $installDir })
    }
    $global:TestProcesses = @(
        [pscustomobject]@{ ProcessId = 3003; ExecutablePath = $installedExe },
        [pscustomobject]@{ ProcessId = 4004; ExecutablePath = $otherExe }
    )
}

function Start-Sleep {
    # Simulate scheduled task transitioning from Running -> Ready quickly on upgrade.
    if ($global:TestTask -and $global:TestTask.State -eq 'Running') {
        $global:TestTask.State = 'Ready'
    }
}
function Get-CimInstance {
    return @($global:TestProcesses)
}
function Stop-Process {
    param([int]$Id, [switch]$Force, $ErrorAction)
    $global:TestStoppedPids += $Id
    $global:TestProcesses = @($global:TestProcesses | Where-Object { $_.ProcessId -ne $Id })
}
function Get-ScheduledTask {
    param([string]$TaskName, $ErrorAction)
    if ($global:TestTask -and $global:TestTask.TaskName -eq $TaskName) { return $global:TestTask }
    return $null
}
function Unregister-ScheduledTask {
    param([string]$TaskName, [switch]$Confirm)
    $global:TestUnregistered++
    $global:TestTask = $null
}
function New-ScheduledTaskAction {
    param([string]$Execute, [string]$Argument, [string]$WorkingDirectory)
    [pscustomobject]@{ Execute = $Execute; Arguments = $Argument; WorkingDirectory = $WorkingDirectory }
}
function New-ScheduledTaskTrigger {
    param([switch]$AtLogOn, [string]$User)
    [pscustomobject]@{ AtLogOn = [bool]$AtLogOn; User = $User }
}
function New-ScheduledTaskSettingsSet {
    param(
        [switch]$AllowStartIfOnBatteries,
        [switch]$DontStopIfGoingOnBatteries,
        [TimeSpan]$ExecutionTimeLimit,
        [string]$MultipleInstances,
        [int]$Priority
    )
    [pscustomobject]@{
        AllowStartIfOnBatteries    = [bool]$AllowStartIfOnBatteries
        DontStopIfGoingOnBatteries = [bool]$DontStopIfGoingOnBatteries
        ExecutionTimeLimit         = $ExecutionTimeLimit
        MultipleInstances          = $MultipleInstances
        Priority                   = $Priority
    }
}
function New-ScheduledTaskPrincipal {
    param([string]$UserId, [string]$LogonType, [string]$RunLevel)
    [pscustomobject]@{ UserId = $UserId; LogonType = $LogonType; RunLevel = $RunLevel }
}
function Register-ScheduledTask {
    param([string]$TaskName, $Action, $Trigger, $Settings, $Principal, [switch]$Force)
    $global:TestRegistered = [pscustomobject]@{
        TaskName  = $TaskName
        Action    = $Action
        Trigger   = $Trigger
        Settings  = $Settings
        Principal = $Principal
        Force     = [bool]$Force
    }
    $global:TestTask = [pscustomobject]@{
        TaskName = $TaskName
        State    = 'Ready'
        Actions  = @($Action)
    }
    return $global:TestTask
}
function schtasks.exe {
    $global:TestTaskRuns++
    if ($Case -ne 'healthz-timeout') {
        $global:TestHealthRunning = $true
    }
    $global:LASTEXITCODE = 0
}
function Invoke-RestMethod {
    param([string]$Uri, [int]$TimeoutSec)
    $global:TestHealthPolls++
    if ($Uri -ne 'http://127.0.0.1:41749/healthz') { throw "Unexpected healthz URI: $Uri" }
    if (-not $global:TestHealthRunning) { throw 'Synthetic helper is not responding' }
    $build = if ($Case -eq 'wrong-build-running') { 'old9999' } else { 'abc1234' }
    [pscustomobject]@{ app = 'lol-account-manager'; build = $build }
}

try {
    if ($Case -eq 'missing-exe') {
        $threw = $false
        try {
            & $fixtureInstallScript -InstallDir $installDir -ProgramsDir $programsDir -DesktopDir $desktopDir
        } catch {
            $threw = $true
        }
        if (-not $threw) { throw 'Expected missing lam.exe to throw an error' }
        exit 0
    }

    if ($Case -eq 'uninstall-unsafe-dir') {
        foreach ($badDir in @($env:LOCALAPPDATA, $dataDir)) {
            $threw = $false
            try {
                & $fixtureInstallScript -Uninstall -InstallDir $badDir -ProgramsDir $programsDir -DesktopDir $desktopDir
            } catch {
                $threw = $true
            }
            if (-not $threw) { throw "Expected unsafe InstallDir '$badDir' to be rejected" }
        }
        if (-not (Test-Path -LiteralPath $sentinelFile)) { throw 'Sentinel account data missing after unsafe dir guard test' }
        exit 0
    }

    if ($Case -in @('uninstall', 'uninstall-from-cwd', 'uninstall-keeps-extra-files')) {
        $prevLoc = Get-Location
        try {
            if ($Case -eq 'uninstall-from-cwd') {
                Set-Location -LiteralPath $installDir
                & '.\install.ps1' -Uninstall -InstallDir $installDir -ProgramsDir $programsDir -DesktopDir $desktopDir
            } else {
                & (Join-Path $installDir 'install.ps1') -Uninstall -InstallDir $installDir -ProgramsDir $programsDir -DesktopDir $desktopDir
            }
            if ($LASTEXITCODE -ne 0) { throw "Uninstall exited with $LASTEXITCODE" }
        } finally {
            Set-Location -LiteralPath $prevLoc.ProviderPath
        }
        if ($global:TestUnregistered -ne 1) { throw 'Expected LAM-AtLogon to be unregistered once' }
        if (Test-Path -LiteralPath $programsLink) { throw 'Start Menu shortcut was not removed' }
        if (Test-Path -LiteralPath $desktopLink) { throw 'Desktop shortcut was not removed' }
        if ($global:TestStoppedPids -notcontains 3003) { throw 'Expected running installed lam.exe (3003) to be stopped' }
        if ($global:TestStoppedPids -contains 4004) { throw 'Uninstall must not stop lam.exe outside InstallDir (4004)' }
        if (Test-Path -LiteralPath $installedExe) { throw 'Installed lam.exe was not removed' }
        if ($Case -eq 'uninstall-keeps-extra-files') {
            if (-not (Test-Path -LiteralPath (Join-Path $installDir 'user-notes.txt'))) { throw 'Uninstall deleted non-managed user file!' }
        } else {
            if (Test-Path -LiteralPath $installDir) { throw 'InstallDir was not removed' }
        }
        if (-not (Test-Path -LiteralPath $sentinelFile)) { throw 'User account data was deleted during uninstall!' }
        exit 0
    }

    if ($Case -in @('healthz-timeout', 'wrong-build-running')) {
        & $fixtureInstallScript -InstallDir $installDir -ProgramsDir $programsDir -DesktopDir $desktopDir
        if ($LASTEXITCODE -ne 1) { throw "Expected exit code 1 on $Case, got $LASTEXITCODE" }
        if ($global:TestTaskRuns -ne 1) { throw 'Expected scheduled task to be launched once' }
        if ($global:TestHealthPolls -lt 1) { throw 'Expected at least one healthz poll' }
        if (-not (Test-Path -LiteralPath $sentinelFile)) { throw 'User account data missing' }
        exit 0
    }

    # fresh-install, upgrade, upgrade-from-other-task
    & $fixtureInstallScript -InstallDir $installDir -ProgramsDir $programsDir -DesktopDir $desktopDir
    if ($LASTEXITCODE -ne 0) { throw "Install exited with $LASTEXITCODE" }

    foreach ($f in @('lam.exe', 'install.ps1', 'phone-access.ps1', 'LICENSE', 'Inter-LICENSE.txt', 'THIRD_PARTY_LICENSES.txt')) {
        if (-not (Test-Path -LiteralPath (Join-Path $installDir $f))) { throw "Missing installed file: $f" }
    }
    if ((Get-Content -LiteralPath $installedExe -Raw).Trim() -ne 'new-lam-exe') {
        throw 'Installed lam.exe does not match new release binary'
    }

    if (-not $global:TestRegistered) { throw 'Scheduled task was not registered' }
    if ($global:TestRegistered.Action.Execute -ine $installedExe) { throw 'Task Execute path mismatch' }
    if ($global:TestRegistered.Action.Arguments -ne 'serve') { throw 'Task Arguments mismatch' }
    if ($global:TestRegistered.Action.WorkingDirectory -ine $installDir) { throw 'Task WorkingDirectory mismatch' }
    if ($global:TestRegistered.Settings.Priority -ne 4) { throw 'Expected task Priority 4' }
    if (-not $global:TestRegistered.Settings.AllowStartIfOnBatteries) { throw 'Expected AllowStartIfOnBatteries' }
    if (-not $global:TestRegistered.Settings.DontStopIfGoingOnBatteries) { throw 'Expected DontStopIfGoingOnBatteries' }
    if ($global:TestRegistered.Settings.ExecutionTimeLimit -ne [TimeSpan]::Zero) { throw 'Expected zero ExecutionTimeLimit' }
    if ($global:TestRegistered.Settings.MultipleInstances -ne 'IgnoreNew') { throw 'Expected MultipleInstances=IgnoreNew' }
    if ($global:TestRegistered.Principal.LogonType -ne 'Interactive') { throw 'Expected Interactive LogonType' }
    if ($global:TestRegistered.Principal.RunLevel -ne 'Limited') { throw 'Expected Limited RunLevel' }

    if ($global:TestTaskRuns -ne 1) { throw "Expected scheduled task run count 1, got $global:TestTaskRuns" }
    if ($global:TestHealthPolls -lt 1) { throw 'Expected healthz poll after starting task' }

    # Verify real .lnk shortcuts point to installed lam.exe open.
    # Copy to an ASCII temp filename before reading with WScript.Shell so this test works on non-CJK Windows locales (e.g. en-US CI runners).
    $shell = New-Object -ComObject WScript.Shell
    foreach ($linkPath in @($programsLink, $desktopLink)) {
        if (-not (Test-Path -LiteralPath $linkPath)) { throw "Shortcut missing: $linkPath" }
        $tmpReadLink = Join-Path $fixture ("verify-{0}.lnk" -f [guid]::NewGuid().ToString('N'))
        Copy-Item -LiteralPath $linkPath -Destination $tmpReadLink -Force
        try {
            $sc = $shell.CreateShortcut($tmpReadLink)
            if ($sc.TargetPath -ine $installedExe) { throw "Shortcut TargetPath mismatch on $linkPath" }
            if ($sc.Arguments -ne 'open') { throw "Shortcut Arguments mismatch on $linkPath" }
            if ($sc.WorkingDirectory -ine $installDir) { throw "Shortcut WorkingDirectory mismatch on $linkPath" }
        } finally {
            Remove-Item -LiteralPath $tmpReadLink -Force -ErrorAction SilentlyContinue
        }
    }

    if ($Case -eq 'upgrade' -and ($global:TestStoppedPids -notcontains 1001)) {
        throw 'Expected running old lam.exe (1001) to be stopped on upgrade'
    }
    if ($Case -eq 'upgrade-from-other-task' -and ($global:TestStoppedPids -notcontains 2002)) {
        throw 'Expected old scheduled task lam.exe (2002) to be stopped before replacing task'
    }
    if (-not (Test-Path -LiteralPath $sentinelFile)) {
        throw 'User account data was unexpectedly removed'
    }
    exit 0
} finally {
    if (Test-Path -LiteralPath $fixture) {
        Remove-Item -LiteralPath $fixture -Recurse -Force -ErrorAction SilentlyContinue
    }
}
