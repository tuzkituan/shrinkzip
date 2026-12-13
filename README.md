# Shrinkzip

Extract a zip on a disk that can't hold the zip and its files at the same time. A 200 GB zip on a disk with 300 GB free normally fails to unzip; Shrinkzip only needs room for the biggest file inside.

By default it unzips as usual and keeps the zip. Turn on **Shrink the Zip** to use the zip up as the files come out.

GNOME app, Rust + GTK 4 + libadwaita.

![Shrinkzip extracting](docs/screenshots/extracting.png)

## How it works

With **Shrink the Zip** on, files in a zip sit one after another, with an index at the end. Shrinkzip saves the index to `<zip>.shrinkzip`, then unpacks the files last to first. Once a file is written, checked (CRC) and synced, the zip is cut back to where that file started, which frees its space at once. At the end the zip and the sidecar are deleted.

- **Stop and resume:** stopping, a crash or a power cut is safe. Open the same zip again and it carries on into the same folder.
- **The zip is used up.** There is no going back to the original zip; keep a copy elsewhere if you need one.
- **Checks before starting:** enough room for the biggest file and for everything once the zip is gone (with the zip kept: for everything), an empty output folder, no names that escape the folder, no duplicate or overlapping entries.
- Symlinks are created last, so no file is ever written through one. Permissions and modification times are kept.
- **Split zips:** `name.zip.001`, `.002`, … (7-Zip, `split`) and `name.z01`, `.z02`, …, `name.zip` (Info-ZIP, WinZip). Open any part; each part is deleted as soon as everything in it is out.
- **Password-protected zips** (ZipCrypto and AES): the password is checked before anything is cut, and never saved; resuming asks again.
- Stored, Deflate, Deflate64, bzip2, LZMA and Zstandard entries; zip64 for big archives.

## Install

Needs GTK 4.12+ and libadwaita 1.6+. Download a package from the [latest release](https://github.com/tuzkituan/shrinkzip/releases/latest):

- Arch: `sudo pacman -U shrinkzip-*.pkg.tar.zst`
- Debian 13, Ubuntu 24.04 and later: `sudo apt install ./shrinkzip_*_amd64.deb`
- Fedora: `sudo dnf install ./shrinkzip-*.rpm`
- Anything else: unpack `shrinkzip-*-linux-x86_64.tar.gz` and run `scripts/install.sh` (installs to `~/.local`, no root)

From source (needs Rust): `scripts/install.sh`.

Then right-click a zip in Files and pick **Open With > Shrinkzip**, or run `shrinkzip file.zip`.

## Develop

```sh
cargo test
cargo clippy --all-targets
```
