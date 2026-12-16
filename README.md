# nucleoctl

A command-line tool for running [Núcleo](https://github.com/azuretek/nucleo) at home: install it, check on it, update it, roll it back, and back it up, with nothing to install but Docker and this one binary.

**Status: early development.** `status` works; the rest is tracked in this repo's issues.

## Usage

```
$ nucleoctl status
Container  nucleo-gateway
State      running, healthy (started 2026-12-16T08:04:22Z)
Image      ghcr.io/azuretek/nucleo-gateway:0.0.1-dev.137
Digest     ghcr.io/azuretek/nucleo-gateway@sha256:2619c285...
Version    0.0.1-dev.137 (pin v2026.12.12, revision 20180f7e05ca)
Volume     gateway-state -> /state (3.2 MB)
```

`status` finds the gateway by its image when there is only one; pass `--container NAME` to pick one, and `--json` for scripts. It reaches Docker the way the `docker` CLI does, honouring `DOCKER_HOST`.

Exit codes: `0` success, `1` an error (no install found, Docker unreachable), `2` a usage error, `3` the gateway was found but is not running and healthy.

## What it will do

| Command | What it does |
|---|---|
| `nucleoctl status` | Shows the running gateway: container state, image and digest, Núcleo version, health, and the state volume |
| `nucleoctl install` | Sets up a home install on Docker and prints the Control UI address |
| `nucleoctl update <version>` | Backs up, moves to a new release, and rolls back on its own if the new one is not healthy |
| `nucleoctl rollback` | Returns to the release that ran before |
| `nucleoctl backup` / `restore` | Writes and restores a consistent copy of the gateway's state |

Every command that changes something prints its plan and changes nothing unless you pass `--apply`.

## How it works

`nucleoctl` does not run Núcleo itself. Núcleo runs as the `nucleo-gateway` container image, and `nucleoctl` manages that container through the Docker API. Commands are written against a runtime interface with Docker as the first backend, so a Kubernetes backend can follow. Installed as `kubectl-nucleo`, the same binary will work as a kubectl plugin (`kubectl nucleo <command>`) once that backend exists.

`nucleoctl` relies on three things from a Núcleo release: the `nucleo-gateway` image name, the image's labels (`org.opencontainers.image.version`, `org.opencontainers.image.revision` and `nucleo.pin`), and the image's own Docker health check. CI starts the newest published gateway and reads it with `status`, so a release that changes any of them fails here.

## Platforms

Release builds are planned for Linux (x86_64 and arm64), macOS (Apple silicon and Intel) and Windows (x86_64 and arm64), each built and tested on its own platform.

## Building

Rust is pinned in `rust-toolchain.toml`, so `rustup` installs the right version on first use.

```
cargo test
cargo build --release
```

## License

MIT. See [LICENSE](LICENSE).
