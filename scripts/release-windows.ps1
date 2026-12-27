<#
.SYNOPSIS
    Builds and packages AnyMacFS Windows release artifacts (portable ZIP + optional Inno Setup installer).

.DESCRIPTION
    PowerShell 5.1 and PowerShell 7 compatible release script.
    1. Invokes scripts\build-windows.ps1 (unless -SkipBuild is passed).
    2. Packages dist\anymacfs-<version>-windows-x64-portable.zip containing:
       anymacfs.exe, anymacfs-cli.exe, README.md, README.zh-CN.md, LICENSE.
    3. If Inno Setup 6 (iscc.exe) is detected, compiles packaging\windows\anymacfs.iss
       to produce dist\anymacfs-<version>-windows-x64-setup.exe.
    4. Writes a SHA-256 checksum manifest for all produced release files.

.EXAMPLE
    .\scripts\release-windows.ps1
    .\scripts\release-windows.ps1 -Version 0.2.0 -QemuDir "C:\Program Files\qemu"
#>

[CmdletBinding()]
param(
    [string]$Version = '',

    [ValidateSet('release', 'debug')]
    [string]$Profile = 'release',

    [switch]$EmbeddedRuntime = $true,

    [string]$QemuDir = '',

    [string]$AssetsDir = '',

    [string]$OutDir = 'dist\windows-x64',

    [string]$DistDir = 'dist',

    [string]$WinFspMsi = '',

    [switch]$IncludeAllDlls,

    [switch]$SkipBuild,

    [switch]$SkipInstaller,

    [switch]$SkipWinFsp
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Combine-Path {
    param([string[]]$Parts)
    $result = $Parts[0]
    for ($i = 1; $i -lt $Parts.Length; $i++) {
        $result = Join-Path -Path $result -ChildPath $Parts[$i]
    }
    return $result
}

function Resolve-RepoPath {
    param(
        [string]$RepoRoot,
        [string]$PathValue
    )
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return [System.IO.Path]::GetFullPath($PathValue)
    }
    return [System.IO.Path]::GetFullPath((Join-Path -Path $RepoRoot -ChildPath $PathValue))
}

function Get-WorkspaceVersion {
    param([string]$CargoTomlPath)
    $lines = Get-Content -LiteralPath $CargoTomlPath
    foreach ($line in $lines) {
        if ($line -match '^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    throw "Failed to read workspace version from $CargoTomlPath"
}

function Find-IsccPath {
    $cmd = Get-Command -Name 'iscc.exe' -ErrorAction SilentlyContinue
    if ($null -ne $cmd) {
        return $cmd.Source
    }
    $cmdNoExt = Get-Command -Name 'iscc' -ErrorAction SilentlyContinue
    if ($null -ne $cmdNoExt) {
        return $cmdNoExt.Source
    }

    $candidates = @()
    if (-not [string]::IsNullOrWhiteSpace(${env:ProgramFiles(x86)})) {
        $candidates += (Combine-Path @(${env:ProgramFiles(x86)}, 'Inno Setup 6', 'ISCC.exe'))
    }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {
        $candidates += (Combine-Path @($env:ProgramFiles, 'Inno Setup 6', 'ISCC.exe'))
    }
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $candidates += (Combine-Path @($env:LOCALAPPDATA, 'Programs', 'Inno Setup 6', 'ISCC.exe'))
    }

    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }
    return ''
}

function Format-ByteSize {
    param([int64]$Bytes)
    if ($Bytes -ge 1GB) {
        return ('{0:N2} GiB' -f ($Bytes / 1GB))
    }
    if ($Bytes -ge 1MB) {
        return ('{0:N2} MiB' -f ($Bytes / 1MB))
    }
    if ($Bytes -ge 1KB) {
        return ('{0:N2} KiB' -f ($Bytes / 1KB))
    }
    return ('{0} B' -f $Bytes)
}

