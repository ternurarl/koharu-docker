# Headless mode (REST + SSE) on Koharu 0.83.5

The upstream project dropped its headless server and the /api/v1 REST transport
in the 0.63.0 "rebuild" commit (d53d3d7). This branch restores a headless mode
on the rebuilt engine without pulling in Tauri, CEF, GTK, or a window server.

## What changed

- New crate crates/koharu-rpc: an axum HTTP server over the Tauri-free crates
  (koharu-pipeline, koharu-scene, koharu-config, koharu-secrets,
  koharu-translator, koharu-renderer, koharu-runtime, koharu-ml).
- The koharu binary gained two cargo features:
  - gui (default): the desktop app (unchanged behavior).
  - headless: compiles the server path; skips tauri-build, the frontend embed,
    and the CEF entrypoint entirely.
- CLI: koharu --headless [--host 127.0.0.1] [--port 4000] [--data DIR] [--cpu|--gpu].
  --host defaults to loopback because the server has no authentication; the
  container CMD passes --host 0.0.0.0 explicitly. --cpu and --gpu are
  mutually exclusive and the parser rejects both together.

## Build (Docker)

    docker build -t koharu-headless .

## Build (Linux, local)

    # Requires: build-essential pkg-config clang libclang-dev libssl-dev libfontconfig-dev curl git
    cargo build -p koharu --release --locked --no-default-features --features headless
    cargo build -p koharu-pipeline --release --locked --bin pipeline-task

Keep `pipeline-task` alongside the `koharu` binary (or in `PATH`) so pipeline runs can isolate each task in a child process.

## Checks

    bash scripts/check-headless.sh

The script lints `koharu` with `--no-default-features --features headless`,
`koharu-rpc`, and the `pipeline-task` binary as three separate cargo
invocations, each denying warnings, and then runs the headless unit tests. They
are separate on purpose: a `--bin` filter applies to every selected package, so
one invocation that names `pipeline-task` compiles that binary alone and never
reaches the server or its transport.

## Run

    docker run --rm -p 4000:4000 \
      --security-opt seccomp=unconfined \
      --device /dev/dri \
      -v koharu-data:/home/koharu/.local/share/Koharu \
      -v koharu-config:/home/koharu/.koharu \
      koharu-headless

The default CMD runs iGPU mode (--gpu): it initializes Torch +
stable-diffusion.cpp so the Intel UHD 630 (or any Vulkan-capable GPU) can do
inpainting, while llama.cpp stays uninitialized and translation must use a
remote provider. The container needs --device /dev/dri to see the iGPU.

The server installs its SIGTERM and SIGINT handlers before it starts the ML
runtime, so `docker stop` reaches it while the first-start package download is
still running. A stop signal ends the listener, closes open /events streams,
asks every running pipeline task to stop (its `pipeline-task` child is killed
after three seconds), and lets open connections finish for up to five seconds.
The two timeouts keep the whole stop inside the ten seconds `docker stop`
waits before it sends SIGKILL. Exit status is 0.

The three modes are:

- --cpu: Torch only; inpainting uses the Torch-backed LaMa model; no Vulkan
  GPU required.
- --gpu (default CMD): Torch + stable-diffusion.cpp for iGPU inpainting on a
  Vulkan-capable GPU, skipping llama.cpp (translation is remote).
- neither flag: full mode - additionally initializes llama.cpp for local LLM
  translation on a Vulkan GPU.

Run a GPU-less host with --cpu explicitly:

    docker run --rm -p 4000:4000 \
      --security-opt seccomp=unconfined \
      -v koharu-data:/home/koharu/.local/share/Koharu \
      -v koharu-config:/home/koharu/.koharu \
      koharu-headless --host 0.0.0.0 --port 4000 --cpu

Notes:
- A panic in one request handler or pipeline task no longer ends the process:
  the panicking task unwinds alone, the hook writes the panic and its location
  to stderr, and the listener, open /events streams, and the other tasks keep
  running. The desktop app still closes on a panic; `--headless` never opens
  the closing dialog.
