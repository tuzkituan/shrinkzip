# Shrinkzip

Extracts a zip while consuming it: GTK 4 + libadwaita, same layout and style as `cirrus`.

- `crates/core` (no GTK): `archive.rs` the sidecar (`<zip>.shrinkzip`: output folder, symlink targets, the bytes after the last entry's data) and `Virtual`, which reads the cut zip as if whole (zeros where it was cut); `plan.rs` reads the index and lists problems; `extract.rs` the run.
- Order per entry is the whole safety story: write `.part`, CRC check, fsync, rename, fsync the folder, then `set_len(header_start)`. Never truncate before the file is durable.
- Read entry metadata with `by_index_data`: `by_index_raw`/`by_index` read the local header, which is gone for entries already done.
- Symlinks are read at the start of a fresh run (they may need the password) and created at the end, so nothing is written through one.
- Passwords: `check_password` before starting; `extract` takes it as an argument. Never write it to the sidecar.

## Testing

- `cargo test` (round trip, peak space bound, cancel + resume, unsafe names, damaged entry), `cargo clippy --all-targets`.
- GUI: the `nested-gnome` skill; pass the zip as an argument (`shrinkzip file.zip`) to skip the portal file dialog.
