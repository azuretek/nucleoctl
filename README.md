# nucleoctl

A command-line tool for running [Núcleo](https://github.com/azuretek/nucleo) at home: install it, check on it, update it, roll it back, and back it up, with nothing to install but Docker and this one binary.

**Status: early development.** Nothing here is ready to use yet. The work is tracked in this repo's issues.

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

`nucleoctl` relies on three things from a Núcleo release: the `nucleo-gateway` image name, its `/healthz` endpoint, and the version it reports in `build-info.json`.

## Platforms

Release builds are planned for Linux (x86_64 and arm64), macOS (Apple silicon and Intel) and Windows (x86_64 and arm64), each built and tested on its own platform.

## License

MIT. See [LICENSE](LICENSE).
