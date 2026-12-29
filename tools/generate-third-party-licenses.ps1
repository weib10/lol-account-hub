# generate-third-party-licenses.ps1
# Generates THIRD_PARTY_LICENSES.txt from `cargo metadata --locked --format-version 1`,
# walking resolved normal and build dependencies of package `lam` (excluding dev-only deps).

[CmdletBinding()]
param(
    [string]$ManifestPath,
    [Parameter(Mandatory = $true)]
    [string]$OutputPath
)

$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($ManifestPath)) {
    $ManifestPath = Join-Path (Split-Path -Parent $PSScriptRoot) 'lam\Cargo.toml'
}

$manifestFull = [System.IO.Path]::GetFullPath($ManifestPath)
if (-not (Test-Path -LiteralPath $manifestFull)) {
    throw "Cargo manifest not found: $manifestFull"
}

$outputFull = [System.IO.Path]::GetFullPath($OutputPath)
$outputDir = Split-Path -Parent $outputFull
if ($outputDir -and -not (Test-Path -LiteralPath $outputDir)) {
    New-Item -ItemType Directory -Force -Path $outputDir | Out-Null
}

$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if ($cargoCmd) {
    $cargoExe = $cargoCmd.Source
} else {
    $cargoFallback = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (Test-Path -LiteralPath $cargoFallback) {
        $cargoExe = $cargoFallback
    } else {
        throw 'cargo executable not found in PATH or %USERPROFILE%\.cargo\bin\cargo.exe'
    }
}

$rawJson = & $cargoExe metadata --locked --format-version 1 --manifest-path $manifestFull
if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed with exit code $LASTEXITCODE"
}
$jsonText = ($rawJson -join "`n")

# Use JavaScriptSerializer with MaxJsonLength lifted on Windows PowerShell 5.1 so large
# dependency graphs cannot hit ConvertFrom-Json's default 2 MB cap.
if ($PSVersionTable.PSVersion.Major -lt 6) {
    Add-Type -AssemblyName System.Web.Extensions
    $serializer = New-Object System.Web.Script.Serialization.JavaScriptSerializer
    $serializer.MaxJsonLength = [int]::MaxValue
    $meta = $serializer.DeserializeObject($jsonText)
    function Get-Field($Obj, [string]$Key) {
        if ($null -eq $Obj) { return $null }
        if ($Obj.ContainsKey($Key)) { return $Obj[$Key] }
        return $null
    }
} else {
    $meta = $jsonText | ConvertFrom-Json
    function Get-Field($Obj, [string]$Key) {
        if ($null -eq $Obj) { return $null }
        $prop = $Obj.PSObject.Properties[$Key]
        if ($prop) { return $prop.Value }
        return $null
    }
}

$packages = Get-Field $meta 'packages'
$resolve = Get-Field $meta 'resolve'
$nodes = Get-Field $resolve 'nodes'

$pkgById = @{}
$rootId = $null
foreach ($pkg in $packages) {
    $id = [string](Get-Field $pkg 'id')
    $pkgById[$id] = $pkg
    if ([string](Get-Field $pkg 'name') -eq 'lam') {
        $rootId = $id
    }
}
if (-not $rootId) {
    $fallbackRoot = Get-Field $resolve 'root'
    if ($fallbackRoot) { $rootId = [string]$fallbackRoot }
}
if (-not $rootId) {
    throw 'Could not locate package "lam" in cargo metadata output.'
}

$nodeById = @{}
foreach ($node in $nodes) {
    $id = [string](Get-Field $node 'id')
    $nodeById[$id] = $node
}

# BFS over normal (kind == null) and build (kind == "build") dependencies; exclude pure "dev" deps.
$visited = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::Ordinal)
$queue = New-Object 'System.Collections.Generic.Queue[string]'
[void]$visited.Add($rootId)
$queue.Enqueue($rootId)

while ($queue.Count -gt 0) {
    $currentId = $queue.Dequeue()
    if (-not $nodeById.ContainsKey($currentId)) { continue }
    $deps = Get-Field $nodeById[$currentId] 'deps'
    if (-not $deps) { continue }
    foreach ($dep in $deps) {
        $depKinds = Get-Field $dep 'dep_kinds'
        $include = $false
        if ($depKinds) {
            foreach ($dk in $depKinds) {
                $kind = Get-Field $dk 'kind'
                if ($null -eq $kind -or [string]$kind -eq 'build') {
                    $include = $true
                    break
                }
            }
        }
        if ($include) {
            $depPkgId = [string](Get-Field $dep 'pkg')
            if ($visited.Add($depPkgId)) {
                $queue.Enqueue($depPkgId)
            }
        }
    }
}

$thirdParty = @()
foreach ($id in $visited) {
    if ($id -eq $rootId) { continue }
    if (-not $pkgById.ContainsKey($id)) { continue }
    $thirdParty += $pkgById[$id]
}

$sorted = $thirdParty | Sort-Object `
    @{ Expression = { [string](Get-Field $_ 'name') } }, `
    @{ Expression = { [string](Get-Field $_ 'version') } }

$lines = New-Object 'System.Collections.Generic.List[string]'
$lines.Add('THIRD-PARTY LICENSES AND NOTICES')
$lines.Add('================================')
$lines.Add('')
$lines.Add('lol-account-hub (package: lam) is licensed under the MIT License.')
$lines.Add('See LICENSE for the full license text.')
$lines.Add('')
$lines.Add('Bundled Font:')
$lines.Add('- Inter font (lam/web/fonts/) is licensed under the SIL Open Font License 1.1.')
$lines.Add('  See Inter-LICENSE.txt for the full license text.')
$lines.Add('')
$lines.Add('Excluded Assets:')
$lines.Add('- Rank crest icons under lam/web/crests/ are Riot Games assets sourced from')
$lines.Add('  CommunityDragon and are excluded from the MIT License.')
$lines.Add('')
$lines.Add('Third-Party Rust Crates (normal and build dependencies from Cargo.lock, excluding dev-only dependencies):')
$lines.Add("Total crates: $($sorted.Count)")
$lines.Add('')

foreach ($pkg in $sorted) {
    $name = [string](Get-Field $pkg 'name')
    $version = [string](Get-Field $pkg 'version')
    $license = Get-Field $pkg 'license'
    $licenseFile = Get-Field $pkg 'license_file'
    $authors = Get-Field $pkg 'authors'
    $repository = Get-Field $pkg 'repository'
    $homepage = Get-Field $pkg 'homepage'

    $licenseStr = if ($license) { [string]$license }
                  elseif ($licenseFile) { "See license file: $licenseFile" }
                  else { '(not specified)' }

    $lines.Add('--------------------------------------------------------------------------------')
    $lines.Add("$name $version")
    $lines.Add("License: $licenseStr")
    if ($authors -and @($authors).Count -gt 0) {
        $lines.Add("Authors: $((@($authors) | ForEach-Object { [string]$_ }) -join ', ')")
    }
    if ($repository) {
        $lines.Add("Repository: $([string]$repository)")
    }
    if ($homepage -and ([string]$homepage -ne [string]$repository)) {
        $lines.Add("Homepage: $([string]$homepage)")
    }
    $lines.Add('')
}

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($outputFull, (($lines -join "`n") + "`n"), $utf8NoBom)
Write-Host "Wrote $($sorted.Count) third-party crate notices to $outputFull"
