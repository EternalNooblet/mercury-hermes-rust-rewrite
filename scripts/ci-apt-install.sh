#!/usr/bin/env bash
# Install Ubuntu 24.04 CI packages without waiting indefinitely on a runner mirror.
set -euo pipefail

apt_options=(-o Acquire::Retries=0 -o Acquire::http::Timeout=15 -o Acquire::https::Timeout=15)
fetch_packages() {
  sudo timeout -k 10s 90s apt-get "${apt_options[@]}" -o APT::Update::Error-Mode=any update &&
    sudo timeout -k 10s 180s apt-get "${apt_options[@]}" install -y --download-only "$@"
}

if ! fetch_packages "$@"; then
  echo "Runner apt mirror failed. Retrying against the signed Ubuntu archive." >&2
  sources=$(mktemp --suffix=.sources)
  trap 'rm -f -- "$sources"' EXIT
  chmod 0644 "$sources"
  cat > "$sources" <<'EOF'
Types: deb
URIs: https://archive.ubuntu.com/ubuntu/
Suites: noble noble-updates noble-security noble-backports
Components: main restricted universe multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
EOF
  apt_options+=(-o "Dir::Etc::sourcelist=$sources" -o Dir::Etc::sourceparts=- -o APT::Get::List-Cleanup=false)
  fetch_packages "$@"
fi

# Apt needs its normal acquisition path to pass a local .deb's filename to dpkg.
# Repository dependencies were prefetched, and no timeout wraps dpkg.
install_options=(--no-download)
for package; do
  if [[ $package == */*.deb ]]; then
    install_options=()
    break
  fi
done
sudo apt-get "${apt_options[@]}" install -y "${install_options[@]}" "$@"
