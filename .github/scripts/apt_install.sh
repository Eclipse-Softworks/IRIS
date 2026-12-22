#!/usr/bin/env bash
# Install build dependencies on hosted Ubuntu runners.
set -euo pipefail
for source in /etc/apt/sources.list /etc/apt/sources.list.d/ubuntu.sources; do
  if [[ -f "$source" ]]; then
    sudo sed -i -E 's|http://([[:alnum:].-]+\.ubuntu\.com)/ubuntu|https://\1/ubuntu|g' "$source"
  fi
done
sudo apt-get -o Acquire::Retries=4 -o APT::Update::Error-Mode=any update -qq
sudo env DEBIAN_FRONTEND=noninteractive apt-get -o Acquire::Retries=4 install -yq "$@"
