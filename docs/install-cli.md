---
title: "Install the pyn command"
description: "Install, check, update and remove the pyn command on Linux, macOS and Windows, and point it at a PYN server."
audience: user
---

# Install the `pyn` command

The `pyn` command is how you work with **PYN** from a terminal: on your own with [no server at all](quickstart.md#on-your-own-no-server), or with a server to clone, lock, commit and push. It runs on Linux
(x86_64 and arm64), on macOS with Apple silicon and on Windows (x86_64; see [Windows](#windows)). Releases before
v0.3.2 have no Windows zip; with one of those, install the Linux build inside WSL2 with Ubuntu. There is
no build for Intel Macs yet. The files themselves are listed on
[Downloads](downloads.md#the-pyn-command).

## With the installer

The installer picks the archive for your computer from the latest release, checks it against the release's `SHA256SUMS`
and installs `pyn`:

```bash
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/main/scripts/install.sh | bash -s -- --shape cli
```

Run as yourself it installs to `~/.local/bin/pyn`; run as root (or with `sudo`) it installs to `/usr/local/bin/pyn`. It
says so when that folder is not on your `PATH`. Useful flags:

| Flag | Meaning |
| --- | --- |
| `--version TAG` | A specific release, as a full tag (`v0.4.1-Secure-by-default`) or a bare version (`0.4.1`), instead of the latest |
| `--api-url URL` | The server you will use, so the next steps it prints name it |
| `--yes` | Never ask |

To read the script before running it, download
[`scripts/install.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/install.sh) and run
`bash install.sh --shape cli`. It needs `curl`, `tar` and `sha256sum` (`shasum` on macOS).

## With Cargo

With a [Rust toolchain](https://rustup.rs) (current stable):

```bash
cargo install pyn-vcs     # builds from source
cargo binstall pyn-vcs    # downloads the release build instead, with cargo-binstall
```

Both install a program named `pyn`, on Linux, macOS and Windows; the crate is `pyn-vcs` because the name `pyn` belongs to
another project on crates.io. `cargo install` compiles on your computer, so it takes a few minutes and needs a C compiler;
add `--locked` to build with the exact dependency versions of the release. On Windows it needs the Visual Studio C++ build
tools and either [NASM](https://www.nasm.us) or the environment variable `AWS_LC_SYS_PREBUILT_NASM=1`.
[`cargo binstall`](https://github.com/cargo-bins/cargo-binstall) takes the same archives as
[Downloads](downloads.md#the-pyn-command) for the platforms listed there. Releases up to v0.4.7 are not on crates.io.

## By hand

1. Open the [latest release](https://github.com/avalon-initiative/pyn/releases/latest) and download `SHA256SUMS` and the
   archive for your computer: `pyn-cli-<tag>-linux-x86_64.tar.gz`, `pyn-cli-<tag>-linux-arm64.tar.gz` or
   `pyn-cli-<tag>-macos-arm64.tar.gz`. The `pyn-server-` archives are the server, not the command.
2. Check the download; the archive's line must say `OK` ([more on checking](downloads.md#check-a-download)):

   ```bash
   sha256sum --check --ignore-missing SHA256SUMS            # macOS: shasum -a 256 --check --ignore-missing SHA256SUMS
   ```

3. Unpack it and put `pyn` on your `PATH`:

   ```bash
   tar xzf pyn-cli-*.tar.gz
   sudo install -m 0755 pyn-cli-*/pyn /usr/local/bin/pyn   # or, without sudo: install -m 0755 pyn-cli-*/pyn ~/.local/bin/pyn
   ```

On macOS, a file downloaded with a browser is marked as coming from the internet, and the first run may be blocked. Remove
the mark with `xattr -d com.apple.quarantine /usr/local/bin/pyn`, or download with `curl -fLO` instead, which does not set it.

## Windows

There is no installer for Windows; install the zip by hand in PowerShell.

1. From the [latest release](https://github.com/avalon-initiative/pyn/releases/latest), download `SHA256SUMS` and
   `pyn-cli-<tag>-windows-x86_64.zip` (it holds `pyn.exe` and the `LICENSE`).
2. Check the download: the hash must equal the zip's line in `SHA256SUMS` (case does not matter):

   ```powershell
   (Get-FileHash pyn-cli-<tag>-windows-x86_64.zip -Algorithm SHA256).Hash
   Select-String windows-x86_64.zip SHA256SUMS
   ```

3. Unzip it to a folder of its own and add that folder to your user `PATH`:

   ```powershell
   Expand-Archive pyn-cli-<tag>-windows-x86_64.zip "$env:LOCALAPPDATA\Programs"
   Rename-Item "$env:LOCALAPPDATA\Programs\pyn-cli-<tag>-windows-x86_64" pyn
   $dir = "$env:LOCALAPPDATA\Programs\pyn"
   [Environment]::SetEnvironmentVariable("Path", [Environment]::GetEnvironmentVariable("Path", "User") + ";$dir", "User")
   ```

   Or add the folder in System Properties, Environment Variables, under your user's `Path`. Avoid `setx PATH`, which cuts
   a long `PATH` short. Open a new terminal so it sees the change.

`pyn` keeps its settings and sign-ins in `%APPDATA%\pyn` (`config.toml` and `credentials.toml`) instead of
`~/.config/pyn`. To update, replace `pyn.exe` in that folder; to remove it, delete the folder, its `PATH` entry and,
optionally, `%APPDATA%\pyn`.

## Check it

```bash
pyn --version
```

It prints the version of the release you installed. `which pyn` shows which file runs if you have more than one.

## Point it at a server

Tell `pyn` the server's address once, then sign in:

```bash
pyn config set --global server https://pyn.example.com     # the address you open in the browser
pyn login <your user name>
```

The address is the one the server's administrator gave you; the web app's address works too, because it forwards the
API. `pyn config set --global` writes your user settings file, `~/.config/pyn/config.toml` (`%APPDATA%\pyn\config.toml`
on Windows; `PYN_CLI_CONFIG` names
another; see [the user configuration file](concepts/workspace.md#the-user-configuration-file)). `pyn config init` asks for
the settings instead, and the first command that needs a server offers to when nothing is set.

[`pyn login`](cli/login.md) asks for your password and keeps a session for that server in
`~/.config/pyn/credentials.toml` (`%APPDATA%\pyn\credentials.toml` on Windows), readable only by you ([accounts and signing in](concepts/access/accounts.md#accounts-and-signing-in)).
For scripts and CI, set `PYN_TOKEN` to a token instead ([a token for CI](guides/token-for-ci.md)), and `PYN_SERVER` or
`--server` to use a different server for one command. `pyn whoami` shows who you are signed in as.

An `http://` address for another computer sends your password in clear text, so `pyn` refuses it; use `https://`. On a
network you trust, `pyn config set --global allow_plaintext true` allows it
([plain HTTP](configuration.md#plain-http-from-the-cli)).

No account yet? `pyn register <name>` creates one when the server allows sign-up, with `--invite <code>` for an
invitation ([joining a server](concepts/access/joining.md#joining-a-server)).

## Update it

Run the installer again (it replaces the binary in place), or repeat the steps by hand with the newer archive. Your
settings and sign-ins are kept. The `pyn` command and the server are released together, and the server's API only grows,
so a `pyn` from an older release keeps working against a newer server; a `pyn` newer than the server may ask for something
that server does not have yet. Matching your server's release is the safe choice. The one exception is a v0.4.8 server,
which needs `pyn` v0.4.8 ([upgrading to v0.4.8](deployment/operations.md#upgrading-to-v048)).

## Remove it

```bash
pyn logout                      # ends the session on the server and forgets it
rm "$(command -v pyn)"
rm -r ~/.config/pyn             # optional: your settings and saved sign-ins
```

On Windows, see [Windows](#windows).

Workspaces you cloned are ordinary folders; delete them like any other.

## Shell completion

The `pyn` command has no shell completion yet.

## Next

- [CLI reference](cli/README.md): every command and option.
- [Quickstart](quickstart.md): a server, two people and a lock in ten minutes.
- [Downloads](downloads.md): the server and web app.