- Log lines reach stderr as they are recorded, not when the span that owns
  them closes: a download or an inference span can run for minutes, and a run
  that is killed keeps the lines it already printed. `pipeline-task` installs
  the same kind of subscriber, so setting `RUST_LOG` also covers the task
  subprocess; its standard output carries the frame protocol only.
- A failed job's error names the stage once and then the reason the component
  reported (an HTTP status, a timeout, a rate limit, or a store fault). The
  request URLs and absolute store paths inside that text are rewritten as
  `[url]` and `[path]`, because the summary reaches the API caller; the task's
  own log keeps them.
- Intel iGPU hosts need the Mesa ANV Vulkan driver: the runtime image installs
  mesa-vulkan-drivers + libvulkan1. Pass --device /dev/dri (and give the
  container access to /dev/dri/renderD*) so stable-diffusion.cpp can open the
  device. On bare metal, the distro needs the same packages and the render
  group membership.
- --data defaults to the platform data dir + "Koharu"
  (~/.local/share/Koharu on Linux). Projects live under data/projects, model
  packages under data/packages.
- Configuration stays at ~/.koharu/config.toml (koharu_config), which is
  outside the data volume: mount koharu-config:/home/koharu/.koharu or a
  container recreation resets all config to defaults. Credentials never enter
  that file.
- deepseek and openai-compatible credentials are held in the server's memory
  for the one task that uses them: PUT /config/providers/{id}/secret before
  every run, and the server drops the key as soon as the task reaches
  Completed, Cancelled, or Failed. Nothing is written to disk, so there is no
  re-PUT-after-restart step - there is a re-PUT before every task. The other
  providers still keep their key in the Linux keyring and lose it on restart.
- seccomp=unconfined is required because the providers that still read the
  Linux keyutils keyring call keyctl/add_key, and GET /llm/catalog asks every
  provider for its models. Without it those calls fail with "failed to
  initialize Linux Keyutils".
- --cpu: translation must use a remote provider (llama.cpp is not
  initialized); inpainting uses the Torch-backed LaMa model; rendered PNG
  export needs a GPU while source export works. On first run the CPU LibTorch
  wheel is downloaded into data/packages.
- Full mode (neither flag): additionally downloads Vulkan-only llama.cpp /
  stable-diffusion.cpp assets and enables local LLM translation on a Vulkan GPU.

## REST API (all under /api/v1)

- GET  /meta                              -> { version, mlDevice }
- GET  /operations                        -> { operations: JobSummary[] }
- DELETE /operations/{id}                 -> 204 (cancels a running pipeline job)
- GET  /projects                          -> { projects: [{ name }] }
- POST /projects {name}                   -> creates + opens; returns ProjectInfo
- GET  /projects/current                  -> ProjectInfo (name, revision, activePage, pages)
- PUT  /projects/current {name}           -> open by name; returns ProjectInfo
- DELETE /projects/current                -> 204
- DELETE /projects/{name}                 -> 204
- POST /projects/current/pages            -> multipart image import (adds pages)
- POST /projects/current/export           -> { pages?, format: "rendered"|"source" }
- GET  /pages/{id}/thumbnail              -> image/webp (128px)
- GET  /config                            -> { pipeline, providers, typesetting }
- PATCH /config                           -> top-level sparse merge; each provided
  section replaces the stored one wholesale (send the full section object)
- PUT/DELETE /config/providers/{id}/secret
- GET  /llm/current                       -> { model, targetLanguage, instructions }
- PUT  /llm/current {model, instructions?}-> select the translation model
- DELETE /llm/current                     -> reset to the default local model
- GET  /llm/catalog                       -> { models: Model[] }
- POST /pipelines                         -> start a run; returns { operationId }
- GET  /events                            -> SSE stream

### Pipeline request

POST /pipelines accepts the pipeline's own Operation and Scope, which are
internally tagged:

    { "operation": { "operation": "full" },
      "scope":    { "scope": "project" } }

Operation values: full | { operation: "through", stage } | { operation: "only",
stage } | { operation: "stages", stages: [...] }. Scope values: project | pages
| region | entities. See koharu_pipeline::{Operation, Scope} for the exact wire
shape.

### SSE contract

Frames carry no SSE event: name. The JSON "event" discriminator identifies the
type; live frames set id: to a monotonic sequence number. A fresh or
reconnecting client is first seeded with a snapshot frame, then receives the
live tail. Event shapes:

