# generate-third-party-licenses.ps1
# Generates THIRD_PARTY_LICENSES.txt for the exact third-party Rust crates compiled into the
# Windows x64 release binary (normal + build dependencies, excluding dev-only and disabled optional deps),
# including full license texts and NOTICE files from Cargo's unpacked registry sources.

[CmdletBinding()]
param(
    [string]$ManifestPath,
    [Parameter(Mandatory = $true)]
    [string]$OutputPath,
    [string]$Target = 'x86_64-pc-windows-msvc'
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

# 1. Exact compiled normal + build dependency set for the target platform (excludes dev-only and disabled optional crates).
$treeLines = & $cargoExe tree --manifest-path $manifestFull --locked --edges normal,build --target $Target --prefix none --format '{p}'
if ($LASTEXITCODE -ne 0) {
    throw "cargo tree failed with exit code $LASTEXITCODE"
}

$compiledKeys = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::Ordinal)
foreach ($line in $treeLines) {
    $trimmed = $line.Trim()
    if ($trimmed -match '^(\S+)\s+v(\S+)') {
        $crateName = $Matches[1]
        $crateVer  = $Matches[2]
        if ($crateName -ne 'lam') {
            [void]$compiledKeys.Add("$crateName|$crateVer")
        }
    }
}
if ($compiledKeys.Count -eq 0) {
    throw 'cargo tree returned zero third-party crates.'
}

# 2. Fetch crate metadata (including unpacked manifest_path in Cargo registry) for the target platform.
$rawJson = & $cargoExe metadata --manifest-path $manifestFull --locked --format-version 1 --filter-platform $Target
if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed with exit code $LASTEXITCODE"
}
$jsonText = ($rawJson -join "`n")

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
$thirdParty = @()
$matchedKeys = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::Ordinal)
foreach ($pkg in $packages) {
    $name = [string](Get-Field $pkg 'name')
    $ver  = [string](Get-Field $pkg 'version')
    $key  = "$name|$ver"
    if ($compiledKeys.Contains($key) -and $matchedKeys.Add($key)) {
        $thirdParty += $pkg
    }
}

if ($matchedKeys.Count -ne $compiledKeys.Count) {
    $missing = @($compiledKeys | Where-Object { -not $matchedKeys.Contains($_) })
    throw "Some compiled crates were not found in cargo metadata: $($missing -join ', ')"
}

$sorted = $thirdParty | Sort-Object `
    @{ Expression = { [string](Get-Field $_ 'name') } }, `
    @{ Expression = { [string](Get-Field $_ 'version') } }

# 3. Collect and deduplicate full LICENSE / NOTICE texts from each unpacked crate directory.
$sha256 = [System.Security.Cryptography.SHA256]::Create()
$textByHash = @{}
$textOrder  = New-Object 'System.Collections.Generic.List[string]'
$textIdByHash = @{}
$textSampleByHash = @{}

function Register-LicenseText([string]$Text, [string]$SampleLabel) {
    $normalized = ($Text -replace "`r`n", "`n" -replace "`r", "`n").Trim()
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($normalized)
    $hashBytes = $sha256.ComputeHash($bytes)
    $hashHex = ([System.BitConverter]::ToString($hashBytes) -replace '-', '').ToLowerInvariant()
    if (-not $textByHash.ContainsKey($hashHex)) {
        $id = 'LICENSE-{0:D3}' -f ($textOrder.Count + 1)
        $textByHash[$hashHex] = $normalized
        $textIdByHash[$hashHex] = $id
        $textSampleByHash[$hashHex] = New-Object 'System.Collections.Generic.List[string]'
        $textOrder.Add($hashHex)
    }
    $textSampleByHash[$hashHex].Add($SampleLabel)
    return $textIdByHash[$hashHex]
}

function Get-CrateLicenseFiles([string]$CrateDir, [string]$DeclaredLicenseFile) {
    $files = New-Object 'System.Collections.Generic.List[string]'
    $seen  = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)

    if (-not [string]::IsNullOrWhiteSpace($DeclaredLicenseFile)) {
        $explicit = Join-Path $CrateDir $DeclaredLicenseFile
        if (Test-Path -LiteralPath $explicit -PathType Leaf) {
            $full = [System.IO.Path]::GetFullPath($explicit)
            if ($seen.Add($full)) { $files.Add($full) }
        }
    }

    if (Test-Path -LiteralPath $CrateDir -PathType Container) {
        $candidates = Get-ChildItem -LiteralPath $CrateDir -File -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -match '^(LICENSE|LICENCE|COPYING|UNLICENSE|NOTICE)([._-].*)?$' } |
            Sort-Object Name
        foreach ($c in $candidates) {
            $full = [System.IO.Path]::GetFullPath($c.FullName)
            if ($seen.Add($full)) { $files.Add($full) }
        }
    }
    return @($files)
}

