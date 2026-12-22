#!/usr/bin/env bash
# LLVM does not publish Intel Darwin archives for this version. Install the
# pinned conda-forge binaries without compiling Homebrew LLVM from source.
set -euo pipefail
[[ "$(uname -sm)" == "Darwin x86_64" ]]
prefix="$1"
version="$(tr -d '\r\n' < LLVM_VERSION)"
major="${version%%.*}"
export MAMBA_ROOT_PREFIX="$RUNNER_TEMP/iris-mamba"
mamba="$RUNNER_TEMP/iris-micromamba"
curl -fsSL --retry 4 --retry-all-errors \
  https://github.com/mamba-org/micromamba-releases/releases/download/2.10.0-1/micromamba-osx-64 -o "$mamba"
echo "0d6a447ffb45a422089b10da0ee284a975e3c511e8445d561ce527626c542324  $mamba" | shasum -a 256 -c -
chmod +x "$mamba"
"$mamba" create --no-rc -y -p "$prefix" --file packaging/llvm-osx-64.lock
for tool in clang clang++ llvm-ar; do
  if [[ ! -x "$prefix/bin/$tool" ]]; then
    ln -s "$tool-$major" "$prefix/bin/$tool"
  fi
done
"$prefix/bin/clang" --version | grep -F "clang version $version"
"$prefix/bin/ld.lld" --version
test -s "$prefix/lib/clang/$major/include/stddef.h"
# Keep license files with the redistributed components.
mkdir -p "$prefix/licenses"
find "$MAMBA_ROOT_PREFIX/pkgs" -type d -path '*/info/licenses' -print0 |
  while IFS= read -r -d '' dir; do
    package="$(basename "$(dirname "$(dirname "$dir")")")"
    cp -R "$dir" "$prefix/licenses/$package"
  done
