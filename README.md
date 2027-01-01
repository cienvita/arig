# arig

[![stability: experimental](https://img.shields.io/badge/stability-experimental-orange)](https://github.com/cienvita/.github/blob/main/STABILITY.md)
[![crates.io](https://img.shields.io/crates/v/arig.svg)](https://crates.io/crates/arig)
[![release](https://img.shields.io/github/v/release/cienvita/arig)](https://github.com/cienvita/arig/releases/latest)
[![ci](https://github.com/cienvita/arig/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/cienvita/arig/actions/workflows/ci.yml)
[![license](https://img.shields.io/crates/l/arig.svg)](#license)

> **Experimental.** This project is an experiment. Do not rely on it in
> production or for any other work that matters: it may have serious bugs
> and can change in incompatible ways at any time. See the
> [stability stages](https://github.com/cienvita/.github/blob/main/STABILITY.md).

A polyglot service orchestrator. Reads a YAML file describing a set of
services with their commands and dependencies, then builds and runs them
locally with the right startup ordering.

Early development: the config format and the commands may still change. The
eventual goal is one tool that runs services from source for local dev, and
emits Kubernetes/Helm manifests for the same config.

## Install

Linux and macOS, to `~/.local/bin`:

    curl -fsSL https://raw.githubusercontent.com/cienvita/arig/main/install.sh | sh

Windows, to `%LOCALAPPDATA%\Programs\arig`, which is added to the user
`PATH`:

    irm https://raw.githubusercontent.com/cienvita/arig/main/install.ps1 | iex

Set `ARIG_INSTALL_DIR` to install somewhere else. Binaries are also on the
[releases page](https://github.com/cienvita/arig/releases), for Linux
(x86_64, aarch64; static), macOS (x86_64, aarch64) and Windows (x86_64).

To replace the binary with the latest release:

    arig update

To build from source:

    cargo install arig

`arig update` replaces the binary with a prebuilt one, however it was
installed. To stay with cargo, run `cargo install arig` again instead.

## Usage

    arig up

Reads `arig.yaml` in the current directory. Example:

    services:
      db:
        runtime: docker
        image: postgres:16
        ports: ["5432:5432"]
        env:
          POSTGRES_PASSWORD: dev
        ready:
          command: docker exec arig-db pg_isready -h 127.0.0.1

      migrate:
        command: ./scripts/migrate.sh
        type: oneshot
        depends_on: [db]

      api:
        build: cargo build
        command: cargo run
        working_dir: ./api
        depends_on: [migrate]

A `ready:` block holds a service's dependents back until it passes. `tcp:`
passes once the address accepts a connection. `http:` passes once a GET on
the URL answers with a status from 200 to 399; plain `http://` only.
`command:` passes once the command exits 0. A block takes one of the three.
`timeout:` (default 1m) is how long to keep retrying before the start fails.

    api:
      command: cargo run
      ready:
        http: http://127.0.0.1:8080/healthz
        timeout: 30s

A published container port accepts connections before the server behind it
does, so `command:` with the server's own client is the better check there.
It runs on the host through the system shell, in the service's `working_dir`
with its `env`, whatever the runtime. A run still going after 10s is killed,
along with what it started, and counts as a failed attempt.

An `env:` value can refer to where another service is reached, with
`${name.host}` and `${name.port}`:

    api:
      command: cargo run
      depends_on: [db]
      env:
        DATABASE_URL: postgres://${db.host}:${db.port}/app

The address is what the named service already declares: the target of its
`ready.tcp` or `ready.http`, or failing that the host side of its first
`ports:` entry on `127.0.0.1`. It is the address as seen from the host arig
runs on. A reference to a service that does not exist, or that declares no
address, fails when the config is loaded. Braces that do not hold a
`name.field`, `${HOME}` for one, are left alone, and `$${db.port}` writes a
reference out literally. `arig env <service>` prints a service's `env:` with
the references resolved.

A long-running service that exits by itself once the stack is up takes the
rest of the stack down, unless it has a `restart:` policy. `on-failure`
starts it again after a non-zero exit, `always` after any exit; the default
is `never`. The wait before a restart starts at 200ms and doubles each time
the service exits again, up to 30s, and resets once an instance has stayed up
for a minute. The rest of the stack is left running meanwhile, dependents
included. `arig stop` on a service that is waiting to restart calls the
restart off. A service that exits while the stack is still coming up fails
the startup whatever its policy.

    worker:
      command: ./worker
      restart: on-failure

## Commands

`arig up` runs every service's `build:` before the first service starts, then
brings the stack up. Building up front is what makes a failure cheap: nothing
has started, so `up` fails with the build's own output and there is no
half-up stack to tear down. Every failing build is reported, not just the
first.

Builds run concurrently and in no particular order. `depends_on` is the
runtime graph and says nothing about whether one service's build consumes
another's output, so arig does not order builds by it.

`--no-build` skips the stage. `--build-timeout` (default 10m) bounds the
stage as a whole, so a build with no `timeout:` of its own cannot hold
startup open indefinitely; a service's own `timeout:` still bounds its
individual build.

`arig up -d` runs the supervisor in the background. It returns once every
build has finished, which is before any service has started: a broken build
fails in the terminal that asked for the stack, with the build's own output
in the supervisor log, rather than surfacing only to whoever runs
`arig wait` later.

`arig up -d --wait` goes on to hold until the stack is ready, and fails for
the reasons `arig wait` does. It has no time limit of its own: a probe gives
up after its `timeout:` and so does a oneshot that has one, and either ends
the wait. `--wait-timeout` adds a limit, counted from the end of the build
stage, for what those do not cover, such as pulling an image. Reaching it
fails the command and leaves the stack up.

`arig wait` blocks until every wave is up and every readiness probe has
passed, then exits 0. It exits non-zero, reporting why, if a build fails, a
probe never passes, a oneshot fails, a service exits while the stack is still
coming up, or the timeout (`--timeout`, default 2m) elapses first. `up -d`
has already held for the build stage by the time this runs, so the default is
sized for readiness alone; a `wait` issued while a stack is still building
covers that stage too, and needs a timeout to match.

`arig ps` lists what the supervisor is tracking. `STATUS` reports the process,
`READY` reports the probe: a service is `running` and `pending` between
starting and passing its probe, and `-` when no probe gates it. `DESIRED`
reports what was asked for, so a service stopped on purpose reads differently
from one that died. `RESTARTS`, `UPTIME` and `NOTE` appear when there is
something to say; `NOTE` marks a row whose dependency is no longer running.

A oneshot that has run stays in the table as `completed`, or with its exit
status if it failed. `ps` also says which config file the stack was started
from, on stderr, since two config files in one directory share a supervisor.

`arig down` stops everything. `--timeout` (default 2m) is how long to wait for
that, and needs to be longer than the slowest `shutdown:` hook. Reaching it
fails the command; the stack goes on stopping.

`arig run <service>` runs a oneshot again against the stack that is up, and
returns once it has exited, non-zero if it failed. Its output goes to the
logs, where `arig logs <service>` reads it. Its definition is re-read from
the config file. Nothing checks that what it depends on is running.

`arig status <service>` prints that service's row of `ps`.

`arig logs <service>` prints what the service wrote in the most recent
session, read from the log files, so it also works once the stack is down.
Without a service it prints arig's own log: what was built, started and
stopped, and why. `-n N` prints the last N lines and `-f` keeps printing as
more arrives.

`--format json` makes the commands that talk to a running supervisor (`ps`,
`status`, `wait`, `down`, `stop`, `start`, `restart`, `build`, `run`) print
one JSON object on stdout instead of text: `{"ok":true}`, with a `services`
array for `ps` and `status` and the `config` path for `ps`, or
`{"ok":false,"error":"..."}` and a non-zero exit on failure.

A `wait` that fails also has `failed`, naming each service responsible and
the phase it was in, or was still in when the timeout ran out:

    {"ok":false,"error":"...","failed":[{"service":"db","phase":"ready"}]}

`build` is its `build:` command, `start` is spawning it, `run` is a oneshot
that failed or a service that exited too soon, and `ready` is its probe. It is
left out when no service in particular is to blame.

`arig stop <service>` stops one service and leaves the rest running. It returns
once the service is actually gone.

`arig start <service>` starts one that is not running and returns once its
readiness probe passes, non-zero with the reason if it does not. A probe that
gives up fails the command but leaves the process running. `--no-wait` returns
as soon as it has spawned.

`arig restart <service>` is stop then start, and degrades to a start for a
service that is already stopped. Both it and `start` re-read the service's
definition from the config file, so an edited command or env var takes effect.
An edit to `depends_on` or `type` is refused: the startup order was computed
when the stack came up. A definition that does not validate fails the command
before anything is stopped.

`arig build <service>` runs the service's `build:` command while it keeps
running. `arig restart --build <service>` builds first and leaves the running
instance alone if the build fails.

Lifecycle commands take `--timeout` (default 2m), and are refused while the
stack is still starting. One command per service at a time: while a service is
being built, stopped or spawned, a second command for it is refused rather than
queued. A start that has spawned and is only waiting on its readiness probe is
not holding the service, so a command arriving then takes it over and the
waiting one reports that it was superseded.

## Runtimes

`runtime:` picks what runs a service. It defaults to `process`.

`process` runs `command` through the system shell.

`docker` runs `image` as a container on the local daemon, named
`arig-<service>`. `ports` publishes to the host as `host:container`, or a bare
port for both. `env` becomes the container's environment. `command` overrides
the image's command and is split on whitespace, since a container takes an
argv rather than a shell line. Containers are removed when the service stops,
and one left behind by an earlier run is replaced rather than treated as a
conflict. The name does not include the workspace, so two stacks that each
have a `db` container cannot be up at once: the second replaces the first's. Ports are published on all the
host's interfaces, as `docker run -p` does.

## In Rust tests

[`arig-test`](https://github.com/cienvita/arig/tree/main/crates/arig-test) runs a stack for the length of a
test, without needing the `arig` command:

    let stack = arig_test::Stack::from_file("arig.yaml").up().unwrap();
    let db = stack.address("db").unwrap();

## Editor integration

A JSON schema for `arig.yaml` is checked in at `arig.schema.json`. With the
YAML language server installed, add a directive at the top of your config:

    # yaml-language-server: $schema=https://raw.githubusercontent.com/cienvita/arig/main/arig.schema.json

To match the schema to your installed binary instead, generate it locally:

    arig schema > arig.schema.json
    # yaml-language-server: $schema=./arig.schema.json

## Todo

Near-term:
- [x] `-C dir` flag (chdir before reading config)
- [x] Resolve `working_dir` against the yaml file's directory
- [x] TCP health checks with readiness gating
- [x] HTTP health checks
- [x] Command health checks
- [ ] Template rendering for `.arig/templates` -> `.arig/generated`
- [x] Env references to other services, `${name.host}` and `${name.port}`

Command surface:
- [x] Implement `arig down`
- [x] `--format json` structured output
- [x] Single-service `stop`, `start`, `restart`, `build`, see
      [docs/service-lifecycle.md](https://github.com/cienvita/arig/blob/main/docs/service-lifecycle.md)
- [x] Single-service `status`, `logs`
- [x] Single-service `env`
- [x] Crash-restart policy
- [x] `arig run` for oneshots
- [ ] Watch mode

Plugin platform:
- [x] Docker runtime via bollard
- [ ] Build backends behind `Runtime::build`, starting with a native docker
      image build
- [ ] Helm/k8s publish plugins
- [ ] External plugin protocol
- [ ] `arig mcp` server

## License

Dual-licensed under either of MIT or Apache-2.0, at your option.

## Development

A cargo workspace of three crates, under `crates/`:

- `arig`: the command, and `arig update`
- `arig-core`: the config, the supervisor and the client. Its API follows what
  the other two need and is not stable.
- `arig-test`: the helper for tests above

Each has a version of its own, and is on crates.io. Pushing a `v*` tag
releases `arig`: it builds the binaries, then publishes to crates.io each of
the three crates whose version is not there yet. `arig-core` and `arig-test`
have no GitHub release of their own: `arig update` and the installers take the
latest release of this repository to be the command.

## AI usage

Much of arig was written by AI models, Anthropic's Claude Fable and Claude
Opus, using Claude Code, under human direction. A person sets the goals, makes
the decisions and is responsible for the result. It is tested with unit and
integration tests on Linux, macOS and Windows.
