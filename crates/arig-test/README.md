# arig-test

[![stability: experimental](https://img.shields.io/badge/stability-experimental-orange)](https://github.com/cienvita/.github/blob/main/STABILITY.md)
[![crates.io](https://img.shields.io/crates/v/arig-test.svg)](https://crates.io/crates/arig-test)
[![docs.rs](https://img.shields.io/docsrs/arig-test)](https://docs.rs/arig-test)
[![license](https://img.shields.io/crates/l/arig-test.svg)](https://github.com/cienvita/arig#license)

> **Experimental.** This project is an experiment. Do not rely on it in
> production or for any other work that matters: it may have serious bugs
> and can change in incompatible ways at any time. See the
> [stability stages](https://github.com/cienvita/.github/blob/main/STABILITY.md).

Run an [arig](https://github.com/cienvita/arig) stack for the length of a Rust
test: the databases, services and one-off jobs in an `arig.yaml`, started
before the test and stopped after it.

```toml
[dev-dependencies]
arig-test = "0.1"
```

`up` builds and starts the stack, and returns once it is ready. The stack is
stopped when it goes out of scope, also when the test panics:

```rust,no_run
let stack = arig_test::Stack::from_file("arig.yaml").up().unwrap();
let db = stack.address("db").unwrap();
let conn = std::net::TcpStream::connect(db.to_string()).unwrap();
```

The stack is run by the test process itself, so the `arig` command does not
have to be installed. Where it is, `arig ps` and `arig logs` work on the stack
of a test like on any other, from the directory of the config. How to write an
`arig.yaml` is in [arig's README](https://github.com/cienvita/arig#readme).

## Sharing a stack

A directory has one stack at a time. Tests of one binary that bring up the
same one take turns, by waiting in `up`. To bring it up once for all of them,
keep it in a static; it is stopped when the process exits:

```rust,no_run
use arig_test::Stack;
use std::sync::LazyLock;

static STACK: LazyLock<Stack> =
    LazyLock::new(|| Stack::from_file("arig.yaml").up().unwrap());
```

A stack that another process has up in that directory is an error, and is left
alone.

## What stops a stack

Dropping it, the process exiting, and Ctrl+C or SIGTERM, for which handlers
are installed unless `without_signal_handlers` is used. Nothing can be done
about SIGKILL, or an abort: the services are left running then, and have to be
stopped by hand.

## Async tests

Every call blocks its thread, and may be made from an async test. The stack
runs on threads of its own, so it does not need the test's.

## License

Licensed under either of MIT or Apache-2.0, at your option.

## AI usage

Much of this was written by AI models under human direction, see
[AI usage](https://github.com/cienvita/arig#ai-usage) in arig's README.
