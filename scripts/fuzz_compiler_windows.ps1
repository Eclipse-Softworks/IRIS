# Windows x64 MSVC. Uses LLVM's libFuzzer with coverage on the IRIS library.
# All generated inputs stay under target. The compiler never executes them.
param(
    [ValidateRange(1, 10000000)][int]$Runs = 5000,
    [ValidateRange(1, 2147483647)][int]$Seed = 4747
)
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false
$original = @{}
foreach ($key in "CARGO_TARGET_DIR","CARGO_PROFILE_DEV_DEBUG","CARGO_INCREMENTAL",
                 "CARGO_MANIFEST_DIR") {
    $original[$key] = [Environment]::GetEnvironmentVariable($key)
}
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    $runtime = & clang --print-runtime-dir
    if ($LASTEXITCODE -ne 0) { throw "Clang runtime directory unavailable" }
    $lib = Join-Path $runtime "clang_rt.fuzzer-x86_64.lib"
    # The standalone archive supplies LLVM's Windows coverage section boundaries.
    $sections = Join-Path $runtime "clang_rt.ubsan_standalone-x86_64.lib"
    foreach ($file in $lib, $sections) {
        if (!(Test-Path -LiteralPath $file)) { throw "Missing LLVM library $file" }
    }

    $dir = "target/rc4-fuzz"
    $env:CARGO_TARGET_DIR = $dir
    $env:CARGO_PROFILE_DEV_DEBUG = "0"
    $env:CARGO_INCREMENTAL = "0"
    $flags = @(
        "-Cpasses=sancov-module", "-Cllvm-args=-sanitizer-coverage-level=3",
        "-Cllvm-args=-sanitizer-coverage-inline-8bit-counters",
        "-Cllvm-args=-sanitizer-coverage-pc-table",
        "-Cllvm-args=-sanitizer-coverage-trace-compares", "-Ccodegen-units=32"
    )
    & cargo rustc --locked -p iris --lib -- @flags
    if ($LASTEXITCODE -ne 0) { throw "Instrumented build failed" }

    $env:CARGO_MANIFEST_DIR = (Resolve-Path fuzz).Path
    $deps = @(Get-ChildItem "$dir/debug/build/*/*/out" -Directory | ForEach-Object {
        "-Ldependency=$($_.FullName)"
    })
    # Match Rust's dynamic C runtime when linking LLVM's static C++ driver.
    $link = @(
        "-Clinker=lld-link.exe", "-Clink-arg=$lib", "-Clink-arg=$sections",
        "-Clink-arg=/NODEFAULTLIB:libcmt.lib", "-Clink-arg=/NODEFAULTLIB:libucrt.lib",
        "-Clink-arg=/NODEFAULTLIB:libvcruntime.lib", "-Clink-arg=msvcrt.lib",
        "-Clink-arg=ucrt.lib", "-Clink-arg=vcruntime.lib", "-Clink-arg=libcpmt.lib",
        "-Clink-arg=/STACK:67108864", "-Clink-arg=psapi.lib", "-Clink-arg=advapi32.lib",
        "-Clink-arg=dbghelp.lib", "--extern", "iris=$dir/debug/libiris.rlib",
        "-Ldependency=$dir/debug/deps"
    )
    foreach ($stage in "lexer","parser","lowerer","compiler") {
        & rustc --edition 2021 --cfg $stage -A dead-code @link @deps fuzz/windows_driver.rs -o "$dir/$stage.exe"
        if ($LASTEXITCODE -ne 0) { throw "Link failed for $stage" }
    }

    $out = "$dir/run-$Seed-$PID"
    Write-Output "Saving logs and generated inputs under $out"
    foreach ($stage in "lexer","parser","lowerer","compiler","compiler-second") {
        $name = if ($stage -eq "compiler-second") { "compiler" } else { $stage }
        $stageSeed = if ($stage -eq "compiler-second") { ($Seed % 2147483647) + 1 } else { $Seed }
        $path = "$out/$stage"
        New-Item -ItemType Directory -Path "$path/corpus" -Force | Out-Null
        $options = @(
            "-runs=$Runs", "-seed=$stageSeed", "-max_len=2048", "-rss_limit_mb=2048",
            "-timeout=20", "-print_final_stats=1", "-artifact_prefix=$path/",
            "$path/corpus", "fuzz/corpus"
        )
        # libFuzzer reports progress on stderr, including successful runs.
        $process = Start-Process -FilePath "$dir/$name.exe" -ArgumentList $options -PassThru -Wait `
            -WindowStyle Hidden -RedirectStandardError "$path/run.log" -RedirectStandardOutput "$path/stdout.log"
        $status = $process.ExitCode
        $log = (Get-Content -Raw -LiteralPath "$path/run.log") + (Get-Content -Raw -LiteralPath "$path/stdout.log")
        if ($status -ne 0 -or $log -notmatch 'Done \d+ runs' -or
            $log -notmatch 'DONE\s+cov: ([1-9]\d*)') {
            Get-Content "$path/run.log" -Tail 15
            throw "Fuzzing failed or lacked coverage for $stage, see $path/run.log"
        }
        Write-Output "$stage completed with $($Matches[1]) coverage points"
    }
}
finally {
    foreach ($key in $original.Keys) {
        [Environment]::SetEnvironmentVariable($key, $original[$key])
    }
    Pop-Location
}
