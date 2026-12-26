# Build the isolated IRIS signal executable and install the demo entry points.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$app = Join-Path $env:LOCALAPPDATA 'IRIS\DayTrader'
$null = New-Item -ItemType Directory -Force -Path $app
$python = Join-Path $app 'Python313\python.exe'
if (!(Test-Path -LiteralPath $python)) {
    $venv = Join-Path $app 'venv'
    $python = Join-Path $venv 'Scripts\python.exe'
    if (!(Test-Path -LiteralPath $python)) {
        py -3.13 -m venv $venv
        if ($LASTEXITCODE) { throw 'Install 64-bit Python 3.13 and rerun setup.' }
    }
    & $python -m pip install --only-binary=:all: 'MetaTrader5==5.0.6231'
    if ($LASTEXITCODE) { throw 'The official MT5 Python package could not be installed.' }
}
& $python -c 'import MetaTrader5 as m; print(m.__version__)'
if ($LASTEXITCODE) { throw 'The local MT5 connector could not be loaded.' }
iris build --no-cache "$PSScriptRoot\mt5_signal.iris" -o "$app\mt5_signal.exe"
if ($LASTEXITCODE) { throw 'IRIS signal build failed.' }
Copy-Item -LiteralPath "$PSScriptRoot\mt5_demo.py" -Destination $app -Force
& $python "$PSScriptRoot\test_mt5_demo.py"
if ($LASTEXITCODE) { throw 'Offline tests failed.' }
foreach ($mode in @('preview','demo')) {
    $name = if ($mode -eq 'preview') { 'MT5 Preview' } else { 'MT5 Demo Trial' }
    $script = Join-Path $app "$name.cmd"
    $relativePython = $python.Substring($app.Length + 1)
    Set-Content -LiteralPath $script -Encoding Ascii -Value @(
        '@echo off'
        ('title IRIS Day Trader - ' + $name)
        ('"%~dp0' + $relativePython + '" "%~dp0mt5_demo.py" ' + $mode + ' --symbol GBPUSD')
        'pause'
    )
    Write-Output $script
}
