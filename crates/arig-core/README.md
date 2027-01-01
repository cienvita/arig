# arig-core

[![stability: experimental](https://img.shields.io/badge/stability-experimental-orange)](https://github.com/cienvita/.github/blob/main/STABILITY.md)
[![crates.io](https://img.shields.io/crates/v/arig-core.svg)](https://crates.io/crates/arig-core)
[![docs.rs](https://img.shields.io/docsrs/arig-core)](https://docs.rs/arig-core)
[![license](https://img.shields.io/crates/l/arig-core.svg)](https://github.com/cienvita/arig#license)

> **Experimental.** This project is an experiment. Do not rely on it in
> production or for any other work that matters: it may have serious bugs
> and can change in incompatible ways at any time. See the
> [stability stages](https://github.com/cienvita/.github/blob/main/STABILITY.md).

The supervisor, config and client behind [arig](https://github.com/cienvita/arig),
a polyglot service orchestrator.

This is an internal crate, published because the other two depend on it. Its
API changes with what they need. To run a stack, use the `arig` command; to run
one in a Rust test, use
[`arig-test`](https://github.com/cienvita/arig/tree/main/crates/arig-test).

Licensed under either of MIT or Apache-2.0, at your option. Much of it was
written by AI models under human direction, see
[AI usage](https://github.com/cienvita/arig#ai-usage).