$entries = New-Object 'System.Collections.Generic.List[object]'
$missingLicenseText = New-Object 'System.Collections.Generic.List[string]'

foreach ($pkg in $sorted) {
    $name        = [string](Get-Field $pkg 'name')
    $version     = [string](Get-Field $pkg 'version')
    $license     = Get-Field $pkg 'license'
    $licenseFile = Get-Field $pkg 'license_file'
    $authors     = Get-Field $pkg 'authors'
    $repository  = Get-Field $pkg 'repository'
    $homepage    = Get-Field $pkg 'homepage'
    $manifest    = [string](Get-Field $pkg 'manifest_path')
    $crateDir    = Split-Path -Parent $manifest

    $files = Get-CrateLicenseFiles -CrateDir $crateDir -DeclaredLicenseFile ([string]$licenseFile)
    $refs = New-Object 'System.Collections.Generic.List[string]'
    foreach ($f in $files) {
        $raw = [System.IO.File]::ReadAllText($f, [System.Text.Encoding]::UTF8)
        if (-not [string]::IsNullOrWhiteSpace($raw)) {
            $fname = Split-Path -Leaf $f
            $refId = Register-LicenseText -Text $raw -SampleLabel "$name $version ($fname)"
            $refs.Add("$refId [$fname]")
        }
    }
    if ($refs.Count -eq 0) {
        $missingLicenseText.Add("$name $version ($([string]$license))")
    }

    $entries.Add([pscustomobject]@{
        Name       = $name
        Version    = $version
        License    = if ($license) { [string]$license } elseif ($licenseFile) { "See license file: $licenseFile" } else { '(not specified)' }
        Authors    = if ($authors -and @($authors).Count -gt 0) { (@($authors) | ForEach-Object { [string]$_ }) -join ', ' } else { '' }
        Repository = if ($repository) { [string]$repository } else { '' }
        Homepage   = if ($homepage -and ([string]$homepage -ne [string]$repository)) { [string]$homepage } else { '' }
        Refs       = @($refs)
    })
}

$sha256.Dispose()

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
$lines.Add('Bundled C Library:')
$lines.Add('- SQLite (compiled via rusqlite "bundled" feature / libsqlite3-sys) is in the Public Domain.')
$lines.Add('  https://www.sqlite.org/copyright.html')
$lines.Add('')
$lines.Add('Excluded Assets:')
$lines.Add('- Rank crest icons under lam/web/crests/ are Riot Games assets sourced from')
$lines.Add('  CommunityDragon and are excluded from the MIT License.')
$lines.Add('')
$lines.Add("Compiled Third-Party Rust Crates (target: $Target, normal + build dependencies):")
$lines.Add("Total crates: $($entries.Count)")
$lines.Add("Unique license/notice texts included in Appendix below: $($textOrder.Count)")
$lines.Add('')
$lines.Add('================================================================================')
$lines.Add('PART 1: CRATE INDEX')
$lines.Add('================================================================================')
$lines.Add('')

foreach ($e in $entries) {
    $lines.Add('--------------------------------------------------------------------------------')
    $lines.Add("$($e.Name) $($e.Version)")
    $lines.Add("License: $($e.License)")
    if ($e.Authors)    { $lines.Add("Authors: $($e.Authors)") }
    if ($e.Repository) { $lines.Add("Repository: $($e.Repository)") }
    if ($e.Homepage)   { $lines.Add("Homepage: $($e.Homepage)") }
    if ($e.Refs.Count -gt 0) {
        $lines.Add("Full Text / Notice: $($e.Refs -join ', ')")
    } else {
        $lines.Add("Full Text / Notice: (no license file packaged in crate tarball; see SPDX expression above)")
    }
    $lines.Add('')
}

$lines.Add('================================================================================')
$lines.Add('PART 2: FULL LICENSE TEXTS AND NOTICES (DEDUPLICATED)')
$lines.Add('================================================================================')
$lines.Add('')

foreach ($hashHex in $textOrder) {
    $id = $textIdByHash[$hashHex]
    $usedBy = @($textSampleByHash[$hashHex])
    $lines.Add('================================================================================')
    $lines.Add("[$id] Referenced by $($usedBy.Count) file(s):")
    foreach ($u in $usedBy) {
        $lines.Add("  - $u")
    }
    $lines.Add('--------------------------------------------------------------------------------')
    $lines.Add($textByHash[$hashHex])
    $lines.Add('')
}

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($outputFull, (($lines -join "`n") + "`n"), $utf8NoBom)
Write-Host "Wrote $($entries.Count) compiled third-party crate notices and $($textOrder.Count) full license/notice texts to $outputFull"
if ($missingLicenseText.Count -gt 0) {
    Write-Host "Note: $($missingLicenseText.Count) crate(s) had no license file in their crate tarball: $($missingLicenseText -join ', ')"
}
