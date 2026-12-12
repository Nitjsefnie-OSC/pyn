---
title: "Getting started"
description: "Install a server with the installer script or by hand, set it up in the browser and connect the CLI."
audience: operator
---

# Getting started

**Working on your own?** You need no server: [install the `pyn` command](install-cli.md), run `pyn init` in a folder and
commit. The [quickstart](quickstart.md#on-your-own-no-server) has the first commands and
[working with no server](concepts/workspace.md#working-with-no-server) the details. A server is for sharing the work,
locking files and the web app, and the rest of this page sets one up.

Run a pyn server from a release, set it up in the browser and connect the `pyn` command to it. The quickest way is the
installer script, which asks what you want, checks the host and does the rest. The numbered steps further down are what
it does, so you can also follow them by hand.

## The installer script

On Ubuntu or Debian (a virtual machine or an LXC container is fine), as root or with `sudo`. Other Linux works when the
tools are already installed (nothing is installed for you), and macOS can run Docker deployments and the `pyn` command
(see [Which systems](#which-systems)):

```bash
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/main/scripts/install.sh | bash
```

No network on that machine, or you would rather read it first? Copy [`scripts/install.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/install.sh) over and
run it: `scp scripts/install.sh host:` then `ssh -t host sudo bash install.sh`. It asks its questions on the terminal, so
both routes work interactively.

It asks:

1. **What to install**: server and web app (default), server only, web app only (it asks for the server's address,
   `PYN_API_URL`, and reminds you to add the web app's address to `PYN_ALLOWED_ORIGINS` on that server), or just the `pyn`
   command.
2. **How to run it**: Docker (default; the release images and the Compose files of the chosen release) or native (the
   release `pyn-server` binary as a hardened systemd service with PostgreSQL, see
   [native install](deployment/native.md#native-install-systemd)). The web app is Docker-only for now, because its proxy
   configuration ships in the image.
3. **Which release**: the latest release (the default), or a specific
   version you type: a full tag such as `v0.4.1-Secure-by-default`, or a bare `0.4.1`, which maps to the matching release tag. The entry is checked against the published releases, and the resolved tag is shown before anything starts.
   For a web app it then picks the pyn-web release, which is versioned separately: by default the newest one that works with the chosen server
   (each web release declares the oldest server it needs, in its `min-server.json` and its release notes; a release that declares none counts as compatible), and the plan names it next to the server's, for example
   `pyn-web v0.4.3 (the newest web release that works with server 0.4.2)`. You can choose another one (a prompt like the server's, or `--web-version`); if the pair falls below that release's declared minimum the script warns that it may not work and asks to continue
   (`--yes` continues with the warning). If the compatibility information cannot be read it uses the latest web release and says so.
4. **Where it lives**: for Docker, the folder holding the Compose file and `.env` (default: the folder you ran the script
   from; if that is `/`, your home folder or a source checkout it warns and uses a `pyn` subfolder instead); for native,
   the env file (default `/etc/pyn/pyn.env`, or a `.env` in the current folder that already holds `PYN_DATABASE_URL` or
   `PYN_SECRET_KEY`; the binary and unit stay at their system paths). It also asks for an existing env file to reuse,
   offering the `.env` of the chosen or current folder (type `none` to skip). Every path, typed or passed as a flag (`--dir=~/pyn` works too), may start with `~` or be relative to the folder you ran the script from; the plan shows the resolved absolute path, and a native env file path cannot contain spaces. If the folder already holds an install (so running the script inside an existing deployment folder just works), it shows how the Compose file differs from the release's and asks:
   **use** the files as they are, **refresh** the Compose file from the release and keep your env, or **start fresh**. Files
   that get replaced are copied to `NAME.bak.<timestamp>` first; nothing is deleted.
5. **Caddy for HTTPS** (web app, Docker): "Put Caddy in front for HTTPS? (adds a caddy container on the official image)". Press Enter for plain HTTP on this host's port 8080, the right choice for a trial on one computer.
   With yes it asks only for the domain name or address people use, and picks the certificate kind and says why in one sentence: a public name gets Let's Encrypt certificates (ports 80 and 443 must be
   reachable from the internet, and it says so), an IP address or a private name gets Caddy's own local authority (each device trusts its root once, and it copies the root to `pyn-root.crt` and prints how). It checks that ports 80 and 443 are free on this host,
   refuses a Compose file without the persistent `caddy-data` volume, writes `./Caddyfile`, and sets only `COMPOSE_PROFILES=caddy` and `PYN_SITE` in `.env`: the Compose file derives `PYN_PUBLIC_URL` (`https://<name>`) from `PYN_SITE`, and already trusts its own proxies.
   With an IP address it says that passkeys need a host name over https. Details and the other layouts (your own proxy, a managed balancer, a tunnel): [HTTPS](deployment/https.md#https).
6. **The address people will use** (`PYN_PUBLIC_URL`), asked only when Caddy was not chosen (with Caddy it is `https://<name>`). The browser's address must match it exactly.

It first prints a checklist of the tools the choice needs (`curl`, `tar`, `sha256sum`, `openssl`, Docker with the Compose
plugin, `systemctl`, PostgreSQL). On Ubuntu or Debian, as root or with `sudo`, it offers to install what is missing:
packages with `apt-get`, Docker with [get.docker.com](https://get.docker.com) (in an LXC container the container needs
`security.nesting=true`), PostgreSQL with a role and database of its own. If you decline, pass `--no-install`, or the host is
not Ubuntu or Debian, it stops and lists exactly what to install first. It generates the secrets, writes `.env` (or
`/etc/pyn/pyn.env`) readable by its owner only, starts everything, waits for health and prints the one-time setup token
(step 5 below). Native downloads are checked against the release's `SHA256SUMS` first, and a mismatch stops the install.

Every answer is also a flag, so it runs unattended; `--yes` takes the default for anything not given (and installs missing
tools without asking), and a required answer with no default (such as `--api-url` for a web-only install) is an error
rather than a hang:

```bash
sudo bash install.sh --yes --shape server --method docker --version 0.4.2 --public-url https://pyn.example.com
sudo bash install.sh --yes --shape full --caddy --site pyn.example.com   # public name: Caddy in front, automatic certificates
sudo bash install.sh --yes --shape full --caddy --site 192.168.1.20      # address: Caddy's local authority, trust its root once
```

| Flag | Meaning (default) |
| --- | --- |
| `--shape full\|server\|web\|cli` | What to install (`full`) |
| `--method docker\|native` | How to run it (`docker`; `cli` is always a binary) |
| `--version TAG` | A full tag or bare version (the latest release) |
| `--web-version TAG` | The pyn-web release, as a full tag or bare version (the newest one that works with the chosen server; warns below a release's declared minimum server) |
| `--dir DIR` | Where the Docker files live (the current folder; `./pyn` inside `/`, home or a checkout) |
| `--env-file PATH` | An existing env file to reuse: copied to `DIR/.env` (Docker; an existing `.env` is backed up), or referenced by the unit's `EnvironmentFile` (native) |
| `--reuse use\|refresh\|fresh` | What to do with an existing install (`refresh`) |
| `--public-url URL` | `PYN_PUBLIC_URL` (`http://<this host>:8080`, `:7878` for a server only or native; `https://<site>` with Caddy). Alone it means plain HTTP at that address, as before |
| `--caddy`, `--no-caddy` | Web app (Docker): put a `caddy` container in front for HTTPS, or not. Without either (and without `--yes`) the script asks, and Enter keeps plain HTTP; with `--yes` the default is no. Needs `--site` |
| `--site NAME` | With Caddy: the domain name or address people use, without scheme or port (implies `--caddy`). The certificate kind follows from it |
| `--api-url URL` | Web only: `PYN_API_URL`. CLI: the server to print the config step for |
| `--database-url URL` | Native: an existing PostgreSQL (`postgres://...`) instead of a local one |
| `--check` | Only check the `.env` and Compose file in `--dir` (the current folder) and exit: the command to run before an upgrade ([what it checks](deployment/compose.md#checking-your-env-before-an-upgrade)) |
| `--no-check` | Skip the check of the written `.env` that otherwise runs before the stack starts |
| `--yes`, `--no-install`, `--help` | Never ask; never install; usage |
| `--color`, `--no-color` | Force colour on or off. By default colour is used only on a terminal, and not with `NO_COLOR` set or `TERM=dumb` |

The script prints only its own status lines: the output of the tools it runs (curl, apt, tar, systemctl and so on) is captured and shown only if a step fails, with the command and its exit status. Pulling images and installing packages stream as an indented block.

Before it starts anything, the installer checks the `.env` it wrote (`scripts/check-env.sh`): problems stop it with what to change and nothing started, warnings are shown and it goes on. The same check runs on its own with `scripts/install.sh --check`, or `scripts/check-env.sh [DIR]`.

Running it again on an existing install is an upgrade: `.env` (or `pyn.env`) and every secret are kept, only the version
moves after you confirm it (Docker: `PYN_SERVER_VERSION` for the server and `PYN_WEB_VERSION` for the web app, each on its own; native: the binary is replaced and the service restarted), and it says
what changed. With a reused env file every existing value is kept, only missing required settings are filled (secrets are
generated, never overwritten), and any that are still missing are reported before anything starts. It never drops a
database and never prints a secret other than the setup token. A world-readable env file is warned about; one you own is
tightened to mode 600, and one you do not own is only changed if you agree.

### Which systems

| Host | What works |
| --- | --- |
| Ubuntu or Debian (as root, or with `sudo`) | Everything; missing packages, Docker and PostgreSQL can be installed for you |
| Other Linux | Everything when the tools are already there; missing tools are reported, never installed |
| macOS | Docker deployments if `docker compose` works (install Docker Desktop yourself first) and the `pyn` command on Apple silicon (no Intel build yet). Hosting natively is not supported: macOS has no systemd |
| Windows shells, BSD, anything else | Refused, with the reason; use WSL2 with Ubuntu, or a Linux host. The `pyn` command itself has a Windows download (step 6) |

The menus only offer what the host supports, and flags are checked the same way (`--method native` on macOS stops with the
reason). Then go to
[step 5](#5-set-up-the-server-first-administrator) (setup) and [step 7](#7-connect-and-try-it).

## By hand

The rest of this page is what the script does, step by step. You need a computer or virtual machine with
[Docker](https://docs.docker.com/engine/install/) (with the Compose plugin: `docker compose version` should print a
version) and about 2 GB of free memory.

What you end up with: by default the server, the web app and a PostgreSQL database, started by one Compose file that takes
four settings. Pick the shape that fits (each is one self-contained Compose file, so no extra flags):

| You want | Download | Env file | Runs |
| --- | --- | --- | --- |
| Server and web app together (the usual case) | `docker-compose.yml` | `.env.example` | PostgreSQL, server, web app |
| The API only, no web app | `docker-compose.server.yml` | `.env.server.example` | PostgreSQL, server |
| Only the web app, against a server hosted elsewhere | `docker-compose.web.yml` | `.env.web.example` | web app |
| Only the `pyn` command, against an existing server | nothing | nothing | go to [step 6](#6-install-the-pyn-command) |

Step 3 uses the first row; the other rows change only the two downloads, see [Other shapes](#other-shapes).

## 1. Find the release

Open the [releases page](https://github.com/avalon-initiative/pyn/releases) and pick a release. Two names matter:

- the **tag**, the whole release name (`v0.4.2`), which you use to download the Compose file;
- the **version**, the tag without any name suffix: for the tag `v0.4.1-Secure-by-default` it is `v0.4.1` (the images are
  tagged with the version only). Most tags have no suffix, so the two are the same.

## 2. Let Docker pull the images

The images are `ghcr.io/avalon-initiative/pyn-core` (server) and `ghcr.io/avalon-initiative/pyn-web` (web app). They are
public, so no registry sign-in is needed. Try a pull first (use your version):

```bash
docker pull ghcr.io/avalon-initiative/pyn-core:v0.4.2
```

## 3. Download the Compose file and fill in the settings

```bash
mkdir pyn && cd pyn
TAG=v0.4.2              # the tag from step 1
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/docker-compose.yml -o docker-compose.yml
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/.env.example -o .env
```

Fill in the generated secrets and the two versions (a version is the tag without any suffix, as in step 1). The server and the
web app are versioned separately, so `PYN_WEB_VERSION` is a release of [pyn-web](https://github.com/avalon-initiative/pyn-web/releases) (the installer picks the newest one that works with the server),
which need not equal the server's (see [compatibility](deployment/compose.md#compatibility)):

```bash
sed -i "s/^PYN_SERVER_VERSION=.*/PYN_SERVER_VERSION=v0.4.2/" .env
sed -i "s/^PYN_WEB_VERSION=.*/PYN_WEB_VERSION=v0.4.3/" .env
sed -i "s/^POSTGRES_PASSWORD=.*/POSTGRES_PASSWORD=$(openssl rand -hex 24)/" .env
sed -i "s/^PYN_SECRET_KEY=.*/PYN_SECRET_KEY=$(openssl rand -hex 32)/" .env
```

On macOS use `sed -i ''` instead of `sed -i`. Then edit `.env` for your network:

| Setting | What to put |
| --- | --- |
| `PYN_PUBLIC_URL` | The address you will type in the browser, for example `http://192.168.1.20:8080` or `https://pyn.example.com`. Keep `http://localhost:8080` if you only use this computer. |
| `POSTGRES_VERSION` | Optional. The PostgreSQL major version, `16` unless set. A database created on one major version cannot be opened by another, so change it only with a [dump and restore](deployment/backups.md#backups). |
| `COMPOSE_PROFILES`, `PYN_SITE` | Optional, to put Caddy in front for https: `COMPOSE_PROFILES=caddy`, with `PYN_SITE` the host name or address people use (no scheme or port) and a `./Caddyfile`; delete the `PYN_PUBLIC_URL` line then, because Compose uses `https://<PYN_SITE>`. The installer does all of it ([HTTPS](deployment/https.md#https)). Ports 80 and 443 must be free on this computer. Leave them unset for plain HTTP. |
| `PYN_WEB_PUBLISH` | Remove the `#` and set `0.0.0.0:8080` so other computers can reach it. Leave it commented to keep the server on this computer only. |

`.env` holds secrets and must not be committed or shared. Copy `PYN_SECRET_KEY` somewhere safe: webhook secrets and
two-factor seeds stored in the database cannot be read without it. Also keep a copy of `.env` itself, and add a second administrator after setup;
if the only one is lost, [recovery](deployment/recovery.md#recovery) explains the way back.

## 4. Start it

Optionally check what you wrote first (it needs only `bash` and, for the server's own check on a release that has one, Docker): `scripts/check-env.sh .` from a checkout, or download [`scripts/check-env.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/check-env.sh) next to the files ([what it checks](deployment/compose.md#checking-your-env-before-an-upgrade)).

```bash
docker compose up --detach --wait
```

The first start pulls the images and takes a minute or two. It returns when the database, server and web app report
healthy. If it fails, `docker compose logs` shows why; `required variable ... is missing` means a setting in `.env` is
empty.

### Other shapes

Download the files of your row and save them as `docker-compose.yml` and `.env`, so every later command is the plain
`docker compose ...` used in this guide. Replace the two `curl` lines of step 3 with:

```bash
# server only
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/docker-compose.server.yml -o docker-compose.yml
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/.env.server.example -o .env

# web app only
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/docker-compose.web.yml -o docker-compose.yml
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/.env.web.example -o .env
```

**Server only.** Fill in `PYN_SERVER_VERSION`, `POSTGRES_PASSWORD` and `PYN_SECRET_KEY` as above. `PYN_PUBLIC_URL` is the
server's own address, for example `http://192.168.1.20:7878` (the API listens on port 7878; set `PYN_SERVER_PUBLISH=0.0.0.0:7878`
to reach it from other computers). Setup (step 5) then happens with the `pyn` command instead of the browser, and step 7
points `pyn` at this address:
`PYN_ALLOW_PLAINTEXT=true PYN_SETUP_TOKEN="<token>" pyn --server http://192.168.1.20:7878 setup <your user name> --public-url http://192.168.1.20:7878`
(`PYN_ALLOW_PLAINTEXT` because that address has no TLS).
A web app can be added later: run the web-only file elsewhere (next paragraph).

**Web app only.** Fill in `PYN_WEB_VERSION` and `PYN_API_URL`, the address of the server this web app talks to (for example
`https://pyn.example.com`). There is no database and no secret; `docker compose up --detach --wait` starts just the web
app, on `127.0.0.1:8080` unless `PYN_WEB_PUBLISH` says otherwise. Use an `https://` address for a server on another machine
([what the web app checks](deployment/compose.md#web-app-only-and-the-server-connection), which depends on its release). Signing in checks the origin the browser loaded the page
from, so the server must be told this web app's address: set `PYN_ALLOWED_ORIGINS` on the remote server to it, with the
scheme and port and no path (`http://localhost:8080` for a web app on your own computer; several are comma-separated), and
restart that server. Without it sign-in fails with `403 origin_not_allowed`. See
[access](concepts/access/sign-in.md#web-sessions) and [configuration](configuration.md).

## 5. Set up the server (first administrator)

A new server serves only setup until the first administrator exists. To stop a stranger from claiming it first, setup
needs a one-time **setup token**, printed in the server's log at first start:

```bash
docker compose logs server | grep -A4 "one-time setup token"
```

The block looks like this, followed by one line saying where to finish setup:

```text
----- pyn one-time setup token -----
<the token>
------------------------------------
finish setup in the browser at https://pyn.example.com, or run: pyn setup <username>
```

Copy the long string between the dashes. Then:

1. Open the address from `PYN_PUBLIC_URL` in your browser. The setup screen appears.
2. Enter the setup token, then the administrator's user name, password and email (optional).
3. Choose who can create accounts: **invite** (the default: only people you invite), **closed** or **open**.
4. Finish the screen. You are signed in as the administrator, and the token stops working.

The token is printed once. If you missed it, set `PYN_SETUP_TOKEN` to a string of your own (at least 16 characters) in
`.env` and run `docker compose up -d`. Remove it from `.env` after setup; the server warns while it is still set.

Check the server any time with `curl http://localhost:8080/healthz`.

## 6. Install the `pyn` command

[Install the `pyn` command](install-cli.md) has every way to do it, updates and removal; in short:
on the release page, download the CLI archive for your computer (`pyn-cli-<tag>-linux-x86_64.tar.gz`,
`pyn-cli-<tag>-linux-arm64.tar.gz`, for macOS on Apple silicon `pyn-cli-<tag>-macos-arm64.tar.gz`, or for Windows
`pyn-cli-<tag>-windows-x86_64.zip`), check it and
put `pyn` on your `PATH`. (The `pyn-server-` archives are only for running the server without Docker.)

```bash
sha256sum --check --ignore-missing SHA256SUMS      # macOS: shasum -a 256 -c SHA256SUMS --ignore-missing
tar xzf pyn-cli-*.tar.gz
sudo install pyn-cli-*/pyn /usr/local/bin/pyn          # or any folder on your PATH
pyn --version
```

On Windows (x86_64), compare `Get-FileHash pyn-cli-<tag>-windows-x86_64.zip` in PowerShell with the file's line in
`SHA256SUMS`, unzip it and add the folder holding `pyn.exe` to your `PATH` ([details](install-cli.md#windows)). The server
itself does not run on Windows. Every file a release publishes is on [Downloads](downloads.md).

## 7. Connect and try it

Point the command at the server once, then sign in. The web app's address works: it forwards the API.

```bash
pyn config set --global server http://192.168.1.20:8080     # your PYN_PUBLIC_URL
pyn config set --global allow_plaintext true                 # only without TLS
pyn login <your user name>
```

An `http://` address for a host other than this computer sends passwords and tokens in clear text, so `pyn` refuses it.
Put TLS in front of the server (see [HTTPS](deployment/https.md#https)), or, on a network you trust, run
`pyn config set --global allow_plaintext true` first ([plain HTTP](configuration.md#plain-http-from-the-cli)); `pyn` then
warns once for each address (and again at the next login). `localhost`, `127.*` and `[::1]` need neither. The address is
stored in its normal form (`http:192.168.1.20:8080` becomes `http://192.168.1.20:8080`) and one that is not an
`http://` or `https://` address is refused.

Create a repository and take your first lock. A new repository starts `shared` with a starter policy that locks the file
kinds that cannot be merged (images, models, audio, archives and the like; see
[the starter policy](concepts/pyn-toml.md#the-starter-policy)), so a `.png` needs a lock before it can be changed and a text
file does not. Adding a file needs none:

```bash
pyn repo create demo                    # creates <you>/demo
pyn clone <you>/demo && cd demo
cp ~/hero.png .                         # any image
pyn add hero.png
pyn commit -m "First file"
pyn push                                # a new file needs no lock
pyn lock hero.png                       # to change it; fails with lock_held if someone else has it
```

Change which paths are locked by editing the repository's policy, [`pyn.toml`](concepts/pyn-toml.md). The starter is the repository's own `.pyn/pyn.toml`, so open it and swap entries. To start a repository
from your own file instead: `pyn repo create demo --policy my-policy.toml`.

Creating a repository in a terminal asks one question: are paths no entry covers `shared` (edits are merged, like git) or
`exclusive` (a lock is needed)? The answer sets `default` in the starter policy. Answer up front with
`pyn repo create demo --default exclusive`; with no terminal (a script, CI) and no flag, `shared` applies and nothing is asked.

### A second person

With registration set to **invite**, create an invitation for a repository (`pyn invite create --repo <you>/demo --role writer`), and send
the code. They install `pyn`, point it at the same server and run `pyn register <name> --invite <code>`, then
`pyn login <name>` and `pyn clone <you>/demo`. Two people locking the same exclusive file is the quickest way to see
pyn work: the second gets `lock_held` until the first pushes or runs `pyn unlock`.

With registration set to **open** and no [mailer](deployment/compose.md#email), the second person just runs `pyn register <name>` (no email, no verification). Once you configure a mailer, sign-up asks for an address and mails a link to confirm it.

## Next

- [Deployment](deployment.md): TLS and a reverse proxy, upgrades, backups and restore, several copies.
- [Configuration](configuration.md): every setting.
- [Access](concepts/access.md): roles, invitations and tokens.
- [Releasing](releasing.md): how releases are made.
