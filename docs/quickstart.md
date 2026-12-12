---
title: "Quickstart"
description: "Start on your own with no server, or go from nothing to two people and a lock in ten minutes: a server with Docker, a small sample project, and the second person refused."
audience: user
---

# Quickstart

Two ways to start: [on your own](#on-your-own-no-server), with nothing but the `pyn` command, or
[with a server](#with-a-server-time-to-first-lock), to see two people and a lock.

## On your own: no server

[Install the `pyn` command](install-cli.md). Version control for one person needs nothing else: no server, no account and no
network. Tell `pyn` who you are, once, and start a repository:

<!-- smoke: solo -->
```bash
pyn config --global user.name "Sol Reyes"
pyn config --global user.email sol@example.com
pyn init notes && cd notes
printf 'Moonlight\n\nAct one: the lighthouse.\n' > story.txt
pyn add .
pyn commit -m "First draft"
```

Try an idea on a branch, change the original meanwhile, and merge the two:

<!-- smoke: solo -->
```bash
pyn switch -c shorter
printf 'Moonlight\n\nAct one: the harbour.\n' > story.txt
pyn commit -am "Move it to the harbour"
pyn switch main
printf 'Cast: Ana, Ben.\n' > cast.txt
pyn add cast.txt
pyn commit -m "Add the cast"
pyn merge shorter
pyn log --oneline
pyn status
```

Everything is in the folder: `pyn diff`, `pyn show`, `pyn rebase`, `pyn tag` and the rest work the same way, and
[working with no server](concepts/workspace.md#working-with-no-server) lists them. Locks are the one thing a single computer
cannot give; they need a server, which is the rest of this page.

## With a server: time to first lock

Ten minutes from nothing to the moment that shows what PYN is for: one person holds the lock on an image, a second person is
refused, and both keep working on the text files around it. It runs a server on one computer with Docker and uses the `pyn`
command against it, with a small sample project made on the way. For a real installation (TLS, backups, upgrades), continue with
[Getting started](getting-started.md) and [Deployment](deployment.md).

You need Docker with the Compose plugin, `curl`, and `openssl`. The `pyn` command is released for Linux (x86_64 and arm64),
macOS on Apple silicon and Windows (x86_64); on Windows the server needs WSL2 with Ubuntu.

The two people are called `ana` and `ben` here; use any names. Both can be on the same computer: Ben gets a second terminal
with a configuration folder of his own.

The commands on this page, the ones above included, are run by CI on every change, these against a real server as the two users
([`scripts/smoke-release.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/smoke-release.sh)), so what each step
prints is what you should see.

### 1. Start a server

```bash
mkdir pyn && cd pyn
TAG=$(curl -fsSL https://api.github.com/repos/avalon-initiative/pyn/releases/latest | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p')
VERSION=${TAG%%-*}
WEB_TAG=$(curl -fsSL https://api.github.com/repos/avalon-initiative/pyn-web/releases/latest | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p')
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/docker-compose.yml -o docker-compose.yml
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/deploy/.env.example -o .env
sed -i "s/^PYN_SERVER_VERSION=.*/PYN_SERVER_VERSION=$VERSION/" .env
sed -i "s/^PYN_WEB_VERSION=.*/PYN_WEB_VERSION=${WEB_TAG%%-*}/" .env
sed -i "s/^POSTGRES_PASSWORD=.*/POSTGRES_PASSWORD=$(openssl rand -hex 24)/" .env
sed -i "s/^PYN_SECRET_KEY=.*/PYN_SECRET_KEY=$(openssl rand -hex 32)/" .env
docker compose up --detach --wait
docker compose logs server | grep -A4 "one-time setup token"
```

On macOS use `sed -i ''` instead of `sed -i`. The server prints a one-time setup token. Open `http://localhost:8080`, enter the
token, create the first administrator, `ana`, and under who can create accounts pick **open**, so Ben can sign up from the
command line in step 5. Open sign-up suits a trial on one computer; for a server others can reach, see
[joining a server](concepts/access/joining.md#joining-a-server). The server and the web app version
independently, so the commands look up the newest release of each (see [compatibility](deployment/compose.md#compatibility)). Every step is explained in
[Getting started](getting-started.md#1-find-the-release).

### 2. Install the `pyn` command

Download the CLI archive for the computer from the [releases page](https://github.com/avalon-initiative/pyn/releases)
(`pyn-cli-<tag>-linux-x86_64.tar.gz`, `linux-arm64`, `macos-arm64`, or `pyn-cli-<tag>-windows-x86_64.zip`), check it against the published checksum, unpack it and put
`pyn` on the `PATH`. [Getting started](getting-started.md#6-install-the-pyn-command) has the exact commands.

### 3. Sign in and choose what is exclusive

Point `pyn` at the server and sign in as Ana (it asks for her password):

<!-- smoke: ana -->
```bash
pyn config set --global server http://localhost:8080
pyn login ana
```

A repository's policy decides which paths are `shared` (edited by anyone and merged, like git) and which are `exclusive` (one
person at a time, under a lock). Write one for the sample project and create the repository with it:

<!-- smoke: ana -->
```bash
cat > policy.toml <<'EOF'
[meta]
default = "shared"   # anything not listed below is merged, like git

[exclusive]
paths = [
  ".pyn/pyn.toml",   # changing the policy itself needs its lock
  "art/",            # every file under art/ and audio/
  "audio/",
  "**/*.tscn",       # level scenes are text, but the team takes turns on them
]
EOF
pyn repo create demo --policy policy.toml
```

Without `--policy`, a new repository gets the [starter policy](concepts/pyn-toml.md#the-starter-policy), which makes about 35
well-known binary kinds (images, models, audio, engine assets, archives) exclusive and leaves the rest shared. A mode is a
team's choice, not a file type: the `.tscn` scene is text and still exclusive here
([shared and exclusive paths](concepts/shared-and-exclusive.md)).

### 4. Add the sample project and take the first locks

Clone the new repository (it holds only the policy so far) and fill it with a small game project: three text files and two binary assets. The binaries are
random bytes standing in for a real image and sound.

<!-- smoke: ana -->
```bash
pyn clone ana/demo && cd demo
mkdir -p art audio levels scripts
printf '# Moonlight\n\nA sample project for trying PYN.\n' > README.md
printf 'extends Node2D\n\nfunc _ready():\n\tprint("hello")\n' > scripts/player.gd
printf '[gd_scene format=3]\n\n[node name="Arena" type="Node2D"]\n' > levels/arena.tscn
head -c 65536 /dev/urandom > art/hero.png
head -c 131072 /dev/urandom > audio/theme.ogg
pyn add .
pyn status
```

`pyn status` shows each file's mode: `README.md` and `scripts/player.gd` are `shared`, the image, the sound and the level are
`exclusive`. Exclusive files can be edited without a lock, but publishing a change to one needs it. Adding a new file needs
no lock, so commit and push:

<!-- smoke: ana -->
```bash
pyn commit -m "Sample project"
pyn push
```

The files are now on the server, and the exclusive ones are read-only in the workspace until someone locks them.

Ana starts on a new version of the hero image:

<!-- smoke: ana -->
```bash
pyn lock art/hero.png
pyn locks
```

`pyn locks` lists who holds what and how long the lease has left (8 hours by default, so an abandoned lock never blocks a file
forever).

### 5. A second person is refused

In a second terminal, Ben gets a configuration folder of his own (on his own computer he would skip the `export`), signs up and
signs in:

<!-- smoke: ben -->
```bash
export PYN_CONFIG_DIR=$HOME/.pyn-ben
pyn config set --global server http://localhost:8080
pyn register ben
pyn login ben
```

Back in Ana's terminal, give Ben write access to the repository:

<!-- smoke: ana -->
```bash
pyn member set ben writer
```

Ben clones it into a folder of his own and tries to take the image:

<!-- smoke: ben -->
```bash
pyn clone ana/demo demo-ben && cd demo-ben
```

<!-- smoke: ben fails lock_held -->
```bash
pyn lock art/hero.png
```

The server refuses with `lock_held`, naming Ana and when her lease ends. The refusal comes from the server, not from Ben's
copy of `pyn`: no client can publish an exclusive file without its lock. Ben still has the latest published image to look at
and build against, and the shared files stay open to him:

<!-- smoke: ben -->
```bash
printf '\nfunc jump():\n\tpass\n' >> scripts/player.gd
pyn commit -a -m "Add jump"
pyn push
```

### 6. Hand the file over

Ana decides not to change the image after all and gives the lock back without publishing anything:

<!-- smoke: ana -->
```bash
pyn unlock art/hero.png
```

Now Ben can take it, change it and publish it, which releases his lock in turn:

<!-- smoke: ben -->
```bash
pyn lock art/hero.png
head -c 65536 /dev/urandom > art/hero.png
pyn commit -a -m "New hero image"
pyn push
```

Ana brings her workspace up to date with both of Ben's changes, merged with anything she has:

<!-- smoke: ana -->
```bash
pyn pull
pyn log
```

That is the whole idea: text is merged, the image went from one person to the next without two versions ever competing. The
same repository, its locks and its history are in the web app at `http://localhost:8080`, and `pyn locks --watch` follows
lock changes live.

## Next

- [Shared and exclusive paths](concepts/shared-and-exclusive.md): the model on one page.
- [Lock and release files](guides/locks.md): renewing a lease, forcing a release, and a copy edited on an older version.
- [Using PYN for a game project](engines.md): which paths to lock in Godot, Unity and Unreal.
- [Coming from git, Perforce or Unity Version Control](coming-from.md).
- [Troubleshooting](troubleshooting.md).
