# Build from the repository. Stage only the executable, its runtime and public policy.
[CmdletBinding()]
param([string]$OutputDirectory = (Join-Path $PSScriptRoot '..\..\dist'))

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$null = New-Item -ItemType Directory -Force -Path $OutputDirectory
$output = (Resolve-Path -LiteralPath $OutputDirectory).Path
$stage = Join-Path ([IO.Path]::GetTempPath()) ('iris-day-package-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $stage
Push-Location $root
try {
    cargo build --release --locked -p iris_ui_host -p iris_evolve_host -p iris_net_tls
    if ($LASTEXITCODE -ne 0) { throw 'Cargo dependency build failed' }
    Push-Location $stage
    try {
        iris bundle $PSScriptRoot --format zip --release --no-cache -o (Join-Path $stage 'IRIS-Day-Trader.zip')
        if ($LASTEXITCODE -ne 0) { throw 'Day Trader compilation failed' }
        $app = Join-Path $stage 'IRIS-Day-Trader.bundle_dir'
        foreach ($name in @('iris_ui_host.dll','iris_evolve_host.dll','iris_net_tls.dll')) {
            Copy-Item -LiteralPath "$root\target\release\$name" -Destination $app -Force
        }
        # The evolution host loads LLVM dynamically when it evaluates the local policy.
        $llvm = if ($env:IRIS_LLVM_C_API) { $env:IRIS_LLVM_C_API } else { (Get-Command LLVM-C.dll).Source }
        Copy-Item -LiteralPath $llvm -Destination "$app\LLVM-C.dll"
        Copy-Item -LiteralPath "$PSScriptRoot\LICENSE-LLVM.txt","$root\LICENSE" -Destination $app
        $null = New-Item -ItemType Directory -Path "$app\strategy_policy\candidates","$app\data","$app\target" -Force
        foreach ($name in @('program.json','constitution.iris','scenarios.json','v1.iris','candidates\rogue_yolo_bot.iris')) {
            Copy-Item -LiteralPath "$PSScriptRoot\strategy_policy\$name" -Destination "$app\strategy_policy\$name"
        }
        $null = New-Item -ItemType File -Path "$app\data\.gitkeep","$app\target\.gitkeep"
        Set-Content -LiteralPath "$app\Start simulation.cmd" -Encoding ASCII -Value @(
            '@echo off', 'cd /d "%~dp0"', 'start "" "%~dp0day_trader.exe" --sim --panel risk'
        )
        Set-Content -LiteralPath "$app\Read me.txt" -Encoding UTF8 -Value @(
            'Extract the entire directory to a writable folder. Run Start simulation.cmd to use generated prices.',
            'Use the Ledger tab to export recent paper fills into data. The Risk tab covers the active session.',
            'Running day_trader.exe directly opens a paper desk with network quotes and local persistence.',
            'The separate broker CLI supports real orders. No credentials or trading histories are distributed.'
        )
        Compress-Archive -LiteralPath $app -DestinationPath "$output\IRIS-Day-Trader.zip" -Force
        Write-Output "Packaged $output\IRIS-Day-Trader.zip"
    } finally {
        Pop-Location
    }
} finally {
    Pop-Location
}
