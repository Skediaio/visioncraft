# VisionCraft

Real-time visualisation of designs: load or draw a house or garden, add materials, plants and
lights from an open-source library, and walk through it. Browser first (WebGPU), desktop second.
Reads 3dcraft (`.3dcraft`) designs; other CAD sources may follow.

## Who does what

- **Fable orchestrates.** The main session plans, writes shared scaffolding, briefs agents,
  verifies their results and reports. It does not do bulk work itself.
- **Sonnet and Haiku agents do bulk work:** implementation, builds, test runs, file surveys,
  asset ingestion.
- **Opus agents do thinking work:** design questions, API discovery in unfamiliar code,
  rendering maths, reviews.
- Agents working in parallel each own their directories. Only the orchestrator edits shared
  files (the root `Cargo.toml`, this file).

## Build server

- The default build server is the build server (<host-ip>, user `<user>`, SSH alias
  the build server): 32 cores, much RAM. Run heavy builds and test runs there
  (`cargo build`, `cargo clippy`, `cargo test`, the wasm32 build) rather than on `the local machine`, the local machine the agents run on (8 cores, Intel Iris Xe).
- Reach it with `ssh the build server; the `HostKeyAlias` in the SSH config means the bare IP fails
  host key verification.
- Run cargo there with `the build script -C <worktree> -- '<command>'` (or `--pool`, `--bg` for long
  runs): it syncs the checkout and keeps build output off the root disk. Never rsync a tree to a
  directory of your own and build there: the root disk  is shared by every lane and a
  workspace target fills it (34 GB on 2026-12-03). Pass `CARGO_TARGET_DIR=<build-dir>` as an env
  prefix inside the one quoted command, never through `bash -c '...'`, and remove what a run leaves
  once it is done.
- The server has no GPU: wgpu falls back to a software adapter there, so the pixel references in
  `crates/visioncraft-render/tests/reference.rs`, the GPU recipe renders
  (`cargo test -p visioncraft-cli --test cli -- --ignored`) and visual check renders run on
  `the local machine`. On the build server, run
  `cargo test --workspace --exclude visioncraft-render && cargo test -p visioncraft-render --lib`.

## Rules

1. Own wgpu renderer. No Bevy, no game engine, no ECS crate.
2. Three layers, dependencies only downwards:
   `apps/visioncraft` (window, HUD) -> `crates/visioncraft-render` (wgpu, no UI) ->
   `crates/visioncraft-core` (headless, no GPU).
3. `unsafe_code = "forbid"` in every crate.
4. Never break the `wasm32-unknown-unknown` build. A milestone is done when it runs in
   Chromium on WebGPU.
5. Same stack and versions as 3dcraft where we overlap: wgpu, eframe/egui, WGSL.
6. Clean room: work only from public specifications, papers and openly licensed code. Nothing
   from closed visualisation packages: no assets, shaders, UI designs or file formats.
7. Assets are CC0 or CC-BY only, each with licence, author and source recorded.
8. Everything in this repository is in English.
9. Everything is a command. Any change a person can make in the app runs through a `Session`
   command with JSON parameters, and every command is reachable from `visioncraft-cli` and over
   MCP, in the same manner as 3dcraft (`crates/visioncraft-automation/docs/`). A feature that can
   only be used with the mouse is not finished.
