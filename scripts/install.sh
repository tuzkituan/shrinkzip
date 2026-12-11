#!/usr/bin/env bash
# Builds Shrinkzip and installs it for the current user: binary and launcher entry.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=${PREFIX:-$HOME/.local}/bin
share=${XDG_DATA_HOME:-$HOME/.local/share}
app_id=io.github.tuzkituan.shrinkzip

cargo build --release --manifest-path "$root/Cargo.toml" -p shrinkzip
install -Dm755 "$root/target/release/shrinkzip" "$bin/shrinkzip"
sed "s|^Exec=shrinkzip|Exec=$bin/shrinkzip|" "$root/packaging/$app_id.desktop" |
  install -Dm644 /dev/stdin "$share/applications/$app_id.desktop"

echo "installed shrinkzip to $bin"
