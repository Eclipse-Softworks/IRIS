# Windows x64, Clang with AddressSanitizer and the MSVC toolchain.
# Run the C runtime directly, independently of the compiler's prebuilt runtime.
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false
$priorPath = $env:Path
$priorReport = $env:IRIS_MEM_REPORT
$priorCheck = $env:IRIS_LEAK_CHECK
$priorAbort = $env:IRIS_PANIC_ABORT
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    $dir = Join-Path $PWD.Path "target/runtime-memory"
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    $exe = Join-Path $dir "runtime-memory-$PID.exe"
    $runtime = & clang --print-runtime-dir
    if ($LASTEXITCODE -ne 0) { throw "Clang runtime directory unavailable" }
    $env:Path = "$runtime;$priorPath"
    $env:IRIS_LEAK_CHECK = "1"
    $env:IRIS_MEM_REPORT = "1"
    $env:IRIS_PANIC_ABORT = "0"
    $options = @(
        "-O1", "-g", "-fsanitize=address", "-fno-omit-frame-pointer",
        "-D_CRT_SECURE_NO_WARNINGS", "-Wno-deprecated-declarations",
        "-Isrc/runtime", "-Isrc/runtime/vendor",
        "tests/fixtures/runtime_memory.c", "src/runtime/iris_runtime.c",
        "src/runtime/tf_shim.c", "src/runtime/onnx_shim.c",
        "-lws2_32", "-lbcrypt", "-ladvapi32", "-lshell32", "-luser32",
        "-lcrypt32", "-ldbghelp", "-lole32", "-lwinhttp", "-o", $exe
    )
    & clang @options
    if ($LASTEXITCODE -ne 0) { throw "Failed to build the runtime fixture" }

    foreach ($case in "normal", "leak-control", "bytes", "list") {
        $log = Join-Path $dir "$case-$PID.log"
        # Windows PowerShell treats redirected native stderr as an error record.
        # The fixture writes its expected memory report and controls to stderr.
        $process = Start-Process -FilePath $exe -ArgumentList $case -PassThru -Wait `
            -WindowStyle Hidden -RedirectStandardError $log -RedirectStandardOutput "$log.out"
        $code = $process.ExitCode
        $output = (Get-Content -LiteralPath $log -Raw) + (Get-Content -LiteralPath "$log.out" -Raw)
        $ok = switch ($case) {
            "normal" {
                $code -eq 0 -and $output -match 'IRIS_MEM_REPORT: total_allocs=([1-9]\d*) total_freed=\1 .*retained_bytes=0 rc_live=0 ' -and
                    $output -notmatch 'iris leak check:'
            }
            "leak-control" {
                $code -eq 0 -and $output -match 'iris leak check: raw_bytes_live=64 rc_live=0 tasks_live=0'
            }
            "bytes" { $code -eq 101 -and $output -match 'error\[E0409\]: integer overflow in allocation size' }
            "list" { $code -eq 101 -and $output -match 'error\[E0409\]: integer overflow in list capacity' }
        }
        if (!$ok -or $output -match "AddressSanitizer") {
            throw "$case failed with exit $code. See $log"
        }
        Write-Output "$case passed"
    }
} finally {
    $env:Path = $priorPath
    $env:IRIS_MEM_REPORT = $priorReport
    $env:IRIS_LEAK_CHECK = $priorCheck
    $env:IRIS_PANIC_ABORT = $priorAbort
    Pop-Location
}
