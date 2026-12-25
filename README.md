# nucleoctl

A command-line tool for running [Núcleo](https://github.com/azuretek/nucleo) at home: install it, check on it, update it, roll it back, and back it up, with nothing to install but Docker and this one binary.

**Status: early development.** `install`, `status`, `token`, `update` and `rollback` work; backup is tracked in this repo's issues.

## Usage

### Get nucleoctl

On Linux or macOS:

```
$ curl -fsSL https://nucleo.azuretek.com/install.sh | sh -s -- --channel dev
```

On Windows, in PowerShell:

```
> & ([scriptblock]::Create((irm https://nucleo.azuretek.com/install.ps1))) -Channel dev
```

Or with Homebrew on macOS or Linux:

```
$ brew install azuretek/nucleo/nucleoctl-dev
```

The scripts pick the binary for your platform from a release, check it against the release's `SHA256SUMS`, and install it without root: to `~/.local/bin` on Linux and macOS, and to `%LOCALAPPDATA%\nucleoctl\bin` on Windows, added to your user PATH. They take the same channels as `self-update`: stable by default, `--channel dev` (`-Channel dev`) for the newest dev build, or `--version <tag>` for one release exactly, and `--dir` for another folder. The channel is saved, so a later `nucleoctl self-update` follows it. Every release so far is a dev build, so name the dev channel. The same scripts are in this repo as `install.sh` and `install.ps1`.

Homebrew has a formula per channel in [azuretek/homebrew-nucleo](https://github.com/azuretek/homebrew-nucleo): `nucleoctl-dev` now, and `nucleoctl` from the first stable release. A nucleoctl that Homebrew installed is updated with `brew upgrade`; `nucleoctl self-update` refuses it and says so.

You can also download a binary from the [releases](https://github.com/azuretek/nucleoctl/releases) by hand and check it with `sha256sum -c SHA256SUMS --ignore-missing`.

### Install

```
$ nucleoctl install
nucleoctl install will:
  1. Pull ghcr.io/azuretek/nucleo-gateway:0.0.1-dev.137
  2. Create the volume nucleo-state for the gateway's state
  3. Write the gateway's config into it: local mode, sign-in with a new random token, and the Control UI allowed from http://localhost:18789, http://127.0.0.1:18789
  4. Create the container nucleo-gateway: published on 127.0.0.1:18789, restarted unless stopped, NET_RAW and NET_ADMIN dropped, no new privileges, no Docker socket
  5. Start it and wait up to 5 minutes for its health check
  6. Check that the new token signs in, then print the Control UI address
Nothing has changed. Run it again with --apply to install.

$ nucleoctl install --apply
...
Núcleo is running. Open the Control UI at http://localhost:18789/
Sign in with the gateway's token, which nucleoctl token prints.
```

`install` takes the newest Núcleo release unless you pass `--version` (or `--image` for any image reference). It refuses when a gateway, a container by the name, or a volume by the name already exists, so it never writes over a gateway's state. If a step fails, it removes the volume and container that run created.

The token is stored only in the gateway's config inside the state volume, never in the container's environment, so `docker inspect` does not show it. No command prints it except `nucleoctl token`, which exists to hand it to you, so it does not end up in a terminal log or a CI log by accident.

Options: `--listen ADDRESS` (default `127.0.0.1`), `--port PORT` (default `18789`), `--name NAME` (default `nucleo-gateway`), `--volume NAME` (default `nucleo-state`). Looking up the newest release uses GitHub's API, which allows 60 anonymous requests an hour; set `GITHUB_TOKEN` to lift that.

### Remote access

By default the Control UI listens on this machine only. To reach it from elsewhere, put it behind something that adds TLS rather than opening the port: `tailscale serve 18789` on a tailnet, or a reverse proxy such as Caddy with a certificate. Add the address you will use to the gateway's `gateway.controlUi.allowedOrigins`. `--listen 0.0.0.0` publishes it to your whole network over plain HTTP; anyone who reaches it still needs the token.

### Update and roll back

```
$ nucleoctl update
nucleoctl update will:
  1. Pull ghcr.io/azuretek/nucleo-gateway:0.0.1-dev.138 (from 0.0.1-dev.137 to 0.0.1-dev.138)
  2. Stop nucleo-gateway; the gateway is down from here until the new one is healthy
  3. Copy the state volume nucleo-state into nucleo-state-previous while it is stopped
  4. Keep the old container as nucleo-gateway-previous, stopped, for rollback
  5. Create nucleo-gateway from ghcr.io/azuretek/nucleo-gateway:0.0.1-dev.138 with every setting of the old container: environment, mounts, networks, ports, limits and restart policy
  6. Start it, wait up to 15 minutes for its health check, then check its version and that it answers
  7. If it fails, roll back by itself: the old container and the state as it was before the update
Nothing has changed. Run it again with --apply to update.
```

`update` moves to the newest release, the one `--version` names, or any image `--image` names; an image built on this machine is used as it is rather than pulled. It refuses the release already running unless `--env-file` gives it a new environment, and an older one unless you pass `--allow-downgrade`. The new container gets every setting of the old one with only the image changed, while settings the old image supplied (its environment, command and health check) come from the new image.

Before it changes anything, `update` reads the gateway's lock files and refuses if one was written before the running gateway started. No process renews such a lock, and a new gateway can refuse to start on it when it cannot prove the process that wrote it is gone. `docker exec nucleo-gateway node dist/index.js gateway recover-lock` inspects the lock and says how to clear it.

It keeps one generation for rollback: the old container, stopped, and a copy of the state taken while the gateway was stopped. The copy needs as much free disk as the state itself. The next update replaces them.

If the new version's health check fails, the container stops, or `--health-deadline` (900 seconds by default; a first start can be slow while the gateway checks its database) passes, `update` rolls back by itself and exits `1`. Pass `--no-rollback` to leave a failed update in place for inspection.

`nucleoctl rollback --apply` returns to the old container and puts the state back as it was before the update, so anything changed since is lost. It also finishes an update that was interrupted partway, for example by Ctrl-C.

Containers that run in the gateway's network namespace (Docker's `network_mode: container:` or Compose's `network_mode: service:`), such as a socket proxy, lose their network whenever the gateway restarts. `update` and `rollback` recreate them after the gateway is healthy, so they join the container running now.

### Stop timeout

The runtime gives a stopping gateway a stop timeout after SIGTERM, then kills it. A gateway in a container cannot read that deadline from inside, so nucleoctl tells it: every gateway container it creates has `OPENCLAW_STOP_TIMEOUT_MS` set to its stop timeout, and the gateway sizes its drain and cleanup to fit ([Núcleo's shutdown budget](https://github.com/azuretek/nucleo/blob/main/distro/docs/SHUTDOWN.md)).

`install` uses 30 seconds unless `--stop-timeout SECONDS` says otherwise. That is short enough for a gateway to stop cleanly on a spot or preemptible instance, which can be reclaimed with 30 seconds' notice. `update` keeps the running container's stop timeout unless `--stop-timeout` names a new one, and the plan says which. The variable is not set by hand: an environment file that sets it is refused. `status` shows the stop timeout.

```
$ nucleoctl update --stop-timeout 30 --apply
```

### Channels

`--channel stable` follows full releases and `--channel dev` the newest builds, pre-releases included. `install` labels the gateway with its channel (stable unless you name one), and a later `update` without `--channel` follows the gateway's own; naming one switches it. `--version` and `--image` still pick one release exactly. `self-update --channel` does the same for nucleoctl itself and remembers the choice. A channel with no release yet refuses rather than guess; today every release is a dev build, so use `--channel dev`.

```
$ nucleoctl install --channel dev --apply
$ nucleoctl update --apply          # follows dev
```

### Build a local image

An install that adds its own tools to the gateway keeps a Dockerfile whose `FROM` names a Núcleo release. `--build DIR` builds that folder's Dockerfile, tags the image `nucleo-gateway:<release>-local` from the release it is built on, and moves to it; `--build-arg NAME=value` passes build arguments. A Dockerfile that declares `ARG NUCLEO_IMAGE` is given the newest release image on the gateway's channel, or the one `--version` names, so `FROM ${NUCLEO_IMAGE}` follows the channel. The build happens even when `update` only prints its plan, and it changes no container. A folder with a `.dockerignore` is refused for now; build that one with `docker build` and pass the image to `--image`.

```
$ nucleoctl update --build ./gateway --apply
```

### Check a model answers

A gateway can pass its health check and still fail every turn, for example when a release breaks a provider's sign-in. `--probe-model` on `update` or `rollback` asks the gateway for one model answer once the command has succeeded, from the default model or the `provider/model` it names, and reports which model answered and how long it took. A failed probe is a warning, not a rollback, because providers fail for reasons a release does not cause, such as an exhausted quota; the command still exits `0`, and a detached run's status shows the warning.

```
$ nucleoctl update --apply --probe-model
...
Model probe: the default model answered in 2.3 seconds
```

### Adopt a gateway nucleoctl did not make

`update` changes only a gateway `nucleoctl install` made, unless you pass `--adopt`. With it, `update` takes over a gateway something else runs, such as Docker Compose: the new container keeps every setting of the old one, carries nucleoctl's label, and drops the Compose labels, so `nucleoctl` owns it from then on. Stop recreating it with the tool that made it, or the two will undo each other. `rollback` returns the original container exactly as it was.

When the gateway's state is a folder on the host rather than a Docker volume, `nucleoctl` cannot copy it, so `update` refuses until you back it up another way, such as a filesystem snapshot, and pass `--no-state-backup`. A rollback then runs the old version on the state as the new one left it.

```
$ nucleoctl update --image nucleo-gateway:0.0.1-dev.140-local --adopt --no-state-backup --apply
```

### Change the environment

`--env-file FILE` sets environment variables in the new container from `NAME=value` lines, or from standard input with `-`, replacing the old container's value for each name and keeping the rest. The plan names the variables and never shows a value. With the image already running, this recreates the gateway with a new environment, such as a rotated API key, and `rollback` returns to the old container and its environment.

```
$ printf 'API_KEY=%s\n' "$NEW_KEY" | nucleoctl update --image nucleo-gateway:0.0.1-dev.140-local --env-file - --apply
```

### Environment and secrets

`nucleoctl env list` names the gateway's environment variables and never shows a value. `nucleoctl env set NAME --apply` reads the value from standard input, `env set --from FILE` sets every `NAME=value` line of a file (or of standard input with `-`), and `env unset NAME...` removes variables the container sets. Each recreates the gateway on its own image the way `update` does, with the same rollback, `--detach` and state flags.

A value in the container's environment can be read by anyone who can run `docker inspect`. For credentials, use the gateway's own secret store instead: a value there is write-only, and the gateway uses it without a restart. `nucleoctl secret set NAME --apply` reads the value from standard input, `secret import FILE|-` imports dotenv lines, `secret list` names the entries and their kinds, and `secret rm NAME...` removes them. Values reach the store on standard input, never in a command line, and nucleoctl never prints one.

```
$ op read 'op://Vault/OpenAI/credential' | nucleoctl secret set OPENAI_API_KEY --apply
$ printf 'debug\n' | nucleoctl env set LOG_LEVEL --apply
```

### Run it detached

An update restarts the gateway, so an assistant running in that gateway that starts one is stopped by it. `--detach` (with `--apply`, on `update` or `rollback`) starts the work in a process of its own that outlives the caller and returns once it is running; standard input, such as an `--env-file -`, is handed to it. On Linux as root with systemd, the run gets a systemd scope of its own, so stopping the service that started it does not stop the run.

Each run keeps a log and a state file under nucleoctl's state folder (`$XDG_STATE_HOME/nucleoctl` or `~/.local/state/nucleoctl` on Linux, `~/Library/Application Support/nucleoctl` on macOS, `%LOCALAPPDATA%\nucleoctl` on Windows, or `NUCLEOCTL_STATE_DIR`). The state reads `running`, then `done` or `failed: <reason>`; a run killed before it could say how it ended reads as failed. One run at a time: a second is refused while one is going.

```
$ nucleoctl update --adopt --no-state-backup --apply --detach
Started detached run 20261217T231530Z-1a2b.
Log:   /root/.local/state/nucleoctl/runs/20261217T231530Z-1a2b/log
State: /root/.local/state/nucleoctl/runs/20261217T231530Z-1a2b/state
nucleoctl status --run 20261217T231530Z-1a2b shows how it is going.
```

`nucleoctl status` shows the last run under the gateway, and `nucleoctl status --run ID` shows one run, exiting `0` when it is done, `1` when it failed and `4` while it is still going.

### Write the setup down

`nucleoctl spec` prints the gateway and every long-running container in its network as a Docker Compose file, and `nucleoctl spec --format kubernetes` as Kubernetes manifests: a claim for each named volume, a Deployment of one replica with the `Recreate` strategy holding the gateway and its sidecars in one pod, and a Service for the published ports. It only reads, and no environment value is ever printed: Compose names each variable as `${NAME}`, and Kubernetes takes each from a Secret whose `kubectl create secret` command the file shows. Settings the format cannot write are named in a comment at the top rather than dropped.

```
$ nucleoctl spec > compose.yaml
$ nucleoctl spec --format kubernetes > nucleo.yaml
```

### Apply a Compose file

`nucleoctl update --spec compose.yaml` applies a file in the format `nucleoctl spec` writes, so the setup can be exported, edited and applied. The gateway's section goes onto the new gateway: its mounts, ports, networks, limits, health check, restart policy and labels. The file's image is used unless `--image`, `--build`, `--version` or `--channel` names one, and its `stop_grace_period` unless `--stop-timeout` is given. Each sidecar the file lists is created, recreated or kept in the gateway's network, and the plan names which and why.

The file never needs a secret written in it. A variable written as `${NAME}` keeps the value the running container has, or takes the one `--env-file` gives; a value written out is set as it is; and a variable the container sets that the file leaves out is unset. nucleoctl refuses a variable with no value anywhere, a container running in the gateway's network that the file does not list (it removes nothing it was not told about), a key it does not apply, named rather than ignored, and a file that already matches what runs.

```
$ nucleoctl spec > compose.yaml
$ $EDITOR compose.yaml
$ nucleoctl update --spec compose.yaml
$ nucleoctl update --spec compose.yaml --apply
```

`nucleoctl rollback` undoes the whole update: the old gateway comes back, a sidecar the update created is removed, and one it changed is put back as it was.

### Status

```
$ nucleoctl status
Container  nucleo-gateway
State      running, healthy (started 2026-12-16T08:04:22Z)
Image      ghcr.io/azuretek/nucleo-gateway:0.0.1-dev.137
Digest     ghcr.io/azuretek/nucleo-gateway@sha256:2619c285...
Version    0.0.1-dev.137 (pin v2026.12.12, revision 20180f7e05ca)
Volume     nucleo-state -> /state (3.2 MB)
```

`status` finds the gateway by its image when there is only one; pass `--container NAME` to pick one, and `--json` for scripts. It reaches Docker the way the `docker` CLI does, honouring `DOCKER_HOST`.

Exit codes: `0` success, `1` an error (no install found, Docker unreachable), `2` a usage error, `3` the gateway was found but is not running and healthy.

## Commands

| Command | What it does |
|---|---|
| `nucleoctl status` | Shows the running gateway: container state, image and digest, Núcleo version, health, and the state volume |
| `nucleoctl install` | Sets up a home install on Docker and prints the Control UI address |
| `nucleoctl env` | Names the gateway's environment variables, or sets and unsets them by recreating it, with rollback |
| `nucleoctl secret` | Lists, sets, imports and removes entries in the gateway's own secret store, without a restart |
| `nucleoctl spec` | Prints the gateway and its sidecars as a Docker Compose file or Kubernetes manifests, with no value |
| `nucleoctl token` | Prints the gateway's sign-in token |
| `nucleoctl self-update` | Moves nucleoctl itself to the newest release, or the one `--version` names, checked against the release's `SHA256SUMS` |
| `nucleoctl update` | Moves to a new release, keeping the old one, and rolls back on its own if the new one is not healthy |
| `nucleoctl rollback` | Returns to the release and state from before the last update |
| `nucleoctl backup` / `restore` | Writes and restores a consistent copy of the gateway's state |

Every command that changes something prints its plan and changes nothing unless you pass `--apply`.

## How it works

`nucleoctl` does not run Núcleo itself. Núcleo runs as the `nucleo-gateway` container image, and `nucleoctl` manages that container through the Docker API. Commands are written against a runtime interface with Docker as the first backend, so a Kubernetes backend can follow. Installed as `kubectl-nucleo`, the same binary will work as a kubectl plugin (`kubectl nucleo <command>`) once that backend exists.

`nucleoctl` relies on three things from a Núcleo release: the `nucleo-gateway` image name, the image's labels (`org.opencontainers.image.version`, `org.opencontainers.image.revision` and `nucleo.pin`), and the image's own Docker health check. `install` also relies on the image's `node dist/index.js` command line for writing config and checking sign-in. CI installs the second-newest published release on a clean runner, updates it to the newest, rolls it back, and checks each step with `status` and `token`, so a release that changes any of them fails here. It then adopts a gateway Docker Compose made (a local build, its state in a host folder, a private network, a container in its network namespace), updates it to a local build of the newest release, and rolls it back.

## Platforms

Dev pre-releases are built for Linux (x86_64 and arm64), macOS (Apple silicon and Intel) and Windows (x86_64 and arm64), each built and tested on its own platform. The gateway image is Linux only, so on macOS and Windows it runs under Docker Desktop.

## Building

Rust is pinned in `rust-toolchain.toml`, so `rustup` installs the right version on first use.

```
cargo test
cargo build --release
```

## License

MIT. See [LICENSE](LICENSE).
