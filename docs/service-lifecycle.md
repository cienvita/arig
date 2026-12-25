# Service lifecycle

Status: implemented for `stop`, `start`, `restart`, `build`, `run` for
oneshots and the crash-restart policy. Watch mode and `--cascade` are not
built. Where the implementation departed from this document, the section
says so.

## Problem

Once a stack is up, the only control arig offers is `arig down`. A developer
who fixes a bug in one service has to restart the whole stack, which throws
away warm state in every other service (database contents, caches, JIT
warmup) and repays the full startup cost. The common dev loop is: find an
issue, fix it, rebuild one service, restart it, keep everything else running.

The controlling side is not only a human at a terminal. Scripts, CI, and
LLM agents (eventually via `arig mcp`) need the same operations, with
machine-readable results and exit codes that carry a verdict.

## Proposal

Every service gets a lifecycle of `build`, `start`, `stop`, controllable
per service over the existing IPC socket:

    arig stop api
    arig start api
    arig restart api            # stop, start
    arig restart --build api    # build, stop, start
    arig build api              # build only

This changes what the supervisor is. Today it computes waves, starts
everything once, and passively records what happens. Per-service control
requires two model changes, described below: a real per-service state
machine, and a distinction between desired and actual state.

## State machine

Each service instance moves through:

    Stopped -> Building -> Starting -> Running(pending|ready) -> Stopping -> Stopped
                                    \-> Failed

`Building` is skipped for services with no build step. `Running` keeps the
existing readiness split: a service is running and pending between start
and its probe passing. Today `status` is a free-form string in
`ServiceSnapshot` and only moves forward; it becomes this enum.

As built, there is no `Failed` state. A build that fails, a spawn that
fails and a probe that gives up are the command's answer to its client,
and the row keeps saying what is true: still running, or still stopped.
A state that outlives the command that produced it would need a rule for
when it clears, and nothing needs one yet. The states are `Starting`,
`Running`, `Stopping`, `Stopped`, `Building` and `Exited`, the last
carrying the runtime's wording for how a service ended. `Building` shows
only for a service that is not running, since one that is stays running
while it builds.

Lifecycle mutations for a given service are serialized through the kernel:
it handles one message at a time, and a command for a service that is being
built, stopped or spawned is refused rather than queued. Two clients issuing
`restart api` and `down` concurrently do not race two starts or interleave
a start with a teardown; `down` wins, abandoning a readiness probe and
waiting out a stop that is already under way.

A start that has spawned and is only watching its probe is the exception.
It holds nothing: the service is up, and the client may well have given up
on its own timeout already, since the probe is bounded by `ready.timeout`
rather than by anything the client said. A command arriving then takes the
service over, and the waiting one is answered with what happened to it.
Every phase carries the identity of the command that started it, so a
completion that arrives after its command is over is dropped rather than
advancing whichever command holds the service by then.

## Desired state vs actual state

"api was stopped on purpose" and "api crashed" are different facts that
look identical to the current tracker. The supervisor records what the
operator asked for (up, stopped) separately from what is true. Everything
downstream keys off this distinction:

* a future crash-restart policy restarts a crashed service but leaves a
  deliberately stopped one alone
* `ps` can render "stopped" without it reading as a failure
* a debugger handoff works: stop the supervised api, run it by hand in the
  foreground, `arig start api` later, and nothing fights the stop

This is not a full reconciler loop. The kernel acts on commands and
records intent; convergence machinery can come later without a remodel.

## Build

There is no build phase today; `command: cargo run` conflates build and
start. A new optional per-service key separates them:

    api:
      build: cargo build
      command: cargo run
      ...

Services without `build:` skip the phase. For the docker runtime, `build:`
later maps to an image build context, as in compose; out of scope for the
first cut.

`restart --build` builds before stopping. A failed build leaves the old
instance running and the command exits non-zero, so a broken edit does not
take a working service down.

`up` runs the same phase for every service before the first wave spawns,
which `--no-build` skips. Up front rather than per wave, for the same reason
`restart --build` builds before it stops: a failure has to be cheap. Nothing
has started, so there is no half-up stack to unwind and the error the user
sees is the build's own rather than whatever the services did meanwhile.

Those builds run concurrently and unordered. `depends_on` is the runtime
graph: it does not say whether one service's build consumes another's
output, and a library that is not a service of its own never appears in it,
so it is neither necessary nor sufficient as a build order. A real build
graph would need declaring separately, and nothing yet needs one.

`up --build-timeout` bounds the stage as a whole. A service's `timeout:` is
opt-in and bounds only its own build, so without a ceiling on the stage a
build that never ends holds startup open indefinitely.

A detaching `up` holds for the stage rather than returning at socket bind, so
the terminal that asked for the stack is the one that hears about a broken
build. Returning earlier made that a race: a build that failed inside the
parent's probe window read as a supervisor that died, and one that failed
after it read as success, leaving the failure for whoever ran `arig wait`
later. Holding also keeps `wait` about readiness, which is what its timeout
is sized for.

## Dependents

Stopping `db` while `api` depends on it touches only `db` by default. The
developer knows what they are doing, and this matches the dev-loop intent.
`ps` marks dependents of a stopped or restarting service so the state is
visible rather than silent. That marking is computed by the client from
the rows it was sent: each row carries its direct dependencies, so the
tracker stays derived from the bus and needs no access to the config.

