# Shrinkzip

Extracts a zip, by default keeping it, or (`shrink`, the "Shrink the Zip" switch) while consuming it: GTK 4 + libadwaita, same layout and style as `cirrus`.

- `crates/core` (no GTK): `archive.rs` the sidecar (`<zip>.shrinkzip`: output folder, symlink targets, the bytes after the last entry's data) and `Virtual`, which reads the cut zip as if whole (zeros where it was cut); `plan.rs` reads the index and lists problems; `extract.rs` the run.
- `parts.rs`: finds the parts of a split zip from any one of them (`canonical`, `find`) and reads them as one stream; `Parts::cut` truncates the last part and deletes whole ones. Clones share open files so a cut also closes the reader's handle on a deleted part (an open handle keeps its space). `spanned.rs` rewrites a `.z01` archive's index (per-part offsets, zip64 fields) into one flat zip64 index; the zip crate refuses multi-disk zips.
- Sidecar is v2 (`SHRZIP02`, lists the parts and their sizes); v1 from 0.1.0 still reads, as the single zip.
- `Plan::shrink` off: no sidecar, no cut, entries first to last. A resume is always shrink.
- Order per entry is the whole safety story: write `.part`, CRC check, fsync, rename, fsync the folder, then `set_len(header_start)`. Never truncate before the file is durable.
- Read entry metadata with `by_index_data`: `by_index_raw`/`by_index` read the local header, which is gone for entries already done.
- Symlinks are read at the start of a fresh run (they may need the password) and created at the end, so nothing is written through one.
- Passwords: `check_password` before starting; `extract` takes it as an argument. Never write it to the sidecar.

## Testing

- `cargo test` (round trip, keep mode, peak space bound, cancel + resume, unsafe names, damaged entry, passwords, split zips, v1 sidecar; the `.z01` tests need the `zip` command), `cargo clippy --all-targets`.
- GUI: the `nested-gnome` skill; pass the zip as an argument (`shrinkzip file.zip`) to skip the portal file dialog.
