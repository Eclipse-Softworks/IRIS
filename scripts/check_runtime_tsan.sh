#!/usr/bin/env bash
# Run on a Linux host with a working ThreadSanitizer runtime.
set -euo pipefail
cd "$(dirname "$0")/.."
out=target/runtime-memory
mkdir -p "$out"
cc=${CC:-gcc}
flags=(-g -fno-omit-frame-pointer -fsanitize=thread -pthread -fPIE -pie)
export TSAN_OPTIONS=halt_on_error=1:exitcode=66:color=never

# Fail closed on unsupported hosts and on missing instrumentation.
"$cc" "${flags[@]}" -O0 tests/fixtures/tsan_control.c -o "$out/tsan-control"
code=0
"$out/tsan-control" >"$out/control.log" 2>&1 || code=$?
if [[ $code != 66 ]] || ! grep -q 'WARNING: ThreadSanitizer: data race' "$out/control.log"; then
    cat "$out/control.log" >&2
    echo "ThreadSanitizer failed to detect the control race" >&2
    exit 1
fi

# ORT declares its status-returning API warn_unused_result off Windows. An
# ignored status leaks and hides the failure, so treat it as an error here.
"$cc" -fsyntax-only -Werror=unused-result -Isrc/runtime -Isrc/runtime/vendor \
    src/runtime/onnx_shim.c

"$cc" "${flags[@]}" -O1 -Isrc/runtime -Isrc/runtime/vendor \
    tests/fixtures/runtime_memory.c src/runtime/iris_runtime.c \
    src/runtime/tf_shim.c src/runtime/onnx_shim.c -lm -ldl -o "$out/tsan-memory"
IRIS_MEM_REPORT=1 IRIS_LEAK_CHECK=1 "$out/tsan-memory" 2>&1 | tee "$out/tsan-memory.log"
if grep -q 'ThreadSanitizer:' "$out/tsan-memory.log"; then exit 1; fi
grep -Eq 'total_allocs=([1-9][0-9]*) total_freed=\1 .*retained_bytes=0 rc_live=0( |$)' "$out/tsan-memory.log"
