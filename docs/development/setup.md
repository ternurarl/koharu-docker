---
title: Development Setup
description: Build the Tauri desktop application, run focused checks, regenerate IPC bindings, and build the docs.
---

# Development Setup

## Prerequisites

- Rust 1.95 or later with the Rust 2024 edition toolchain;
- Bun 1.0 or later;
- LLVM 15 or later;
- `uv` (`uvx`) if building or serving documentation locally;
- platform C/C++ build tools required by native dependencies.

Linux desktop development also needs `pkg-config`, GTK 3, `libxdo-dev`, `libssl-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, and X11 desktop libraries (headless builds need `pkg-config`, `clang`, `libclang-dev`, `libssl-dev`, and `libfontconfig-dev`). macOS CEF helper builds require `rustup target add aarch64-apple-darwin x86_64-apple-darwin`. Windows native work uses MSVC build tools.

## Install and run

```bash
git clone https://github.com/koharu-rs/koharu.git
cd koharu
bun install
bun dev
```

`bun dev` starts the Next.js UI and the Tauri application together.

## Build

```bash
bun run build
cargo build -p koharu-pipeline --release --bin pipeline-task
```

The repository build script uses `tauri build --no-bundle`; the executable is written under `target/release`. Keep `pipeline-task` beside the `koharu` executable so pipeline jobs can spawn the task subprocess. Installer packaging is performed by the release workflow.

To build the Tauri-free headless HTTP server instead:

```bash
cargo build -p koharu --release --no-default-features --features headless
cargo build -p koharu-pipeline --release --bin pipeline-task
```

## Focused checks

Choose commands that match the change:

```bash
cargo check -p koharu
cargo test -p koharu-pipeline
cargo fmt --all --check

bun run lint
bun run test
bun run check
bun run --filter @koharu/ui typecheck
```

Do not run end-to-end tests unless the task specifically requires them.

## Generated IPC bindings

Rust command signatures and Specta types are authoritative. Regenerate the TypeScript binding after changing them:

```bash
cargo run -p koharu-app --bin generate
```

Do not hand-edit `packages/koharu/lib/protocol.ts`.

## Documentation

Run the single Zensical documentation site locally or build its static output:

```bash
bun run docs:dev
bun run docs:build
```

Content and the single `docs/zensical.toml` configuration live under `docs`. English is rooted at `/`, with Japanese and Simplified Chinese under `/ja-JP/` and `/zh-CN/`; keep all three page sets and the shared navigation structurally identical. Draw diagrams with fenced `mermaid` blocks instead of text or ASCII art.
