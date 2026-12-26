# Offline tests of the Windows download path. No PATH or editor changes.
param([string]$Compiler = 'target\release\iris.exe')
$ErrorActionPreference = 'Stop'
$setup = Join-Path $PSScriptRoot '..\install.ps1'
$work = Join-Path ([IO.Path]::GetTempPath()) ("iris installer " + [guid]::NewGuid())
$prefix = Join-Path $work 'test prefix'
$fixture = Join-Path $work 'fixture.zip'

function Invoke-WebRequest {
    param([string]$Uri, [string]$OutFile, [switch]$UseBasicParsing)
    if ($Uri.EndsWith('/SHA256SUMS.txt')) {
        $entry = "$hash  $script:archiveName"
        switch ($scenario) {
            'missing'   { throw 'fixture manifest unavailable' }
            'unlisted'  { $entry = "$entry.bak" }
            'duplicate' { $entry = @($entry, $entry) }
            'mismatch'  { $entry = ('0' * 64) + "  $script:archiveName" }
        }
        Set-Content -LiteralPath $OutFile -Value $entry -Encoding ascii
    } elseif ($Uri -like '*/download/v1.2.3/iris-v1.2.3-*.zip') {
        $script:archiveName = [IO.Path]::GetFileName($OutFile)
        Copy-Item -LiteralPath $fixture -Destination $OutFile
    } else {
        throw "Unexpected download $Uri"
    }
}

New-Item -ItemType Directory -Path $work | Out-Null
try {
    Compress-Archive -LiteralPath $Compiler -DestinationPath $fixture
    $hash = (Get-FileHash -LiteralPath $fixture -Algorithm SHA256).Hash
    foreach ($scenario in 'missing','unlisted','duplicate','mismatch','valid') {
        $failure = $null
        try {
            & $setup -Version v1.2.3 -InstallDir $prefix -Lightweight -NoModifyPath -NoVscode -Yes
        } catch {
            $failure = $_
        }
        if ($scenario -eq 'valid') {
            if ($failure) { throw $failure }
            if ((Get-FileHash -LiteralPath "$prefix\bin\iris.exe").Hash -ne (Get-FileHash -LiteralPath $Compiler).Hash) {
                throw 'Installed compiler differs from the verified archive'
            }
        } elseif (!$failure -or $failure.Exception.Message -notmatch 'SHA-256|fixture manifest unavailable' -or (Test-Path -LiteralPath $prefix)) {
            throw "Expected $scenario to fail before installation. Got $failure"
        }
        Write-Host "Passed $scenario"
    }
    $installed = Join-Path $prefix 'bin\iris.exe'
    $before = (Get-FileHash -LiteralPath $installed).Hash
    $marker = Join-Path $prefix 'user-settings.txt'
    Set-Content -LiteralPath $marker -Value 'keep'
    # A valid archive checksum alone cannot prove the executable starts.
    $bad = Join-Path $work 'iris.exe'
    Set-Content -LiteralPath $bad -Value 'invalid executable' -Encoding ascii
    Compress-Archive -LiteralPath $bad -DestinationPath $fixture -Force
    $hash = (Get-FileHash -LiteralPath $fixture).Hash
    $failure = $null
    try {
        & $setup -Version v1.2.3 -InstallDir $prefix -Lightweight -NoModifyPath -NoVscode -Yes
    } catch { $failure = $_ }
    if (-not $failure -or (Get-FileHash -LiteralPath $installed).Hash -ne $before) {
        throw 'Broken replacement should have preserved the original compiler'
    }
    # Simulate an in-use compiler after the installer has swapped a companion
    # and created a new one. Both changes must be reversed on failure.
    $oldUi = Join-Path $prefix 'bin\iris_ui_host.dll'
    $newUi = Join-Path $work 'iris_ui_host.dll'
    $newTls = Join-Path $work 'iris_net_tls.dll'
    Set-Content -LiteralPath $oldUi -Value 'original'
    Set-Content -LiteralPath $newUi -Value 'changed'
    Set-Content -LiteralPath $newTls -Value 'added'
    $newTools = Join-Path $work 'toolchain'
    New-Item -ItemType Directory -Path $newTools, "$prefix\toolchain" | Out-Null
    Set-Content -LiteralPath "$prefix\toolchain\version" -Value 'original'
    Set-Content -LiteralPath "$newTools\version" -Value 'changed'
    Compress-Archive -LiteralPath @($Compiler, $newUi, $newTls, $newTools) -DestinationPath $fixture -Force
    $hash = (Get-FileHash -LiteralPath $fixture).Hash
    $handle = [IO.File]::Open($installed, 'Open', 'Read', 'Read')
    $failure = $null
    try {
        & $setup -Version v1.2.3 -InstallDir $prefix -NoModifyPath -NoVscode -Yes
    } catch { $failure = $_ } finally { $handle.Dispose() }
    if (-not $failure -or $failure.Exception.Message -notmatch 'Replace' -or
        (Get-FileHash -LiteralPath $installed).Hash -ne $before -or
        (Get-Content -LiteralPath $oldUi) -ne 'original' -or
        (Get-Content -LiteralPath "$prefix\toolchain\version") -ne 'original' -or
        (Test-Path -LiteralPath "$prefix\bin\iris_net_tls.dll")) {
        throw "Locked compiler did not roll back binary updates. Got $failure"
    }
    Write-Host 'Passed locked compiler, companion and toolchain rollback'
    & $setup -Version v1.2.3 -InstallDir $prefix -NoModifyPath -NoVscode -Yes
    if ((Get-Content -LiteralPath $oldUi) -ne 'changed' -or
        (Get-Content -LiteralPath "$prefix\toolchain\version") -ne 'changed' -or
        (Get-Content -LiteralPath "$prefix\bin\iris_net_tls.dll") -ne 'added') {
        throw 'Reinstall failed to update companion libraries'
    }
    if ((Get-Content -LiteralPath $marker) -ne 'keep' -or
        (Get-ChildItem -LiteralPath "$prefix\bin" -Filter 'iris-stage-*')) {
        throw 'Reinstall lost settings or left a staging file'
    }
    Write-Host 'Passed rollback and reinstall'
} finally {
    if ((Split-Path $work -Parent) -eq [IO.Path]::GetTempPath().TrimEnd('\') -and
        (Split-Path $work -Leaf) -like 'iris installer *') {
        Remove-Item -LiteralPath $work -Recurse -Force
    }
}
