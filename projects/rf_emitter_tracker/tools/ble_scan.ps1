# Runs the Bluetooth LE advertisement scanner (ble_scan.cs) for -Seconds,
# compiling it first when the executable is missing or older than its source.
# PowerShell 5.1 cannot subscribe to WinRT events itself, hence the helper.
# Output: the scanner's lines (see ble_scan.cs), or one "error|..." line.
param([int]$Seconds = 4)
$ErrorActionPreference = "Stop"
try {
    $src = Join-Path $PSScriptRoot "ble_scan.cs"
    $outDir = Join-Path $env:LOCALAPPDATA "iris-rf-tracker"
    $exe = Join-Path $outDir "ble_scan.exe"
    if (-not (Test-Path $exe) -or (Get-Item $exe).LastWriteTime -lt (Get-Item $src).LastWriteTime) {
        New-Item -ItemType Directory -Force -Path $outDir | Out-Null
        $fw = [System.Runtime.InteropServices.RuntimeEnvironment]::GetRuntimeDirectory()
        $csc = Join-Path $fw "csc.exe"
        $meta = Join-Path $env:windir "System32\WinMetadata"
        $log = & $csc -nologo "-out:$exe" `
            "-r:$(Join-Path $meta 'Windows.Devices.winmd')" `
            "-r:$(Join-Path $meta 'Windows.Foundation.winmd')" `
            "-r:$(Join-Path $fw 'System.Runtime.WindowsRuntime.dll')" `
            "-r:$(Join-Path $fw 'System.Runtime.dll')" `
            "-r:$(Join-Path $fw 'System.Runtime.InteropServices.WindowsRuntime.dll')" `
            $src 2>&1
        if ($LASTEXITCODE -ne 0) {
            "error|could not build the Bluetooth scanner: " + (($log | Out-String) -replace '[|\r\n]+', ' ')
            exit 0
        }
    }
    & $exe $Seconds
} catch {
    "error|Bluetooth scan failed: " + ($_.Exception.Message -replace '[|\r\n]', ' ')
}