function Resolve-BundledWinFspMsi {
    param(
        [string]$RepoRoot,
        [string]$TmpDir,
        [string]$ExplicitPath
    )

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $resolved = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $ExplicitPath
        if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
            throw "Specified WinFsp MSI not found: $resolved"
        }
        return $resolved
    }

    $manifestPath = Combine-Path @($RepoRoot, 'packaging', 'windows', 'winfsp-manifest.json')
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        throw "WinFsp manifest not found: $manifestPath"
    }

    $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
    $cacheDir = Join-Path -Path $TmpDir -ChildPath 'winfsp'
    if (-not (Test-Path -LiteralPath $cacheDir -PathType Container)) {
        New-Item -ItemType Directory -Path $cacheDir -Force | Out-Null
    }
    $msiPath = Join-Path -Path $cacheDir -ChildPath $manifest.filename
    $expectedSha = $manifest.sha256.Trim().ToLowerInvariant()

    if (Test-Path -LiteralPath $msiPath -PathType Leaf) {
        $actualSha = (Get-FileHash -LiteralPath $msiPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualSha -eq $expectedSha) {
            Write-Host "[release-windows] Using cached WinFsp MSI: $msiPath (sha256 verified)"
            return $msiPath
        }
        Write-Warning "[release-windows] Cached WinFsp MSI SHA-256 mismatch; re-downloading..."
        Remove-Item -LiteralPath $msiPath -Force
    }

    Write-Host "[release-windows] Downloading WinFsp $($manifest.version) MSI from $($manifest.url)..."
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    }
    catch {
    }
    $tmpDownload = "$msiPath.download"
    if (Test-Path -LiteralPath $tmpDownload) {
        Remove-Item -LiteralPath $tmpDownload -Force
    }
    Invoke-WebRequest -Uri $manifest.url -OutFile $tmpDownload -UseBasicParsing
    $downloadSha = (Get-FileHash -LiteralPath $tmpDownload -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($downloadSha -ne $expectedSha) {
        Remove-Item -LiteralPath $tmpDownload -Force -ErrorAction SilentlyContinue
        throw "WinFsp MSI SHA-256 mismatch! expected=$expectedSha actual=$downloadSha"
    }
    Move-Item -LiteralPath $tmpDownload -Destination $msiPath -Force
    Write-Host "[release-windows] Verified WinFsp MSI: $msiPath"
    return $msiPath
}

$RepoRoot = [System.IO.Path]::GetFullPath((Join-Path -Path $PSScriptRoot -ChildPath '..'))
$OutDirAbs = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $OutDir
$DistDirAbs = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $DistDir
$TmpDir = Join-Path -Path $RepoRoot -ChildPath '.tmp'

# Resolve release version
$rawVersion = $Version
if ([string]::IsNullOrWhiteSpace($rawVersion)) {
    if (-not [string]::IsNullOrWhiteSpace($env:VERSION)) {
        $rawVersion = $env:VERSION
    }
    elseif (-not [string]::IsNullOrWhiteSpace($env:GITHUB_REF_NAME)) {
        $rawVersion = $env:GITHUB_REF_NAME
    }
    else {
        $rawVersion = Get-WorkspaceVersion -CargoTomlPath (Join-Path -Path $RepoRoot -ChildPath 'Cargo.toml')
    }
}
$CleanVersion = $rawVersion.Trim()
if ($CleanVersion.StartsWith('v') -or $CleanVersion.StartsWith('V')) {
    $CleanVersion = $CleanVersion.Substring(1)
}

if (-not (Test-Path -LiteralPath $DistDirAbs -PathType Container)) {
    New-Item -ItemType Directory -Path $DistDirAbs -Force | Out-Null
}
if (-not (Test-Path -LiteralPath $TmpDir -PathType Container)) {
    New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null
}

Write-Host '=== AnyMacFS Windows Release ==='
Write-Host "Version:  $CleanVersion"
Write-Host "OutDir:   $OutDirAbs"
Write-Host "DistDir:  $DistDirAbs"

# Step 1: Build binaries via scripts\build-windows.ps1
if (-not $SkipBuild.IsPresent) {
    $buildScript = Combine-Path @($RepoRoot, 'scripts', 'build-windows.ps1')
    $buildParams = @{
        Profile         = $Profile
        EmbeddedRuntime = $EmbeddedRuntime.IsPresent
        OutDir          = $OutDirAbs
    }
    if (-not [string]::IsNullOrWhiteSpace($QemuDir)) {
        $buildParams['QemuDir'] = $QemuDir
    }
    if (-not [string]::IsNullOrWhiteSpace($AssetsDir)) {
        $buildParams['AssetsDir'] = $AssetsDir
    }
    if ($IncludeAllDlls.IsPresent) {
        $buildParams['IncludeAllDlls'] = $true
    }

    & $buildScript @buildParams
}

$guiExe = Join-Path -Path $OutDirAbs -ChildPath 'anymacfs.exe'
$cliExe = Join-Path -Path $OutDirAbs -ChildPath 'anymacfs-cli.exe'
foreach ($requiredExe in @($guiExe, $cliExe)) {
    if (-not (Test-Path -LiteralPath $requiredExe -PathType Leaf)) {
        throw "Required built binary not found: $requiredExe"
    }
}

# Step 2: Create portable ZIP package
$portableName = "anymacfs-$CleanVersion-windows-x64-portable.zip"
$portableZip = Join-Path -Path $DistDirAbs -ChildPath $portableName
$stageParent = Combine-Path @($TmpDir, 'release-windows')
$stageRoot = Join-Path -Path $stageParent -ChildPath "anymacfs-$CleanVersion-windows-x64"

