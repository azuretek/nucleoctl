# nucleoctl

A command-line tool for running [Núcleo](https://github.com/azuretek/nucleo) at home: install it, check on it, update it, roll it back, and back it up, with nothing to install but Docker and this one binary.

**Status: early development.** `install`, `status`, `connect`, `token`, `update`, `rollback` and `cuate` work; backup is tracked in this repo's issues.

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

### Pair the Núcleo app

`nucleoctl connect` prints a QR code the Núcleo app scans to pair with the gateway, and the same code as text to paste into the app on a computer:

```
$ nucleoctl connect --url https://gateway.example.ts.net
Scan this with the Núcleo app to pair it with wss://gateway.example.ts.net:

█▀▀▀▀▀█ ▄▀ ▄▄ █▀▀▀▀▀█
...

It pairs one device, once, and expires in 10 minutes. It holds no gateway token, and the device it pairs can chat and answer approvals but not change settings.

On a computer, paste this code into the Núcleo app instead:
eyJ1cmwiOiJ3c3M6Ly9...
```

The code is the gateway's own pairing setup code: the gateway's address and a bootstrap token that pairs one device once and expires within minutes. It never holds the gateway's token, and nucleoctl never reads the token to make it. The gateway mints it through its own CLI inside the container (`gateway call device.pair.setupCode` with the `control-ui` profile), the code comes back on that command's standard output, and nucleoctl prints it to the terminal and nowhere else: it is in no command line, file or log.

The device it pairs gets the gateway's bounded operator access (chat, reading, answering approvals and questions) and never `operator.admin` or `operator.pairing`, so a code cannot be used to change settings or approve other devices. Give a paired device more from the Control UI's Devices page.

`--url` is the address the phone reaches the gateway at, the one you set up under Remote access. Without it the gateway uses the address it publishes (`gateway.publicOrigin`, the device-pair plugin's `publicUrl`, or Tailscale Serve), and refuses when it knows only its own loopback port; the error says to pass `--url`. A gateway from before Núcleo app pairing codes refuses the request, and nucleoctl says to update it; the app can still pair by approval from the Devices page. The Control UI's Devices page shows the same QR code under Núcleo app, so pairing needs no CLI.

### Update and roll back

```
$ nucleoctl update
nucleoctl update will:
  1. Pull ghcr.io/azuretek/nucleo-gateway:0.0.1-dev.138 (from 0.0.1-dev.137 to 0.0.1-dev.138)
  2. Stop nucleo-gateway; the gateway is down from here until the new one is ready
  3. Copy the state volume nucleo-state into nucleo-state-previous while it is stopped
  4. Keep the old container as nucleo-gateway-previous, stopped, for rollback
  5. Create nucleo-gateway from ghcr.io/azuretek/nucleo-gateway:0.0.1-dev.138 with every setting of the old container: environment, mounts, networks, ports, limits and restart policy
  6. Start it, wait up to 15 minutes for it to report ready on /readyz (a channel already failing on the old one does not hold it), then check its version and that it answers, and that it stays ready for 30 seconds
  7. If it fails, roll back by itself: the old container and the state as it was before the update
Nothing has changed. Run it again with --apply to update.
```

`update` moves to the newest release, the one `--version` names, or any image `--image` names; an image built on this machine is used as it is rather than pulled. It refuses the release already running unless `--env-file` gives it a new environment, and an older one unless you pass `--allow-downgrade`. The new container gets every setting of the old one with only the image changed, while settings the old image supplied (its environment, command and health check) come from the new image.

Before it changes anything, `update` reads the gateway's lock files and refuses if one was written before the running gateway started. No process renews such a lock, and a new gateway can refuse to start on it when it cannot prove the process that wrote it is gone. `docker exec nucleo-gateway node dist/index.js gateway recover-lock` inspects the lock and says how to clear it.

It keeps one generation for rollback: the old container, stopped, and a copy of the state taken while the gateway was stopped. The copy needs as much free disk as the state itself. The next update replaces them.

`update` admits the new version when the gateway itself says it is ready, not merely alive. The image's Docker health check asks `/healthz`, which answers as soon as the gateway listens; `update` asks `/readyz` from inside the container, which stays `503` until startup has finished: the databases are open, plugins are loaded, chat can be sent and every channel has connected. It asks on the port the gateway's lock records, falling back to `OPENCLAW_GATEWAY_PORT` and then the container's published port, and over TLS when the gateway serves TLS. A good release is admitted as soon as it is ready, without waiting for Docker's first health interval. A channel that was already failing on the old gateway before the update does not hold the new one, since the release did not cause it; a channel that only the new version fails does. A release without `/readyz` is admitted on its Docker health check, as before.

Once it is ready, `update` keeps checking `/readyz` and the container for a short soak (`--soak`, 30 seconds by default, `0` to skip) before it recreates the sidecars and reports success, so a release that falls over just after it came up is caught too.

If the new container stops, Docker calls it unhealthy, it is not ready by `--health-deadline` (900 seconds by default; a first start can be slow while the gateway checks its database), or it stops being ready during the soak, `update` rolls back by itself and exits `1`. Its error, and a detached run's log, name the check that failed, what `/readyz` last said, and the new container's last log lines, read before the rollback removes it. Pass `--no-rollback` to leave a failed update in place for inspection. `env set`, `env unset` and `update --spec` wait the same way; `rollback` waits for the old version's core to be ready, without holding it on a channel.

`nucleoctl rollback --apply` returns to the old container and puts the state back as it was before the update, so anything changed since is lost. It also finishes an update that was interrupted partway, for example by Ctrl-C.

Containers that run in the gateway's network namespace (Docker's `network_mode: container:` or Compose's `network_mode: service:`), such as a socket proxy, lose their network whenever the gateway restarts. `update` and `rollback` recreate them after the gateway is ready, so they join the container running now.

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

### iMessage through Cuate

[Cuate](https://github.com/azuretek/cuate)'s server runs on a Mac signed in to Messages, and Núcleo's iMessage channel can use it as its transport: the gateway reads and sends through the server's API and hears new messages, edits and reactions through a hook the server delivers to it. `nucleoctl cuate` sets that up from the machine that runs the gateway, reaching the Mac over ssh. It never does Cuate's work itself: every change on the Mac is one of Cuate's own commands, and everything it reports about the server is what Cuate's own commands say.

Every `cuate` command prints its plan and changes nothing unless you pass `--apply`. None of them restarts the gateway unless you pass `--restart`; each says whether a restart is needed. A gateway applies a channel change by itself unless its `gateway.reload.mode` is `off`.

What you need first: ssh from this machine to the Mac without a password prompt (`ssh user@mac true` works), the Mac and the gateway on one tailnet, the gateway published there over https (`tailscale serve`, see Remote access), and a Cuate release whose tokens have the `agent` scope. Cuate delivers to the gateway's receiver at `POST /webhooks/imessage/cuate` on the address `--gateway-url` names. The receiver accepts deliveries only from tailnet or loopback addresses, so that address must be the gateway's origin on the tailnet (a `.ts.net` name, or an address in `100.64.0.0/10` or `fd7a:115c:a1e0::/48`) or on loopback. Anything else is refused before a change is made, and the error says why. See [Núcleo's Cuate transport](https://github.com/azuretek/nucleo/blob/main/docs/channels/imessage/cuate.md).

#### Adopt the Cuate server you already run

When the Mac already runs a Cuate server, `nucleoctl cuate adopt` takes it as it is. It finds the server's LaunchAgent, then reads its version, health (`doctor`), sending switch, update settings and tailnet address with Cuate's own commands. It never reinstalls, moves, updates or restarts the server, and never changes its data folder, its tokens, its hooks, its sending switch or its automatic updates. What it adds is one token and one hook, both Núcleo's own.

The token has the `agent` scope, so it reads and sends only in the chats `--allow` names, and the hook is bound to that token's allowlist with `hooks add ... --allowlist-of <token id>`, using the id Cuate prints when it hands the token over. The hook then delivers only events from those chats: an event that names no chat is never delivered to it, and once the token is revoked it delivers nothing. Name each chat with `--allow` as Cuate reads it (a chat id such as `chat:42`, a phone number in international form, or an email address), comma-separated or repeated; nucleoctl hands them to Cuate's `token create --allow` as one comma-separated list, and refuses an empty entry before it asks the Mac anything.

```
$ nucleoctl cuate adopt --host robin@mac --gateway-url https://gateway.example.ts.net --allow chat-a,chat-b
Cuate server com.azuretek.cuate.server on robin@mac
  Code       ~/Library/Application Support/cuate-server-install/current/server/src/main.js
  Data       ~/Library/Application Support/cuate-server
  Version    0.4.2-dev.7 (abc1234)
  Running    yes, answering on 127.0.0.1:7447: yes
  Sending    on
  Updates    installed release 0.4.2-dev.7, automatic updates on
  Tailnet    https://mac.example.ts.net
  Doctor     passed
nucleoctl cuate connect will:
  1. Create a Cuate token with the agent scope for chat-a,chat-b and hand it on standard input straight into nucleo-gateway's secret store as CUATE_TOKEN, never printed: node .../main.js token create --scope agent --name nucleo-nucleo-gateway --allow chat-a,chat-b --data ... -- cat
  2. Add the hook nucleo-nucleo-gateway for message.new,message.edited,reaction, bound to the new token's allowlist so it delivers only events from those chats, delivering to https://gateway.example.ts.net/webhooks/imessage/cuate, and move its secret and key straight into the secret store as CUATE_HOOK_SECRET and CUATE_HOOK_KEY (TOKEN_ID is the id token create prints): node .../main.js hooks add nucleo-nucleo-gateway https://gateway.example.ts.net/webhooks/imessage/cuate --events message.new,message.edited,reaction --allowlist-of TOKEN_ID --data ...
  3. Copy nucleo-gateway's config to .../.openclaw/openclaw.json.nucleoctl-20261229T183000Z.bak
  4. Merge into nucleo-gateway's config, keeping every other setting: {"channels":{"imessage":{"cuate":{...},"transport":"cuate"}}}
  5. Send one test delivery from Cuate to nucleo-gateway: node .../main.js hooks test nucleo-nucleo-gateway --event message.new --data ...
  6. Leave the Cuate server as it runs: its version, data folder, sending switch, update settings, tokens and other hooks stay as they are
No restart is needed: nucleo-gateway applies a channel change by itself.
Nothing has changed. Run it again with --apply to connect.

$ nucleoctl cuate adopt --host robin@mac --gateway-url https://gateway.example.ts.net --allow chat-a,chat-b --apply
...
hook nucleo-nucleo-gateway accepted the test delivery: status 200 after 1 attempt

Connected: nucleo-gateway uses the Cuate server on robin@mac as its iMessage transport. The server runs as it did.
```

`adopt` and `connect` are one command under two names: both find the server that runs and connect to it, so `connect` is the word to use after `install` and `adopt` for a server you had already. When the Mac runs more than one Cuate server, pick one with `--data DIR` or `--install-root ROOT`. `--url` names the server's https address when it is not published on its tailnet; `--gateway` picks the gateway container when there is more than one.

It refuses, and changes nothing, when:

- the server is not running and answering, or `doctor` fails: it says what Cuate said, and leaves fixing it to you;
- `--gateway-url` is not a tailnet or loopback origin: Cuate would deliver there, and the receiver would turn every delivery away;
- the server is too old for Núcleo: it has no `agent` token scope, cannot limit a token to an allowlist, cannot bind a hook to a token's allowlist (`hooks add --allowlist-of`, from azuretek/cuate#553; an older `hooks add` ignores the option and would add a hook that hears every chat, so nucleoctl reads the server's `help` rather than trying it), or does not send `message.new`, `message.edited` and `reaction`. It names the release needed and the Cuate command that would update the server (`service update --release` for an installed release, `service update` for a checkout), and does not run it. It never falls back to a token with the broader `device` scope;
- the gateway already has a `channels.imessage.cuate` block, secret store entries called `CUATE_TOKEN`, `CUATE_HOOK_SECRET` or `CUATE_HOOK_KEY` (or, with `--secret-provider` naming a store provider, the ids it would write), or is already connected; or the server already has a hook by the name it would add.

How the secrets move: Cuate's `token create ... -- cat` hands the new token to `cat` on its standard input, so it comes back over ssh's standard output only; `hooks add` shows the hook's secret and encryption key once, on standard output. The secret is stored as it is, one per line, and the key as Cuate prints it after `key`, `<kid> <key>`, which is the form the gateway's receiver reads. nucleoctl reads each from there and writes it straight into the gateway's secret store on standard input. None of them is in a command line, a log, nucleoctl's output, the gateway's config or a file on disk; the config holds only references to the store (`{ source: "store", provider: "default", id: "CUATE_TOKEN" }`). If any step after the token fails, the run takes back what it made: the store entries, the hook and the token.

The merge sets `channels.imessage.transport` to `cuate` and adds `channels.imessage.cuate` with `url`, `tokenRef`, `hook.secretRef`, `hook.keyRef` and `catchUp: true`, through the gateway's own `config patch`, so every other setting stays. The config as it was is copied beside it first, as `openclaw.json.nucleoctl-<UTC time>.bak`. What `connect` made (no secret) is kept in nucleoctl's state folder under `cuate/<gateway>.json`, for `status` and `disconnect`.

#### Keep the secrets in another of the gateway's secret providers

`--secret-provider ALIAS` writes the token, the hook secret and the key through one of the gateway's own secret providers, `secrets.providers.ALIAS` in its config, instead of its secret store. A provider backed by a plugin, such as Núcleo's bundled `onepassword`, keeps them in that plugin's vault, so they sit beside the gateway's other credentials and nucleoctl is not tied to any one vault: the gateway chooses where each goes, and nucleoctl only names the provider. Each value goes from Cuate's standard output to the gateway's `secrets put --provider ALIAS ID` on its standard input, and never into an argument, nucleoctl's output, a log or a file. The config's references name the same provider, `{ source: "exec", provider: "onepassword", id: "Vault/cuate-gateway/CUATE_TOKEN" }` and so on, with the source the gateway's config gives the provider.

`--secret-id-prefix PREFIX` is put before each name to make its id there. For `onepassword` an id is `<vault>/<item>/<field>`, so `--secret-id-prefix Vault/cuate-gateway/` keeps all three as fields of one item, `cuate-gateway`, in the vault `Vault`; the plugin creates the item the first time and replaces those fields on an existing one. An id cannot hold a space, so name the item without one.

```
$ nucleoctl cuate adopt --host robin@mac --gateway-url https://gateway.example.ts.net --allow chat-a,chat-b \
    --secret-provider onepassword --secret-id-prefix Vault/cuate-gateway/
...
  1. Create a Cuate token with the agent scope for chat-a,chat-b and hand it on standard input straight into nucleo-gateway's secret provider onepassword through its secrets put, which creates or replaces each as Vault/cuate-gateway/CUATE_TOKEN, never printed: ...
```

It refuses, before anything is made, when the gateway's config has no provider by that name; when the provider is one the gateway reads but cannot write (`env`, `file`, or an `exec` provider with its own command and no `write` command beside it); or when the gateway's Núcleo has no `secrets put`, naming the release that has it. An `exec` provider with its own command is written through the `write: { command, args }` entry it declares, which Núcleo 0.0.1-dev.191 and later run, so nucleoctl refuses one on a gateway whose release is older or unknown, naming that release. Without `--secret-provider` nothing changes: the three go into the gateway's secret store and the references are `{ source: "store", provider: "default", ... }`, as before.

A vault's entries cannot be listed or removed from here. So nucleoctl does not check for an existing entry first (pick a prefix nothing else uses), a failed run revokes the token and removes the hook but leaves what it already wrote, which opens nothing once the token is revoked, and `disconnect` leaves the three in the vault and says so. `status` names where they are without reading them back; the gateway's own channel status shows whether they resolve. A store provider other than the default is the store all the same, so there `disconnect` removes the entries as it does by default.

#### Install a new Cuate server

On a Mac with no Cuate server yet, `nucleoctl cuate install` runs Cuate's setup with its own commands: a checkout (`--checkout`, `~/cuate` by default) cloned and its dependency installed when there is none, `init`, `doctor`, and `service install`, then `service status`. It stops before `service install` when `doctor` fails, and refuses when a Cuate server already runs on the Mac, pointing to `adopt`. The Mac needs what Cuate's [server guide](https://github.com/azuretek/cuate/blob/main/docs/SERVER.md) names: macOS 14 or newer signed in to Messages, Node 22.13 or newer, pnpm, git and the `imsg` engine, and Full Disk Access for the program that starts the server. Commands run in the Mac user's login shell, so they find what the profile puts on PATH.

```
$ nucleoctl cuate install --host robin@mac --release --tailscale
$ nucleoctl cuate install --host robin@mac --release --tailscale --apply
$ nucleoctl cuate connect --host robin@mac --gateway-url https://gateway.example.ts.net --allow chat-a,chat-b --apply
```

`--release` (or `--version V` for one release exactly) runs the server from a verified release under an install root, which updates itself on the dev channel; without it the server runs from the checkout. `--data DIR` and `--install-root ROOT` pass Cuate's own options. `--tailscale` publishes the server on the Mac's tailnet name, which is the address the gateway uses. Sending starts off, as Cuate always starts it: switch it on, on the Mac, with `node <checkout>/server/src/main.js sending on` once reading works.

#### Check and disconnect

```
$ nucleoctl cuate status
$ nucleoctl cuate disconnect
$ nucleoctl cuate disconnect --apply
```

`status` shows the server as Cuate reports it, Núcleo's token and hook there, the gateway's transport and whether its secret store entries are present, and exits `3` when a part is missing. `disconnect` takes back exactly what `connect` made: after a dated backup, the transport goes back to what it was before (unset means the default, `imsg`) and the `cuate` block goes; the three store entries go; and on the Mac Núcleo's hook is removed and its token revoked. The server keeps running as it is, with every other token and hook, whether nucleoctl installed it or adopted it.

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

While Docker's health check still says `starting`, which can last a whole health interval after `update` admitted a release on `/readyz`, `status` asks `/readyz` itself and shows the answer (`running, starting, ready on /readyz`, and `ready` in `--json`). A gateway that says it is ready counts as healthy.

## Commands

| Command | What it does |
|---|---|
| `nucleoctl status` | Shows the running gateway: container state, image and digest, Núcleo version, health, and the state volume |
| `nucleoctl install` | Sets up a home install on Docker and prints the Control UI address |
| `nucleoctl env` | Names the gateway's environment variables, or sets and unsets them by recreating it, with rollback |
| `nucleoctl secret` | Lists, sets, imports and removes entries in the gateway's own secret store, without a restart |
| `nucleoctl spec` | Prints the gateway and its sidecars as a Docker Compose file or Kubernetes manifests, with no value |
| `nucleoctl cuate` | Installs or adopts a Cuate server on a Mac and connects the gateway's iMessage channel to it, over ssh with Cuate's own commands |
| `nucleoctl connect` | Prints a QR code the Núcleo app scans to pair: the gateway's address and a short-lived, single-use pairing code, never the token |
| `nucleoctl token` | Prints the gateway's sign-in token |
| `nucleoctl self-update` | Moves nucleoctl itself to the newest release, or the one `--version` names, checked against the release's `SHA256SUMS` |
| `nucleoctl update` | Moves to a new release, keeping the old one, and rolls back on its own if the new one is not ready |
| `nucleoctl rollback` | Returns to the release and state from before the last update |
| `nucleoctl backup` / `restore` | Writes and restores a consistent copy of the gateway's state |

Every command that changes something prints its plan and changes nothing unless you pass `--apply`.

## How it works

`nucleoctl` does not run Núcleo itself. Núcleo runs as the `nucleo-gateway` container image, and `nucleoctl` manages that container through the Docker API. Commands are written against a runtime interface with Docker as the first backend, so a Kubernetes backend can follow. Installed as `kubectl-nucleo`, the same binary will work as a kubectl plugin (`kubectl nucleo <command>`) once that backend exists.

`nucleoctl` relies on four things from a Núcleo release: the `nucleo-gateway` image name, the image's labels (`org.opencontainers.image.version`, `org.opencontainers.image.revision` and `nucleo.pin`), the image's own Docker health check, and the gateway's `/readyz`. `install` also relies on the image's `node dist/index.js` command line for writing config and checking sign-in. CI installs the second-newest published release on a clean runner, updates it to the newest, rolls it back, and checks each step with `status` and `token`, so a release that changes any of them fails here. It updates to an image that passes its health check and is never ready, and checks that `update` rolls back by itself and says why. It then adopts a gateway Docker Compose made (a local build, its state in a host folder, a private network, a container in its network namespace), updates it to a local build of the newest release, and rolls it back.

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
