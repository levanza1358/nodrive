#!/usr/bin/env bash
# Build the Tauri desktop client on Linux. Produces a binary plus deb/rpm bundles.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

missing=()
for cmd in cargo npm; do
    command -v "$cmd" >/dev/null 2>&1 || missing+=("$cmd")
done
if ((${#missing[@]})); then
    echo "Missing build tools: ${missing[*]}" >&2
    echo "Fedora: sudo dnf install cargo gcc gcc-c++ nodejs npm \\" >&2
    echo "  gtk3-devel webkit2gtk4.1-devel libsoup3-devel \\" >&2
    echo "  libayatana-appindicator-gtk3-devel librsvg2-devel openssl-devel" >&2
    exit 1
fi
if ! pkg-config --exists webkit2gtk-4.1; then
    echo "webkit2gtk-4.1 development files not found. Install webkit2gtk4.1-devel." >&2
    exit 1
fi

# Every build gets its own version so the package upgrades cleanly instead of overwriting the
# previous one with the same number.
node "$root/scripts/bump-version.mjs"

cd "$root/desktop-tauri"
[ -d node_modules ] || npm install
# AppImage bundling needs FUSE and downloaded linuxdeploy helpers, so the script builds only the
# native distribution packages that Fedora and Debian users install directly.
npm run tauri -- build --bundles deb,rpm

out="$root/dist"
mkdir -p "$out"
find "$out" -maxdepth 1 -type f \( -name 'nodrive*' -o -name '*.deb' -o -name '*.rpm' \) -delete
cp src-tauri/target/release/nodrive "$out/"
find src-tauri/target/release/bundle -type f \( -name '*.deb' -o -name '*.rpm' \) -exec cp {} "$out/" \;

echo
echo "Client built in: $out"
ls -lh "$out"