A `--cascade` flag extends the operation downstream: `stop --cascade db`
stops the dependency closure in reverse wave order, `restart --cascade db`
restarts it and everything downstream in wave order. These are the
one_for_one and rest_for_one strategies from Erlang/OTP supervisors.

## Config reload

The dev loop is not only code edits; it is often an edited env var or
command in arig.yaml. A targeted restart re-reads that service's definition
from the config file, so a restart after editing the yaml picks up the
change. Silently restarting with the stale definition from `up` time is a
trap. Structural edits (changed `depends_on` or `type`, a service that is
gone from the file) are out of scope for restart and are reported as an
error telling the user to bounce the stack.

Re-reading, validating and resolving the readiness probe all happen when
the command is accepted, before the running instance is touched, so a
config that no longer parses or a definition the runtime rejects fails the
command with the old instance still up. A changed `runtime:` is adopted
like any other field.

## Blocking semantics

`arig start` and `arig restart` block until the service's readiness probe
passes and exit non-zero with the reason if it does not, with the same
timeout handling as `arig wait`. Automation wants one call with a verdict,
not a poll loop. `--no-wait` returns after the state transition is
accepted. `arig stop` blocks until the service has stopped, reusing the
existing shutdown hook and timeout machinery.

## Oneshots

`arig run migrate` re-runs a oneshot on demand against the running stack
(schema changed, re-run migrations). Same plumbing, distinct verb, since
"restart" reads wrong for something that is not running.

## Protocol

New `Request` variants: `Stop`, `Start`, `Restart`, `Build`, `Run`, each
carrying a service name and flags. A new CLI against an older detached
supervisor hits the failure mode of issue #40 (opaque parse error on an
unknown op); these verbs ride on whatever fix that issue gets, degrading to
"supervisor too old for this command, restart the stack with the new
binary".

#40 settled on rejecting an unknown request and saying why: the supervisor
answers with the parse error in full, and the client recognises it and
rewords it as a supervisor too old for the verb.

`ServiceSnapshot` grows desired state, a restart counter, and uptime, all
defaulted so an old CLI and an old supervisor stay mutually parseable. Log
sinks reattach across restarts. There is no separate generation id: the
restart counter is what distinguishes consecutive runs, and log lines are
not tagged with it, so a sink cannot yet tell one run's output from the
next.

## Pluggability

Lifecycle rides the microkernel seams rather than becoming a plugin type of
its own. The kernel keeps ownership of the state machine, the verbs, and
ordering; what is pluggable is the execution of each phase and the
observation of transitions:

* Phase execution belongs to the Runtime extension trait. Spawn and stop
  already do (`Runtime::spawn`, `RunningService::begin_stop`/`finish_stop`);
  build joins them as a Runtime method whose default runs `build:` on the
  host shell, so a runtime can later substitute a native build (a docker
  image build) without kernel changes. It returns what to run rather than
  running it, so the kernel keeps the log plumbing and the timeout in one
  place and a runtime that overrides it inherits both.
* Transitions are bus events, and the bus is the observation surface. Log
  sinks consume it today; `arig mcp` and external plugins subscribe to the
  same stream. Plugins observe state and request transitions; they never own
  states or add their own.
* Named but not built: pre/post phase hooks as an extension trait, and
  plugin-defined verbs once the external plugin protocol exists.

## Out of scope, enabled later

* watch mode (file changes trigger build+restart): pure composition once
  the verbs exist
* crash-restart policy: built, as `restart: never | on-failure | always`
  with a wait that doubles from 200ms to 30s. It departs from the note
  here in having no intensity limit: a crash loop retries indefinitely.
* partial up (`arig up api` starting a subset plus its dependency
  closure): same DAG walk and verbs
* `arig mcp`: these verbs are the tool surface it would expose

## Sequencing

1. Per-service state machine and desired state in the tracker. Done.
2. `stop`, `start`, `restart` over IPC, blocking until ready. Done.
3. `build:` config key, `arig build`, `restart --build`, and `up` building
   before it starts anything. Done.
4. `run` for oneshots. Done.
5. Crash policy: done. Watch mode and partial up remain, as separate
   efforts.

An unexpected exit still takes the whole stack down unless the service has
a `restart:` policy that covers it. Telling a crash apart from a deliberate
stop is what desired state is for: `arig stop` on a service waiting to be
restarted calls the restart off.

Step 1 builds on the microkernel architecture delivered under issue #29:
the event bus and the `RunningService` stop seam are the primitives these
verbs consume. Per-service lifecycle is the first real consumer of that
architecture beyond `up`/`down`.

## Prior art

* docker compose: per-service `stop`/`start`/`restart`/`build`, `--no-deps`;
  the closest UX match. Its `up` is overloaded; explicit verbs avoid that.
* supervisord: the closest architecture match. Long-lived supervisor,
  per-program state machine (STOPPED/STARTING/RUNNING/BACKOFF/FATAL),
  control socket.
* systemd: per-unit verbs, dependency propagation, `daemon-reload` as the
  explicit config-refresh answer.
* Erlang/OTP: restart strategy vocabulary (one_for_one, rest_for_one) and
  restart intensity limits.
* Kubernetes: desired-state reconciliation, `kubectl rollout restart`.
  Relevant since emitting k8s manifests is arig's stated end goal.
* Tilt, Skaffold, process-compose, overmind: dev-loop tools built around
  rebuilding and restarting one resource at a time.
