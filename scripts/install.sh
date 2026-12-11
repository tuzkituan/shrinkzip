#!/usr/bin/env bash
# Installs Shrinkzip for the current user, building it first when run from the
# repo: binary and launcher entry.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=${PREFIX:-$HOME/.local}/bin
share=${XDG_DATA_HOME:-$HOME/.local/share}
app_id=io.github.tuzkituan.shrinkzip

# From a release tarball the binary is prebuilt; from the repo, build it.
if [ -x "$root/bin/shrinkzip" ]; then
  built=$root/bin
else
  cargo build --release --manifest-path "$root/Cargo.toml" -p shrinkzip
  built=$root/target/release
fi
install -Dm755 "$built/shrinkzip" "$bin/shrinkzip"
sed "s|^Exec=shrinkzip|Exec=$bin/shrinkzip|" "$root/packaging/$app_id.desktop" |
  install -Dm644 /dev/stdin "$share/applications/$app_id.desktop"

echo "installed shrinkzip to $bin"
