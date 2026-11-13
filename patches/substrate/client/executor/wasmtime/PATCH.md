# Patch: sc-executor-wasmtime

**Upstream crate**: `sc-executor-wasmtime` 0.43.0 from `polkadot-sdk` branch `polkadot-stable2512`
(the crates.io package; `Cargo.toml` is its `Cargo.toml.orig`)

## Why patched

zkVerify validators import the blocks coming from the network with a wall-clock deadline on the
calls into the runtime (`relay-node/service/src/import_deadline`), so that a block whose
execution never ends (e.g. an infinite loop in a verifier) can't halt the node. Upstream has no
way to interrupt a running call: this patch adds one, based on wasmtime epoch interruption.

It's opt-in and process-wide: until `deadline::enable()` is called, the engines are configured
and behave exactly as upstream (the PVF workers and the proof pre-check worker never call it).

## Changes from upstream

### Cargo.toml
- Removed the dev-dependencies of the upstream tests (`cargo_metadata`, `codec`, `paste`,
  `sc-runtime-test`, `sp-io`, `tempfile`): `sc-runtime-test` is not available outside the
  polkadot-sdk repository. `wat` is kept for the tests of the new module.

### src/lib.rs
- Added the public `deadline` module.
- Removed `mod tests` (the upstream tests need `sc-runtime-test`). `src/tests.rs`,
  `src/test-guard-page-skip.wat` and `build.rs` (whose `build_profile` cfg only the tests use)
  are kept unchanged to stay close to upstream, but they are not compiled.

### src/deadline.rs (new)
- `enable()`: compile the engines created from then on with epoch interruption, and start the
  watchdog thread that ticks an engine when a deadline expires.
- `Scope::enter(deadline)`: the calls made by the current thread while the scope lives trap
  after `deadline`.
- `Scope::expired()`: a call made inside the scope was interrupted. Each scope has its own
  flag: a nested scope doesn't report to the outer one.
- `configure()`: sets the epoch deadline of a new store: a callback that traps once the
  wall-clock deadline is past (other deadlines can tick the engine earlier), or a deadline that
  is never reached outside a scope.

### src/runtime.rs
- `common_config`: `config.epoch_interruption(deadline::enabled())`.

### src/instance_wrapper.rs
- `InstanceWrapper::new`: calls `deadline::configure` on the new store, before instantiation.

## Notes

- Only wasm code is interrupted: a host function runs to completion and the call traps when it
  returns to wasm.
- The deadline is not deterministic: it must never decide whether a block is valid.
- The runtimes compiled before `enable()` can't be interrupted, so the node's service builder
  calls it before creating the client.
