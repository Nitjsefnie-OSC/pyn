---
title: "Downloads"
description: "Where to get PYN: the pyn command for Linux, macOS and Windows, the server as a binary or container image, the web app image, and how to check a download."
audience: user
---

# Downloads

Everything **PYN** publishes is on the [latest release](https://github.com/avalon-initiative/pyn/releases/latest) of the
`pyn` repository, or in the GitHub container registry. Older releases are on the
[releases page](https://github.com/avalon-initiative/pyn/releases).

## Pick the file

Every archive name carries the release tag, `<name>-<tag>-<os>-<arch>.tar.gz` (`.zip` for Windows; for example
`pyn-cli-v0.4.2-linux-x86_64.tar.gz`), so there is no fixed link to the newest archive: open the
[latest release](https://github.com/avalon-initiative/pyn/releases/latest), expand **Assets** and pick the file for your
computer. A link to an exact file of a known release is
`https://github.com/avalon-initiative/pyn/releases/download/<tag>/<file>`. The one file whose name has no tag,
`SHA256SUMS`, always has a stable link:
`https://github.com/avalon-initiative/pyn/releases/latest/download/SHA256SUMS`.

The installer script picks the file, checks it and installs it for you; see [the installer](#the-installer).

## The `pyn` command

The command-line client. You need it on every computer that works with a **PYN** server.

| Computer | Release asset |
| --- | --- |
| Linux, x86_64 (Intel or AMD) | `pyn-cli-<tag>-linux-x86_64.tar.gz` |
| Linux, arm64 | `pyn-cli-<tag>-linux-arm64.tar.gz` |
| macOS, Apple silicon | `pyn-cli-<tag>-macos-arm64.tar.gz` |
| macOS, Intel | No build yet |
| Windows, x86_64 | `pyn-cli-<tag>-windows-x86_64.zip` |

Each archive holds one folder, `pyn-cli-<tag>-<os>-<arch>/`, with the `pyn` binary (`pyn.exe` on Windows) and the
`LICENSE`. Releases before v0.3.2 have no Windows asset; with one of those, use WSL2 with Ubuntu and the Linux x86_64
build there.
[Install the `pyn` command](install-cli.md) covers installing, updating and removing it and pointing it at a server.

With a Rust toolchain, Cargo installs it too: `cargo install pyn-vcs` builds it from source, and `cargo binstall pyn-vcs`
downloads the archive above ([With Cargo](install-cli.md#with-cargo)).

## The server

| Way to run it | What to get |
| --- | --- |
| Container image (Linux x86_64 and arm64) | `ghcr.io/avalon-initiative/pyn-core:v<version>`, for example `ghcr.io/avalon-initiative/pyn-core:v0.4.2` |
| Binary, Linux x86_64 | `pyn-server-<tag>-linux-x86_64.tar.gz` |
| Binary, Linux arm64 | `pyn-server-<tag>-linux-arm64.tar.gz` |
| From source | The [source code](https://github.com/avalon-initiative/pyn) at a release tag; see [build from source](#build-from-source) |

The image is tagged with the version only, the tag without any name suffix (`v0.4.1` for the release
`v0.4.1-Secure-by-default`). A `latest` tag also follows the newest release; name a version for a server you keep, so an
upgrade is always one you choose. The server is not built for Windows or Intel Macs.
On macOS, run the image with Docker Desktop.

[Getting started](getting-started.md) runs the image with Docker Compose, and [native install](deployment/native.md)
runs the binary as a systemd service with PostgreSQL. A server needs PostgreSQL; [deployment](deployment.md) covers the
rest.

### Build from source

With a Rust toolchain (the version the `Dockerfile`'s build stage names) on Linux or macOS:

```bash
TAG=v0.4.2   # a release tag
curl -fsSL https://github.com/avalon-initiative/pyn/archive/refs/tags/$TAG.tar.gz | tar xz
cd pyn-${TAG#v}
cargo build --locked --release -p pyn-server -p pyn-vcs
ls target/release/pyn-server target/release/pyn
```

`--locked` builds with the exact dependency versions the release was tested with. The binaries land in `target/release/`;
install them as the [native install](deployment/native.md) and [the `pyn` command](install-cli.md) pages describe.

## The web app

The browser interface is a container image of its own, released from the
[pyn-web repository](https://github.com/avalon-initiative/pyn-web/releases) and versioned separately from the server:
`ghcr.io/avalon-initiative/pyn-web:v<version>`. Each web release names the oldest server it works with, and the installer
picks the newest web release that works with your server (see [compatibility](deployment/compose.md#compatibility)).

## Check a download

Each release publishes `SHA256SUMS`, the SHA-256 checksum of every archive in it. Download it next to the archive and
check:

```bash
sha256sum --check --ignore-missing SHA256SUMS           # Linux
shasum -a 256 --check --ignore-missing SHA256SUMS       # macOS
```

On Windows, in PowerShell, compare the hash with the zip's line in `SHA256SUMS` (the comparison ignores case):

```powershell
(Get-FileHash pyn-cli-<tag>-windows-x86_64.zip -Algorithm SHA256).Hash
Select-String windows-x86_64.zip SHA256SUMS
```

Each archive you downloaded should print `OK` (on Windows, the two hashes must be the same). A `FAILED` line means the file is damaged or not the one the release
published: delete it and download it again. The container images are addressed by digest in the registry, so `docker pull`
checks them itself.

## The installer

[`scripts/install.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/install.sh) downloads the archive for
your computer from the release you choose (the latest by default), checks it against that release's `SHA256SUMS` and
stops with nothing installed on a mismatch. It is a Linux and macOS script; on Windows, install by hand
([Windows](install-cli.md#windows)). With `--shape cli` it installs only the `pyn` command:

```bash
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/main/scripts/install.sh | bash -s -- --shape cli
```

Without `--shape` it asks what to install: a server, a web app, both, or the `pyn` command. Every option is in
[Getting started](getting-started.md#the-installer-script).