if (Test-Path -LiteralPath $stageParent) {
    Remove-Item -LiteralPath $stageParent -Recurse -Force
}
New-Item -ItemType Directory -Path $stageRoot -Force | Out-Null

$portableFiles = @(
    $guiExe,
    $cliExe,
    (Join-Path -Path $RepoRoot -ChildPath 'README.md'),
    (Join-Path -Path $RepoRoot -ChildPath 'README.zh-CN.md'),
    (Join-Path -Path $RepoRoot -ChildPath 'LICENSE')
)

foreach ($srcFile in $portableFiles) {
    if (-not (Test-Path -LiteralPath $srcFile -PathType Leaf)) {
        throw "Missing required portable package file: $srcFile"
    }
    Copy-Item -LiteralPath $srcFile -Destination $stageRoot -Force
}

if (Test-Path -LiteralPath $portableZip) {
    Remove-Item -LiteralPath $portableZip -Force
}

Write-Host "[release-windows] Creating portable archive: $portableZip"
Compress-Archive -Path $stageRoot -DestinationPath $portableZip -CompressionLevel Optimal -Force

if (Test-Path -LiteralPath $stageParent) {
    Remove-Item -LiteralPath $stageParent -Recurse -Force
}

$releaseArtifacts = New-Object 'System.Collections.Generic.List[string]'
$releaseArtifacts.Add($portableZip)

# Step 3: Optionally build Inno Setup 6 installer if iscc.exe is available
$issScript = Combine-Path @($RepoRoot, 'packaging', 'windows', 'anymacfs.iss')
$setupName = "anymacfs-$CleanVersion-windows-x64-setup.exe"
$setupExe = Join-Path -Path $DistDirAbs -ChildPath $setupName

if (-not $SkipInstaller.IsPresent) {
    $isccPath = Find-IsccPath
    if (-not [string]::IsNullOrWhiteSpace($isccPath)) {
        if (-not (Test-Path -LiteralPath $issScript -PathType Leaf)) {
            throw "Inno Setup script not found: $issScript"
        }

        $packagingWinDir = Combine-Path @($RepoRoot, 'packaging', 'windows')
        $bundledWinFspPath = ''
        if (-not $SkipWinFsp.IsPresent) {
            $bundledWinFspPath = Resolve-BundledWinFspMsi -RepoRoot $RepoRoot -TmpDir $TmpDir -ExplicitPath $WinFspMsi
        }
        else {
            Write-Host '[release-windows] Skipping bundled WinFsp MSI (-SkipWinFsp).'
        }

        $isccArgs = @(
            "/DMyAppVersion=$CleanVersion",
            "/DSourceDir=$OutDirAbs",
            "/DOutputDir=$DistDirAbs",
            "/DRepoRoot=$RepoRoot",
            "/DPackagingDir=$packagingWinDir"
        )
        if (-not [string]::IsNullOrWhiteSpace($bundledWinFspPath)) {
            $isccArgs += "/DWinFspMsi=$bundledWinFspPath"
        }
        $isccArgs += $issScript

        Write-Host "[release-windows] Compiling Inno Setup installer via $isccPath"
        & $isccPath @isccArgs
        if ($LASTEXITCODE -ne 0) {
            throw "ISCC.exe failed with exit code $LASTEXITCODE"
        }
        if (-not (Test-Path -LiteralPath $setupExe -PathType Leaf)) {
            throw "Expected Inno Setup installer not found after ISCC build: $setupExe"
        }
        $releaseArtifacts.Add($setupExe)
    }
    else {
        Write-Host '[release-windows] Inno Setup (iscc.exe) not found; skipping setup.exe installer build.'
    }
}
else {
    Write-Host '[release-windows] Skipping Inno Setup installer (-SkipInstaller).'
}

# Step 4: Generate SHA-256 manifest
$manifestPath = Join-Path -Path $DistDirAbs -ChildPath "anymacfs-$CleanVersion-windows-x64-SHA256SUMS.txt"
$manifestLines = New-Object 'System.Collections.Generic.List[string]'

Write-Host ''
Write-Host '=== Windows Release Artifacts ==='
foreach ($artifactPath in $releaseArtifacts) {
    $item = Get-Item -LiteralPath $artifactPath
    $hash = (Get-FileHash -LiteralPath $artifactPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $manifestLines.Add("$hash  $($item.Name)")
    Write-Host ("{0,-48} {1,12}  sha256={2}" -f $item.Name, (Format-ByteSize -Bytes $item.Length), $hash)
}

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllLines($manifestPath, $manifestLines.ToArray(), $utf8NoBom)
Write-Host "SHA-256 manifest: $manifestPath"
