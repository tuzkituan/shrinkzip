# Shrinkzip

Extract a zip on a disk that can't hold the zip and its files at the same time. A 200 GB zip on a disk with 300 GB free normally fails to unzip; Shrinkzip only needs room for the biggest file inside.

GNOME app, Rust + GTK 4 + libadwaita.

## How it works

Files in a zip sit one after another, with an index at the end. Shrinkzip saves the index to `<zip>.shrinkzip`, then unpacks the files last to first. Once a file is written, checked (CRC) and synced, the zip is cut back to where that file started, which frees its space at once. At the end the zip and the sidecar are deleted.

- **Stop and resume:** stopping, a crash or a power cut is safe. Open the same zip again and it carries on into the same folder.
- **The zip is used up.** There is no going back to the original zip; keep a copy elsewhere if you need one.
- **Checks before starting:** enough room for the biggest file and for everything once the zip is gone, an empty output folder, no names that escape the folder, no duplicate or overlapping entries, no password-protected files (not supported yet).
- Symlinks are created last, so no file is ever written through one. Permissions and modification times are kept.
- Stored, Deflate, Deflate64, bzip2, LZMA and Zstandard entries; zip64 for big archives.

## Install

```sh
./scripts/install.sh
```

Then open a zip with it from Files, or run `shrinkzip file.zip`.

## Develop

```sh
cargo test
cargo clippy --all-targets
```
