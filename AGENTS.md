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

## Build server and test tiers

- Rust never compiles on the machine the agents run on. Every `cargo` build, check or test goes
  through `the build script` (it syncs the checkout to a build host and runs the command there; see
  `the build script --help`). Use `--pool` for builds and tests so worktrees share warm slots, and
  `--bg` / `--wait <id>` for runs that can pass 10 minutes.
- Run the tiers in this order; never run a higher tier to find what a lower one catches.

| Tier | When | Command | Budget |
|---|---|---|---|
| T0 check | after every edit round, before any test | `the build script rcheck` (fmt, then clippy `--workspace --all-targets -D warnings`) | under a minute warm |
| T1 fast | before every commit | `the build script --pool cargo nextest run --profile fast` plus, when the diff touches wasm code, `cargo check --target wasm32-unknown-unknown` with the package list of `ci.yml` | a few minutes |
| T1g | before a commit that touches `visioncraft-render`, the window or the pictures | `the build script --cap gpu --pool cargo nextest run --profile gpu` (only the binaries the task needs, with `-E`) | 1 to 10 minutes |
| T2 full | once per batch, before `main` moves | T1 and the whole `gpu` profile on a GPU runner (`--cap gpu`), then CI | see CI |

- GPU tests run on a real GPU (`--cap gpu`), never on the build server's software adapter: the
  pixel references in `crates/visioncraft-render/tests/reference.rs` are made on a hardware GPU,
  and lavapipe takes hours where an integrated GPU takes minutes. When no GPU runner is available
  (`the build script` exits 2), say so in the report and leave T1g/T2 to the orchestrator; do not fall
  back to the software adapter.
- CI (`.github/workflows/ci.yml`) has no GPU either: it renders the references without comparing
  them (`VISIONCRAFT_RENDER_ONLY=1`), with the tests split over parallel jobs. The release
  (`release.yml`) never re-runs CI: it requires the green CI run of the tagged commit.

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
