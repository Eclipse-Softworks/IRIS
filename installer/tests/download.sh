#!/usr/bin/env bash
# Exercise the download path with local archives, including failure before staging.
set -euo pipefail
installer="$(cd "$(dirname "$0")/.." && pwd)/install.sh"
work="$(mktemp -d)"
trap 'rm -rf -- "${work:?}"' EXIT
export HOME="$work/home" TMPDIR="$work/tmp"
mkdir -p "$HOME" "$TMPDIR" "$work/bin"
printf '#!/usr/bin/env bash\necho "iris 1.2.3"\n' > "$work/bin/iris"
tar -czf "$work/fixture.tar.gz" -C "$work" bin
digest="$(sha256sum "$work/fixture.tar.gz" | awk '{print $1}')"
export work digest
uname() {
    if [[ "$1" == -s ]]; then echo Linux; else echo x86_64; fi
}
curl() {
    local url="$2" dest="$4"
    local name=iris-v1.2.3-x86_64-unknown-linux-gnu-lightweight.tar.gz
    case "$url" in
        */download/v1.2.3/"$name") cp "$work/fixture.tar.gz" "$dest" ;;
        */download/v1.2.3/SHA256SUMS.txt)
            case "$scenario" in
                missing) return 22 ;;
                unlisted) printf '%s  %s.bak\n' "$digest" "$name" ;;
                duplicate) printf '%s  %s\n' "$digest" "$name" "$digest" "$name" ;;
                mismatch) printf '%064d  %s\n' 0 "$name" ;;
                valid) printf '%s *%s\r\n' "$digest" "$name" ;;
            esac > "$dest" ;;
        *) return 2 ;;
    esac
}
export -f curl uname
for scenario in missing unlisted duplicate mismatch valid; do
    export scenario
    prefix="$work/test prefix"
    if bash "$installer" --version v1.2.3 --dir "$prefix" --lightweight --no-modify-path --no-vscode; then
        [[ "$scenario" == valid ]]
        cmp "$work/bin/iris" "$prefix/bin/iris"
    else
        [[ "$scenario" != valid && ! -e "$prefix" ]]
    fi
    [[ -z "$(ls -A "$TMPDIR")" ]]
    echo "Passed $scenario"
done
printf 'keep\n' > "$prefix/settings"
cp "$prefix/bin/iris" "$work/previous"
printf '#!/usr/bin/env bash\nexit 1\n' > "$work/bin/iris"
tar -czf "$work/fixture.tar.gz" -C "$work" bin
digest="$(sha256sum "$work/fixture.tar.gz" | awk '{print $1}')"
if bash "$installer" --version v1.2.3 --dir "$prefix" --lightweight --no-modify-path --no-vscode; then
    exit 1
fi
cmp "$work/previous" "$prefix/bin/iris"
printf '#!/usr/bin/env bash\necho "iris 1.2.3 reinstalled"\n' > "$work/bin/iris"
tar -czf "$work/fixture.tar.gz" -C "$work" bin
digest="$(sha256sum "$work/fixture.tar.gz" | awk '{print $1}')"
bash "$installer" --version v1.2.3 --dir "$prefix" --lightweight --no-modify-path --no-vscode
cmp "$work/bin/iris" "$prefix/bin/iris"
[[ "$(cat "$prefix/settings")" == keep && -z "$(find "$prefix/bin" -name '.iris-stage.*')" ]]
echo "Passed rollback and reinstall"