- {"event":"snapshot","jobs":[...]}
- {"event":"jobStarted","id","kind"}
- {"event":"jobProgress","id","status","stage","currentPage","completed","total","overallPercent"}
- {"event":"jobFinished","id","status","error"?}
- {"event":"jobWarning","id","message"}

JobStatus is snake_case: running | completed | cancelled | failed.

## Divergences from the legacy (0.61.2) contract

- The scene/op/blobs/fonts/ai(MCP) routes are not ported; the data model was
  rebuilt, so scene.json / history / Op no longer map 1:1. The restored surface
  covers meta, operations, projects, config, llm, pipelines, and events.
- /projects/import is replaced by /projects/current/pages (multipart images) -
  the .khr archive format no longer exists in the new engine.
- Export supports rendered (GPU) and source (CPU) PNG; psd/inpainted/khr are
  not yet ported.
- GET /config returns the new section-based config (pipeline/providers/
  typesetting) rather than the legacy AppConfig.

## Deployment notes (fnnas, verified 2026-08-14)

- In --gpu mode the Torch-only OCR models (`baberu-ocr`, `hayai-ocr`, `manga-ocr`) work with a remote translation provider: local GGUF translation is unavailable because --gpu skips llama.cpp, and `paddleocr-vl-1.6` also depends on llama.cpp.
- deepseek and openai-compatible credentials arrive with
  PUT /config/providers/{id}/secret and live only in server memory until the
  task that consumes them ends, then they are dropped. Send the key before
  every task. The other providers keep their key in the Linux keyutils session
  keyring and lose it on a container restart.
- PATCH /config merges sparsely at the top level only: each section present
  in the request replaces the stored section wholesale (PipelineConfig falls
  back to serde defaults for missing fields), so always send the complete
  section object.
- PUT /llm/current and PATCH pipeline.translation.model write the same
  pipeline field.
- Verified end to end on the deployment box (i3-8100, 4 threads): a warm
  single-page through-ocr run (detection + baberu-ocr) commits SourceText to
  the scene, and through-translation commits a remote-provider Translation;
  each takes well under a minute per page on this CPU.

## Shared host deployment (lab PC with an RTX 5070 Ti)

Notes for running the headless server on a machine several people use. The
point of this section is that no one's translation key ends up stored on the
box.

- Hardware and start command. The GPU needs a driver at least as new as the
  CUDA 13.3 runtime the build bundles (see MIN_DRIVER_VERSION in
  crates/koharu-runtime/src/hardware/cuda.rs). Start with --gpu. Note that the
  runtime image installs Mesa ANV for the Intel iGPU path; what an NVIDIA
  discrete GPU additionally needs inside the container (NVIDIA Container
  Toolkit, the CUDA runtime libraries) is not covered by this Dockerfile yet
  and has not been verified.
- Credentials. Configure the caller to use deepseek or openai-compatible and
  have it send the key with
  `PUT /api/v1/config/providers/{translation_provider}/secret` before every
  task. The server holds it in memory for that one task and drops it when the
  task reaches Completed, Cancelled, or Failed. The key is never written to
  disk, never enters ~/.koharu/config.toml, and never enters the OS credential
  service. `DELETE` on the same path clears a staged key early; a key that is
  staged and never claimed is dropped after ten minutes. Using any other
  provider restores the old behaviour and stores its key in the keyring, so do
  not configure one of those on a shared machine.
- Network exposure. The server has no authentication layer and no per-user
  isolation: it binds the given host and port and answers any caller
  (CorsLayer::very_permissive in crates/koharu-rpc/src/api.rs). Bind it to a
  private interface or put an authenticating reverse proxy in front of it. Do
  not expose it directly to a shared or public network.
- Telemetry. Build the image without SENTRY_DSN. The DSN is a compile-time
  variable; without it the Sentry client is disabled. send_default_pii is off
  either way, breadcrumbs are disabled (max_breadcrumbs 0), the request record
  is dropped, and every URL in a report is replaced with `[url]`, because a
  translation error names the provider endpoint it failed on. Pending
  telemetry is flushed (bounded to one second) before the process exits.
