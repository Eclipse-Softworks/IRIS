#Requires -Version 5.1
<#
.SYNOPSIS
    IRIS Language Installer for Windows (supports `irm ... | iex` and local bundles)
.DESCRIPTION
    Installs IRIS (iris.exe, iris_ui_host.dll, bundled LLVM toolchain + MinGW ucrt64
    sysroot, and optional VS Code extension) into a user-local directory (~/.iris) without
    requiring administrator privileges or manual toolchain setup.
.EXAMPLE
    irm https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/master/installer/install.ps1 | iex
.EXAMPLE
    & ([scriptblock]::Create((irm https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/master/installer/install.ps1))) -Version v1.1.0-rc8
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File installer\install.ps1 -InstallDir "$env:USERPROFILE\.iris"
#>

[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$InstallDir = "",
    [switch]$Lightweight,
    [switch]$NoModifyPath,
    [switch]$NoVscode,
    [switch]$Yes
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Repo = "Eclipse-Softworks/IRIS"
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = if ($env:IRIS_INSTALL_DIR) { $env:IRIS_INSTALL_DIR } else { Join-Path $env:USERPROFILE ".iris" }
}
$BinDir   = Join-Path $InstallDir "bin"
$ShareDir = Join-Path $InstallDir "share\iris"

function Write-Banner {
    Write-Host ""
    Write-Host "  IRIS Language Installer (Windows)" -ForegroundColor Cyan
    Write-Host "  Target prefix: $InstallDir" -ForegroundColor DarkGray
    Write-Host ""
}

function Write-Step { param([string]$m) Write-Host "  --> $m" -ForegroundColor Yellow }
function Write-Ok   { param([string]$m) Write-Host "  [OK] $m" -ForegroundColor Green }
function Write-Info { param([string]$m) Write-Host "  [i]  $m" -ForegroundColor Cyan }
function Write-Warn { param([string]$m) Write-Host "  [!]  $m" -ForegroundColor Yellow }

function Get-ScriptRootSafe {
    if (Test-Path variable:PSScriptRoot) {
        return $PSScriptRoot
    }
    return ""
}

function Get-TargetTriple {
    if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') {
        return "aarch64-pc-windows-msvc"
    }
    return "x86_64-pc-windows-msvc"
}

