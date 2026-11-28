# Building and developing Spout

[Back to README](../README.md)

## Build and Verify

```sh
cargo build --locked --release
./target/release/spout --version
./target/release/spout --help
```

For Studio uploads from a source build, set `SPOUT_STUDIO_BRIDGE_SCRIPT` to the absolute path to `bridge/studio_bridge.py`.

## Project Layout

- `src/runtime/jobs.rs` implements the `jobs` commands. `src/runtime/execution/studio.rs` adapts Studio upload attempts and checkpoints to the queue.
- `src/studio/orchestrator.rs` sequences the Studio wizard. `src/studio/orchestrator/` contains step execution, final submission, and recovery.
- `bridge/studio_bridge.py` is the JSON subprocess entry point. `bridge/studio_runtime.py` manages the Browser Use session and invokes the DOM scripts in `bridge/dom/`.
- `tests/fixtures/studio/` contains the simulated Studio pages and Browser Use shim used by production-bridge tests.

## Design records

See the [architecture decision records](adr/) and [project glossary](../GLOSSARY.md).
