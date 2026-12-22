#!/usr/bin/env bash
# Read a build script from stdin. Minimal Ubuntu images can lack CA roots
# before their very first apt update. Mount the Linux runner's public roots.
set -euo pipefail
version="$1"
shift
ca=/etc/ssl/certs/ca-certificates.crt
test -s "$ca"
docker run --rm -i -v "$ca:/tmp/runner-ca.crt:ro" "$@" "ubuntu:$version" bash -euo pipefail -c '
  for src in /etc/apt/sources.list /etc/apt/sources.list.d/ubuntu.sources; do
    if [[ -f "$src" ]]; then
      sed -i "s|http://|https://|g" "$src"
    fi
  done
  cat > /etc/apt/apt.conf.d/90iris <<EOF
Acquire::https::CaInfo "/tmp/runner-ca.crt";
Acquire::Retries "4";
APT::Update::Error-Mode "any";
EOF
  exec bash -euo pipefail
'