function Add-ToUserPath {
    param([string]$Dir)
    if ($NoModifyPath) {
        Write-Info "Skipped PATH modification (-NoModifyPath)."
        return
    }
    $regKey = 'HKCU:\Environment'
    $current = (Get-ItemProperty -Path $regKey -Name 'Path' -ErrorAction SilentlyContinue).Path
    if (-not $current) { $current = '' }
    $entries = @($current -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    if ($entries -contains $Dir) {
        Write-Info "User PATH already contains: $Dir"
    } else {
        $newPath = ($entries + $Dir) -join ';'
        [System.Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Ok "Added to user PATH: $Dir"
    }
    if (-not (($env:PATH -split ';') -contains $Dir)) {
        $env:PATH = "$Dir;$env:PATH"
    }
}

function Get-EditorCli {
    foreach ($c in @('code', 'code-insiders', 'cursor', 'codium')) {
        $cmd = Get-Command $c -ErrorAction SilentlyContinue
        if ($cmd) { return $cmd.Source }
    }
    foreach ($p in @(
        "$env:LOCALAPPDATA\Programs\Microsoft VS Code\bin\code.cmd",
        "$env:LOCALAPPDATA\Programs\Microsoft VS Code Insiders\bin\code-insiders.cmd",
        "$env:LOCALAPPDATA\Programs\cursor\resources\app\bin\cursor.cmd",
        'C:\Program Files\Microsoft VS Code\bin\code.cmd'
    )) {
        if (Test-Path $p) { return $p }
    }
    return $null
}

function Find-LocalBundleRoot {
    $sd = Get-ScriptRootSafe
    if ([string]::IsNullOrWhiteSpace($sd)) { return $null }
    if ((Test-Path (Join-Path $sd 'iris.exe')) -or (Test-Path (Join-Path $sd 'bin\iris.exe'))) {
        return $sd
    }
    $repoRelease = Join-Path $sd '..\target\release\iris.exe'
    if (Test-Path $repoRelease) {
        return (Resolve-Path (Join-Path $sd '..')).Path
    }
    return $null
}

function Assert-IrisDownload {
    param([string]$File, [string]$Manifest)
    $name = [System.IO.Path]::GetFileName($File)
    $pattern = '^([a-fA-F0-9]{64})\s+\*?' + [regex]::Escape($name) + '$'
    $digests = @(foreach ($line in (Get-Content -LiteralPath $Manifest)) {
        if ($line -cmatch $pattern) { $Matches[1] }
    })
    if ($digests.Count -ne 1) {
        throw "Expected exactly one SHA-256 checksum for $name in SHA256SUMS.txt."
    }
    if ((Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash -ne $digests[0]) {
        throw "SHA-256 verification failed for $name."
    }
    Write-Ok "Verified SHA-256 checksum for $name"
}

function Install-FromRoot {
    param([string]$SrcRoot)

    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    New-Item -ItemType Directory -Force -Path $ShareDir | Out-Null

    # 1. iris.exe
    $exeCandidates = @(
        (Join-Path $SrcRoot 'bin\iris.exe'),
        (Join-Path $SrcRoot 'iris.exe'),
        (Join-Path $SrcRoot 'target\release\iris.exe')
    )
    $irisSrc = $exeCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $irisSrc) {
        throw "Could not locate iris.exe under $SrcRoot"
    }
    # Probe the replacement with its own libraries before changing the running install.
    $bin = (Get-Item -LiteralPath $BinDir).FullName
    $stage = Join-Path $bin ("iris-stage-" + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $stage | Out-Null
    $changed = [Collections.Generic.Stack[string]]::new()
    $recover = $false
    $tcSrc = Join-Path $SrcRoot 'toolchain'
    $tcDst = Join-Path (Split-Path -Parent $bin) 'toolchain'
    $tcNext = Join-Path $stage 'toolchain'
    $tcBackup = Join-Path $stage 'toolchain.previous'
    $tcInstalled = $false
    try {
        $files = @()
        foreach ($dll in @('iris_ui_host.dll', 'iris_net_tls.dll', 'iris_evolution.dll', 'iris_evolve_host.dll',
                           'VCRUNTIME140.dll', 'VCRUNTIME140_1.dll', 'MSVCP140.dll')) {
            $dirs = @((Split-Path -Parent $irisSrc), $SrcRoot)
            if ($dll -notlike 'iris_*') { $dirs += (Join-Path $env:SystemRoot 'System32') }
            foreach ($dir in $dirs) {
                $source = Join-Path $dir $dll
                if (Test-Path -LiteralPath $source -PathType Leaf) {
                    Copy-Item -LiteralPath $source -Destination $stage
                    $files += $dll
                    break
                }
            }
        }
        $candidate = Join-Path $stage 'iris.exe'
        Copy-Item -LiteralPath $irisSrc -Destination $candidate
        $reported = & $candidate --version
        if ($LASTEXITCODE -ne 0 -or -not ($reported -match '^iris [0-9]+\.')) {
            throw 'The staged IRIS compiler failed its version check.'
        }
        if (-not $Lightweight -and (Test-Path -LiteralPath $tcSrc -PathType Container)) {
            Copy-Item -LiteralPath $tcSrc -Destination $tcNext -Recurse
            if ([IO.Directory]::Exists($tcDst)) {
                [IO.Directory]::Move($tcDst, $tcBackup)
            }
            [IO.Directory]::Move($tcNext, $tcDst)
            $tcInstalled = $true
        }
        # Commit the CLI last. Keep backups until every replacement succeeds.
        foreach ($name in ($files + 'iris.exe')) {
            $source = Join-Path $stage $name
            $dest = Join-Path $bin $name
            if ([IO.File]::Exists($dest)) {
                [IO.File]::Replace($source, $dest, "$source.previous")
            } else {
                [IO.File]::Move($source, $dest)
            }
            $changed.Push($name)
        }
    } catch {
        $original = $_
        while ($changed.Count) {
            $name = $changed.Pop()
            $backup = Join-Path $stage "$name.previous"
            $dest = Join-Path $bin $name
            try {
                if ([IO.File]::Exists($backup)) {
                    [IO.File]::Replace($backup, $dest, "$backup.discard")
                } else {
                    [IO.File]::Delete($dest)
                }
            } catch {
                $recover = $true
                Write-Warning "Restore failed for $name. Recovery files retained in $stage. $_"
            }
        }
        try {
            if ($tcInstalled) { [IO.Directory]::Move($tcDst, $tcNext) }
            if ([IO.Directory]::Exists($tcBackup)) { [IO.Directory]::Move($tcBackup, $tcDst) }
        } catch {
            $recover = $true
            Write-Warning "Toolchain restore failed. Recovery files retained in $stage. $_"
        }
        throw $original
    } finally {
        if (-not $recover -and (Split-Path -Parent $stage) -eq $bin -and
            (Split-Path -Leaf $stage) -like 'iris-stage-*') {
            Remove-Item -LiteralPath $stage -Recurse -Force
        }
    }
    Write-Ok "Installed iris.exe and companion libraries -> $bin"
    if ($tcInstalled) { Write-Ok "Installed bundled toolchain -> $tcDst" }

    # 5. Metadata, logo icons & VS Code extension
    foreach ($meta in @('LLVM_VERSION', 'LICENSE', 'README.md')) {
        $mSrc = Join-Path $SrcRoot $meta
        if (-not (Test-Path $mSrc)) { $mSrc = Join-Path $SrcRoot "share\iris\$meta" }
        if (Test-Path $mSrc) {
            Copy-Item $mSrc (Join-Path $ShareDir $meta) -Force
        }
    }
    foreach ($pair in @(@('iris.png', 'icon.png'), @('iris.ico', 'icon.ico'))) {
        $dstName = $pair[0]
        $altName = $pair[1]
        $iconCand = @(
            (Join-Path $SrcRoot "share\iris\$dstName"),
            (Join-Path $SrcRoot $dstName),
            (Join-Path $SrcRoot $altName),
            (Join-Path $SrcRoot "installer\$altName")
        ) | Where-Object { Test-Path $_ } | Select-Object -First 1
        if ($iconCand) {
            Copy-Item $iconCand (Join-Path $ShareDir $dstName) -Force
        }
    }
    $vsix = Get-ChildItem -Path $SrcRoot -Filter 'iris-lang-*.vsix' -Recurse -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending | Select-Object -First 1
    if ($vsix) {
        Copy-Item $vsix.FullName (Join-Path $ShareDir $vsix.Name) -Force
    }
}

Write-Banner

$localRoot = if ([string]::IsNullOrWhiteSpace($Version)) { Find-LocalBundleRoot }
if ($localRoot) {
    Write-Step "Installing from local bundle: $localRoot"
    Install-FromRoot -SrcRoot $localRoot
} else {
    $triple = Get-TargetTriple
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

    $headers = @{ 'User-Agent' = 'iris-installer'; 'Accept' = 'application/vnd.github+json' }
    if ([string]::IsNullOrWhiteSpace($Version)) {
        Write-Step "Resolving latest IRIS release..."
        $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
        $tag = $rel.tag_name
    } else {
        $tag = $Version
    }

    $archive = if ($Lightweight) { "iris-$tag-$triple-lightweight.zip" } else { "iris-$tag-$triple.zip" }
    $dlUrl   = "https://github.com/$Repo/releases/download/$tag/$archive"
    $sumsUrl = "https://github.com/$Repo/releases/download/$tag/SHA256SUMS.txt"

    $tmpDir = Join-Path $env:TEMP ("iris-install-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
    try {
        $zipPath  = Join-Path $tmpDir $archive
        $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
        $unpack   = Join-Path $tmpDir "unpack"

        Write-Step "Downloading $archive ($tag)..."
        Invoke-WebRequest -Uri $dlUrl -OutFile $zipPath -UseBasicParsing

        Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -UseBasicParsing
        Assert-IrisDownload -File $zipPath -Manifest $sumsPath

        Write-Step "Extracting archive..."
        Expand-Archive -LiteralPath $zipPath -DestinationPath $unpack -Force
        Install-FromRoot -SrcRoot $unpack

        if (-not $NoVscode) {
            $haveVsix = Get-ChildItem -Path $ShareDir -Filter 'iris-lang-*.vsix' -ErrorAction SilentlyContinue | Select-Object -First 1
            if (-not $haveVsix) {
                $verBare = $tag.TrimStart('v')
                $vsixUrl = "https://github.com/$Repo/releases/download/$tag/iris-lang-$verBare.vsix"
                try {
                    $extension = Join-Path $tmpDir "iris-lang-$verBare.vsix"
                    Invoke-WebRequest -Uri $vsixUrl -OutFile $extension -UseBasicParsing
                    Assert-IrisDownload -File $extension -Manifest $sumsPath
                    Copy-Item -LiteralPath $extension -Destination $ShareDir -Force
                } catch {
                    Write-Warn "Skipping optional VS Code extension. $_"
                }
            }
        }
    } finally {
        if (Test-Path $tmpDir) { Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

$irisExe = Join-Path $BinDir 'iris.exe'
& $irisExe --version | Out-Null
if ($LASTEXITCODE -ne 0) { throw "The installed IRIS compiler could not start." }

Write-Step "Configuring user PATH..."
Add-ToUserPath -Dir $BinDir

if (-not $NoVscode) {
    $vsixInstalled = Get-ChildItem -Path $ShareDir -Filter 'iris-lang-*.vsix' -ErrorAction SilentlyContinue |
                     Sort-Object Name -Descending | Select-Object -First 1
    $editor = Get-EditorCli
    if ($editor -and $vsixInstalled) {
        Write-Step "Installing VS Code extension ($($vsixInstalled.Name))..."
        & $editor --install-extension $vsixInstalled.FullName --force 2>&1 | Out-Null
        if ($LASTEXITCODE -eq 0) {
            Write-Ok "Installed VS Code extension."
        } else {
            Write-Warn "Could not install VS Code extension automatically."
        }
    }
}

Write-Host ""
Write-Step "Generating PowerShell completions..."
$compDir = Join-Path $ShareDir 'completions'
try {
    New-Item -ItemType Directory -Force -Path $compDir | Out-Null
    $completion = & $irisExe completions powershell
    if ($LASTEXITCODE -ne 0 -or -not $completion) { throw "No completion script generated." }
    $completion | Set-Content -LiteralPath (Join-Path $compDir '_iris.ps1') -Encoding UTF8
    Write-Ok "Installed PowerShell completions -> $compDir\_iris.ps1"
} catch {
    Write-Warn "Could not generate PowerShell completions."
}

Write-Host ""
Write-Step "Running iris doctor..."
try {
    & $irisExe doctor
    if ($LASTEXITCODE -ne 0) { Write-Warn "iris doctor reported issues. Review the output above." }
} catch {
    Write-Warn "iris doctor reported warnings; run 'iris doctor --fix' if needed."
}

Write-Host ""
Write-Host "  IRIS installed successfully into $InstallDir" -ForegroundColor Green
Write-Host "  Open a new terminal and run: iris --version" -ForegroundColor Cyan
Write-Host ""
