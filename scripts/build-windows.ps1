<#
.SYNOPSIS
    One-click Windows build script for AnyMacFS (CLI + native Win32 GUI).

.DESCRIPTION
    PowerShell 5.1 and PowerShell 7 compatible build driver.
    Optionally packs the embedded Windows QEMU runtime bundle (.amfs.zst),
    sets ANYMACFS_RUNTIME_BUNDLE and ANYMACFS_WEB_DIST, builds anymacfs-cli.exe
    and anymacfs.exe, copies outputs to -OutDir, and reports sizes and SHA-256 hashes.

.EXAMPLE
    .\scripts\build-windows.ps1
    .\scripts\build-windows.ps1 -Profile debug -EmbeddedRuntime:$false
    .\scripts\build-windows.ps1 -QemuDir "D:\Tools\qemu" -AssetsDir ".tmp\win-assets"
#>

[CmdletBinding()]
param(
    [ValidateSet('release', 'debug')]
    [string]$Profile = 'release',

    [switch]$EmbeddedRuntime = $true,

    [string]$QemuDir = '',

    [string]$AssetsDir = '',

    [string]$OutDir = 'dist\windows-x64',

    [switch]$IncludeAllDlls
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

function Find-FirstExistingDir {
    param([string[]]$Candidates)
    foreach ($dir in $Candidates) {
        if (-not [string]::IsNullOrWhiteSpace($dir) -and (Test-Path -LiteralPath $dir -PathType Container)) {
            return (Resolve-Path -LiteralPath $dir).Path
        }
    }
    return ''
}

function Find-FirstExistingFile {
    param([string[]]$Candidates)
    foreach ($file in $Candidates) {
        if (-not [string]::IsNullOrWhiteSpace($file) -and (Test-Path -LiteralPath $file -PathType Leaf)) {
            return (Resolve-Path -LiteralPath $file).Path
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

function Get-LatestWriteTimeUtc {
    param([string[]]$Paths)
    $latest = [DateTime]::MinValue
    foreach ($p in $Paths) {
        if ([string]::IsNullOrWhiteSpace($p) -or -not (Test-Path -LiteralPath $p)) {
            continue
        }
        if (Test-Path -LiteralPath $p -PathType Leaf) {
            $t = (Get-Item -LiteralPath $p).LastWriteTimeUtc
            if ($t -gt $latest) { $latest = $t }
        }
        elseif (Test-Path -LiteralPath $p -PathType Container) {
            $files = @(Get-ChildItem -LiteralPath $p -File -Recurse -ErrorAction SilentlyContinue)
            foreach ($f in $files) {
                if ($f.LastWriteTimeUtc -gt $latest) {
                    $latest = $f.LastWriteTimeUtc
                }
            }
        }
    }
    return $latest
}

function Invoke-PythonPacker {
    param(
        [string]$PackScript,
        [string[]]$ScriptArgs
    )
    $uvCmd = Get-Command -Name 'uv' -ErrorAction SilentlyContinue
    if ($null -ne $uvCmd) {
        Write-Host "[build-windows] Running packer via uv: $($uvCmd.Source)"
        & $uvCmd.Source 'run' '--no-project' 'python' $PackScript @ScriptArgs
        if ($LASTEXITCODE -ne 0) {
            throw "pack-windows-bundle.py failed via uv with exit code $LASTEXITCODE"
        }
        return
    }

    $pyCmd = Get-Command -Name 'py' -ErrorAction SilentlyContinue
    if ($null -ne $pyCmd) {
        Write-Host "[build-windows] Running packer via py -3: $($pyCmd.Source)"
        & $pyCmd.Source '-3' $PackScript @ScriptArgs
        if ($LASTEXITCODE -ne 0) {
            throw "pack-windows-bundle.py failed via py -3 with exit code $LASTEXITCODE"
        }
        return
    }

    foreach ($name in @('python', 'python3')) {
        $cmd = Get-Command -Name $name -ErrorAction SilentlyContinue
        if ($null -ne $cmd) {
            Write-Host "[build-windows] Running packer via ${name}: $($cmd.Source)"
            & $cmd.Source $PackScript @ScriptArgs
            if ($LASTEXITCODE -ne 0) {
                throw "pack-windows-bundle.py failed via $name with exit code $LASTEXITCODE"
            }
            return
        }
    }

    throw 'No Python 3 interpreter found (checked uv, py, python, python3).'
}

function Invoke-CargoBuild {
    param(
        [string]$WorkingDirectory,
        [string[]]$CargoArgs
    )
    $cargoCmd = Get-Command -Name 'cargo' -ErrorAction SilentlyContinue
    if ($null -eq $cargoCmd) {
        throw 'cargo not found in PATH. Install Rust toolchain from https://rustup.rs/.'
    }

    Write-Host ("[build-windows] Running: cargo " + ($CargoArgs -join ' '))
    Push-Location -LiteralPath $WorkingDirectory
    try {
        & $cargoCmd.Source @CargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    }
    finally {
        Pop-Location
    }
}

$RepoRoot = [System.IO.Path]::GetFullPath((Join-Path -Path $PSScriptRoot -ChildPath '..'))
$OutDirAbs = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $OutDir
$TmpDir = Join-Path -Path $RepoRoot -ChildPath '.tmp'
$DefaultBundlePath = Join-Path -Path $TmpDir -ChildPath 'runtime-bundle-windows.amfs.zst'

if (-not (Test-Path -LiteralPath $OutDirAbs -PathType Container)) {
    New-Item -ItemType Directory -Path $OutDirAbs -Force | Out-Null
}
if (-not (Test-Path -LiteralPath $TmpDir -PathType Container)) {
    New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null
}

# Resolve QemuDir (prefer locally built trimmed QEMU under .tmp\qemu-windows)
$TrimmedQemuDefault = Combine-Path @($RepoRoot, '.tmp', 'qemu-windows')
if ([string]::IsNullOrWhiteSpace($QemuDir)) {
    if (Test-Path -LiteralPath (Join-Path -Path $TrimmedQemuDefault -ChildPath 'qemu-system-x86_64.exe') -PathType Leaf) {
        $QemuDir = $TrimmedQemuDefault
    }
    else {
        $QemuDir = 'C:\Program Files\qemu'
    }
}
else {
    $QemuDir = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $QemuDir
}

# Resolve AssetsDir (auto-detect assets or .tmp\win-assets)
$WinAssetsDefault = Combine-Path @($RepoRoot, '.tmp', 'win-assets')
$RepoAssetsDefault = Join-Path -Path $RepoRoot -ChildPath 'assets'

if ([string]::IsNullOrWhiteSpace($AssetsDir)) {
    if (Test-Path -LiteralPath $WinAssetsDefault -PathType Container) {
        $AssetsDirAbs = $WinAssetsDefault
    }
    else {
        $AssetsDirAbs = $RepoAssetsDefault
    }
}
else {
    $AssetsDirAbs = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $AssetsDir
}

Write-Host '=== AnyMacFS Windows Build ==='
Write-Host "RepoRoot:        $RepoRoot"
Write-Host "Profile:         $Profile"
Write-Host "EmbeddedRuntime: $($EmbeddedRuntime.IsPresent)"
Write-Host "QemuDir:         $QemuDir"
Write-Host "AssetsDir:       $AssetsDirAbs"
Write-Host "OutDir:          $OutDirAbs"

# Step 1: Prepare embedded runtime bundle when enabled
if ($EmbeddedRuntime.IsPresent) {
    $existingBundle = $env:ANYMACFS_RUNTIME_BUNDLE
    if ([string]::IsNullOrWhiteSpace($existingBundle) -or -not (Test-Path -LiteralPath $existingBundle -PathType Leaf)) {
        $packScript = Combine-Path @($RepoRoot, 'scripts', 'pack-windows-bundle.py')
        if (-not (Test-Path -LiteralPath $packScript -PathType Leaf)) {
            throw "Missing runtime packer script: $packScript"
        }

        $ovmfDir = Find-FirstExistingDir @(
            (Join-Path -Path $AssetsDirAbs -ChildPath 'ovmf'),
            (Join-Path -Path $WinAssetsDefault -ChildPath 'ovmf'),
            (Join-Path -Path $RepoAssetsDefault -ChildPath 'ovmf')
        )

        $opencoreDir = Find-FirstExistingDir @(
            (Join-Path -Path $AssetsDirAbs -ChildPath 'opencore'),
            (Join-Path -Path $WinAssetsDefault -ChildPath 'opencore'),
            (Join-Path -Path $RepoAssetsDefault -ChildPath 'opencore')
        )
        if ([string]::IsNullOrWhiteSpace($opencoreDir) -or -not (Test-Path -LiteralPath (Combine-Path @($opencoreDir, 'EFI', 'OC', 'OpenCore.efi')) -PathType Leaf)) {
            throw ("OpenCore EFI directory with EFI\OC\OpenCore.efi not found under '$AssetsDirAbs\opencore', " +
                   "'$WinAssetsDefault\opencore', or '$RepoAssetsDefault\opencore'. " +
                   "Provide -AssetsDir or set ANYMACFS_RUNTIME_BUNDLE.")
        }

        $agentBin = Find-FirstExistingFile @(
            (Combine-Path @($AssetsDirAbs, 'guest', 'anymacfs-agent')),
            (Join-Path -Path $AssetsDirAbs -ChildPath 'anymacfs-agent'),
            (Combine-Path @($WinAssetsDefault, 'guest', 'anymacfs-agent')),
            (Combine-Path @($RepoAssetsDefault, 'guest', 'anymacfs-agent')),
            (Combine-Path @($RepoRoot, 'target', 'x86_64-apple-darwin', 'release', 'anymacfs-agent'))
        )
        if ([string]::IsNullOrWhiteSpace($agentBin)) {
            throw ("anymacfs-agent Mach-O binary not found under '$AssetsDirAbs\guest\anymacfs-agent' or fallback paths. " +
                   "Provide -AssetsDir or set ANYMACFS_RUNTIME_BUNDLE.")
        }

        $agentSrcLatest = Get-LatestWriteTimeUtc @(
            (Combine-Path @($RepoRoot, 'crates', 'anymacfs-agent', 'src')),
            (Combine-Path @($RepoRoot, 'crates', 'anymacfs-agent', 'Cargo.toml'))
        )
        $agentBinTime = (Get-Item -LiteralPath $agentBin).LastWriteTimeUtc
        if ($agentSrcLatest -gt $agentBinTime) {
            Write-Warning ("STALE AGENT BINARY: '$agentBin' (UTC $($agentBinTime.ToString('u'))) is older than " +
                           "crates\anymacfs-agent\src (UTC $($agentSrcLatest.ToString('u'))). " +
                           "Rebuild anymacfs-agent for x86_64-apple-darwin before shipping a release build!")
        }

        $launchSh = Find-FirstExistingFile @(
            (Combine-Path @($AssetsDirAbs, 'guest', 'launch.sh')),
            (Combine-Path @($RepoAssetsDefault, 'guest', 'launch.sh'))
        )
        if ([string]::IsNullOrWhiteSpace($launchSh)) {
            throw "guest launch.sh not found at '$RepoAssetsDefault\guest\launch.sh'."
        }

        $packArgs = @(
            '--qemu-dir', $QemuDir,
            '--opencore-dir', $opencoreDir,
            '--agent-bin', $agentBin,
            '--launch-sh', $launchSh,
            '--output', $DefaultBundlePath
        )
        if (-not [string]::IsNullOrWhiteSpace($ovmfDir)) {
            $packArgs += @('--ovmf-dir', $ovmfDir)
        }
        if ($IncludeAllDlls.IsPresent) {
            $packArgs += '--include-all-dlls'
        }

        Write-Host "[build-windows] Packing Windows runtime bundle -> $DefaultBundlePath"
        Invoke-PythonPacker -PackScript $packScript -ScriptArgs $packArgs
        $env:ANYMACFS_RUNTIME_BUNDLE = $DefaultBundlePath
    }
    else {
        $env:ANYMACFS_RUNTIME_BUNDLE = [System.IO.Path]::GetFullPath($existingBundle)
        Write-Host "[build-windows] Reusing ANYMACFS_RUNTIME_BUNDLE=$($env:ANYMACFS_RUNTIME_BUNDLE)"
        $bundleTime = (Get-Item -LiteralPath $env:ANYMACFS_RUNTIME_BUNDLE).LastWriteTimeUtc
        $agentSrcLatest = Get-LatestWriteTimeUtc @(
            (Combine-Path @($RepoRoot, 'crates', 'anymacfs-agent', 'src')),
            (Combine-Path @($RepoRoot, 'crates', 'anymacfs-agent', 'Cargo.toml'))
        )
        if ($agentSrcLatest -gt $bundleTime) {
            Write-Warning ("STALE RUNTIME BUNDLE: Reused bundle '$($env:ANYMACFS_RUNTIME_BUNDLE)' " +
                           "(UTC $($bundleTime.ToString('u'))) is older than crates\anymacfs-agent\src " +
                           "(UTC $($agentSrcLatest.ToString('u'))). Rebuild x86_64-apple-darwin anymacfs-agent " +
                           "and remove the cached bundle to avoid shipping a stale guest agent!")
        }
    }

    if (-not (Test-Path -LiteralPath $env:ANYMACFS_RUNTIME_BUNDLE -PathType Leaf)) {
        throw "ANYMACFS_RUNTIME_BUNDLE does not exist: $($env:ANYMACFS_RUNTIME_BUNDLE)"
    }
    $bundleInfo = Get-Item -LiteralPath $env:ANYMACFS_RUNTIME_BUNDLE
    if ($bundleInfo.Length -le 0) {
        throw "ANYMACFS_RUNTIME_BUNDLE is empty: $($env:ANYMACFS_RUNTIME_BUNDLE)"
    }
}
else {
    Write-Host '[build-windows] EmbeddedRuntime disabled; building without embedded-runtime feature.'
}

# Step 2: Set ANYMACFS_WEB_DIST
$webDistAbs = Combine-Path @($RepoRoot, 'ui', 'dist-web')
if ([string]::IsNullOrWhiteSpace($env:ANYMACFS_WEB_DIST)) {
    $env:ANYMACFS_WEB_DIST = $webDistAbs
}
Write-Host "[build-windows] ANYMACFS_WEB_DIST=$($env:ANYMACFS_WEB_DIST)"
$webIndexPath = Join-Path -Path $env:ANYMACFS_WEB_DIST -ChildPath 'index.html'
if (-not (Test-Path -LiteralPath $webIndexPath -PathType Leaf)) {
    Write-Warning ("WebUI dist index.html not found at '$($env:ANYMACFS_WEB_DIST)'. " +
                   "Embedded WebUI will be empty; run './scripts/build-ui.sh --web-only' to build ui/dist-web before packaging.")
}
else {
    $webIndexTime = (Get-Item -LiteralPath $webIndexPath).LastWriteTimeUtc
    $uiSrcLatest = Get-LatestWriteTimeUtc @(
        (Combine-Path @($RepoRoot, 'ui', 'src')),
        (Combine-Path @($RepoRoot, 'ui', 'Cargo.toml'))
    )
    if ($uiSrcLatest -gt $webIndexTime) {
        Write-Warning ("STALE WEBUI DIST: '$webIndexPath' (UTC $($webIndexTime.ToString('u'))) is older than " +
                       "ui\src (UTC $($uiSrcLatest.ToString('u'))). " +
                       "Run './scripts/build-ui.sh --web-only' to refresh ui/dist-web before packaging!")
    }
}

# Step 3: Build console CLI binary (anymacfs-cli.exe)
$cliArgs = @('build')
if ($Profile -eq 'release') {
    $cliArgs += '--release'
}
$cliArgs += @('--bin', 'anymacfs-cli')
if ($EmbeddedRuntime.IsPresent) {
    $cliArgs += @('--features', 'embedded-runtime')
}

Invoke-CargoBuild -WorkingDirectory $RepoRoot -CargoArgs $cliArgs

if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    $cliTargetRoot = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $env:CARGO_TARGET_DIR
}
else {
    $cliTargetRoot = Join-Path -Path $RepoRoot -ChildPath 'target'
}
$cliSrc = Combine-Path @($cliTargetRoot, $Profile, 'anymacfs-cli.exe')
if (-not (Test-Path -LiteralPath $cliSrc -PathType Leaf)) {
    throw "Expected CLI binary not found after build: $cliSrc"
}
$cliDst = Join-Path -Path $OutDirAbs -ChildPath 'anymacfs-cli.exe'
Copy-Item -LiteralPath $cliSrc -Destination $cliDst -Force

# Step 4: Build native Win32 GUI desktop binary (anymacfs.exe)
$uiManifest = Combine-Path @($RepoRoot, 'ui', 'Cargo.toml')
$guiArgs = @('build')
if ($Profile -eq 'release') {
    $guiArgs += '--release'
}
$guiArgs += @('--manifest-path', $uiManifest, '--bin', 'anymacfs')
if ($EmbeddedRuntime.IsPresent) {
    $guiArgs += @('--features', 'embedded-runtime')
}

Invoke-CargoBuild -WorkingDirectory $RepoRoot -CargoArgs $guiArgs

if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    $guiTargetRoot = Resolve-RepoPath -RepoRoot $RepoRoot -PathValue $env:CARGO_TARGET_DIR
}
else {
    $guiTargetRoot = Combine-Path @($RepoRoot, 'ui', 'target')
}
$guiSrc = Combine-Path @($guiTargetRoot, $Profile, 'anymacfs.exe')
if (-not (Test-Path -LiteralPath $guiSrc -PathType Leaf)) {
    throw "Expected GUI binary not found after build: $guiSrc"
}
$guiDst = Join-Path -Path $OutDirAbs -ChildPath 'anymacfs.exe'
Copy-Item -LiteralPath $guiSrc -Destination $guiDst -Force

# Step 5: Report artifact sizes and SHA-256 checksums
Write-Host ''
Write-Host '=== Build Artifacts ==='
foreach ($artifact in @($guiDst, $cliDst)) {
    $item = Get-Item -LiteralPath $artifact
    $hash = (Get-FileHash -LiteralPath $artifact -Algorithm SHA256).Hash.ToLowerInvariant()
    $sizeStr = Format-ByteSize -Bytes $item.Length
    Write-Host ("{0,-18} {1,12} ({2} bytes)  sha256={3}" -f $item.Name, $sizeStr, $item.Length, $hash)
}
Write-Host "Output directory: $OutDirAbs"
