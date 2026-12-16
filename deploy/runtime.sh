#!/usr/bin/env bash
# Install versioned upstream tools locally, without changing the system Python/Node.
set -euo pipefail
test "$(uname -m)" = x86_64
install -d -m 755 /opt/drel-video
cd /opt/drel-video
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cd "$scratch"
yt=https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12
node=https://nodejs.org/dist/v22.24.0
curl -fsSLO "$yt/SHA2-256SUMS"
curl -fsSLO "$yt/yt-dlp_linux.zip"
grep ' yt-dlp_linux.zip$' SHA2-256SUMS | sha256sum -c -
curl -fsSLO "$node/SHASUMS256.txt"
curl -fsSLO "$node/node-v22.24.0-linux-x64.tar.xz"
grep ' node-v22.24.0-linux-x64.tar.xz$' SHASUMS256.txt | sha256sum -c -
tar -xf node-v22.24.0-linux-x64.tar.xz
install -D -m 755 node-v22.24.0-linux-x64/bin/node /opt/drel-video/node/bin/node
dest="/opt/drel-video/ytdlp-2026.12.12"
install -d -m 755 "$dest"
unzip -qo yt-dlp_linux.zip -d "$dest"
chmod 755 "$dest/yt-dlp_linux"
ln -sfn "$dest/yt-dlp_linux" /opt/drel-video/yt-dlp
