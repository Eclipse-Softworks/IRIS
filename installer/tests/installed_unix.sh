#!/usr/bin/env bash
# Exercise a local Unix compiler through the actual installer in an isolated prefix.
set -euo pipefail
if [[ $# != 3 ]]; then
    echo "Usage: bash installed_unix.sh COMPILER VERSION FIXTURE" >&2
    exit 2
fi
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT
export HOME="$work/home"
mkdir -p "$HOME" "$work/bundle/bin" "$work/run"
cp "$1" "$work/bundle/bin/iris"
cp "$here/../install.sh" "$work/bundle/install.sh"
cp "$3" "$work/run/test.iris"
cd "$work/run"
unset IRIS_FORCE_INTERP IRIS_VERSION IRIS_INSTALL_DIR
prefix="$work/local install"
iris="$prefix/bin/iris"
install_local() {
    bash "$work/bundle/install.sh" --dir "$prefix" --no-modify-path --no-vscode --lightweight --yes
}
install_local
cmp "$work/bundle/bin/iris" "$iris"
"$iris" --version > version.log
head -1 version.log
grep -Fq "iris $2 " version.log
test -s "$prefix/share/iris/completions/iris.bash"
bash -n "$prefix/share/iris/completions/iris.bash"
echo 'keep' > "$prefix/settings.txt"
mv "$work/bundle/bin/iris" "$work/good"
printf '#!/bin/sh\nexit 1\n' > "$work/bundle/bin/iris"
if install_local > rejected.log 2>&1; then
    echo 'Expected the failing compiler to be rejected' >&2
    exit 1
fi
grep -Fq 'staged IRIS compiler' rejected.log
cmp "$work/good" "$iris"
test -z "$(find "$prefix/bin" -name '.iris-stage.*' -print)"
mv "$work/good" "$work/bundle/bin/iris"
install_local
cmp "$work/bundle/bin/iris" "$iris"
grep -qx keep "$prefix/settings.txt"
echo IRIS_INSTALL_ROLLBACK_OK
IRIS_FORCE_INTERP=1 "$iris" --emit eval test.iris > eval.log
grep -qx IRIS_PORTABLE_OK eval.log
echo IRIS_INSTALLED_INTERPRETER_OK
"$iris" build test.iris -o "$work/run/standalone"
IRIS_MEM_REPORT=1 IRIS_LEAK_CHECK=1 ./standalone > app.log 2> memory.log
cat memory.log
grep -qx IRIS_PORTABLE_OK app.log
grep -q 'retained_bytes=0 rc_live=0' memory.log
echo IRIS_INSTALLED_NATIVE_OK
