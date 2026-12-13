---
title: Runtimes, Models, and Hardware
description: Understand automatic runtime selection, model downloads, caches, and CPU fallback.
---

# Runtimes, Models, and Hardware

Koharu assembles the native libraries and model files required by the features you use. These dependencies are not all embedded in the application installer.

## Runtime selection

Koharu discovers hardware during startup and ranks accelerator devices by class before ties are broken by VRAM and compute capability:

1. Metal on Apple-silicon macOS, or discrete NVIDIA CUDA GPUs;
2. discrete AMD ROCm/HIP GPUs;
3. integrated CUDA GPUs;
4. integrated ROCm/HIP GPUs;
5. Vulkan devices.

The full desktop runtime requires a supported GPU because `llama.cpp` and `stable-diffusion.cpp` do not ship CPU-only packages. On Vulkan-only hosts, Torch runs on CPU while `llama.cpp` and `stable-diffusion.cpp` use Vulkan. CPU-only execution (`--headless --cpu`) is available in the headless server for Torch-only stages with remote translation.

## What gets downloaded

Koharu resolves three kinds of data on demand:

- native Torch, llama.cpp, and diffusion runtime packages;
- pinned or versioned model files;
- local GGUF quantizations selected for translation.

Runtime packages are stored under `<resource_dir>/store` in the desktop app, `<data_dir>/packages` in the headless server (defaulting to `<local_data>/Koharu/packages`), or `<cache>/koharu/packages` as the library default. Project data is stored separately under `Documents/Koharu`, and settings are stored in `~/.koharu/config.toml`.

Downloads are staged and then published into the cache. A failed or interrupted download can be retried on the next launch or model use.

## Resource monitoring

The editor reports process CPU utilization, process RAM versus total RAM, and selected GPU utilization and VRAM. Pipeline runs execute in a short-lived `pipeline-task` child process and release each stage's model as its work drains, returning native memory to the operating system when the task finishes rather than keeping models resident across runs. During overlapping stages, an out-of-memory failure unloads other stage models and retries once.

Smaller local-model quantizations use less memory, usually with some quality trade-off. Begin with a moderate quantization instead of choosing the largest file your disk can hold.

## When startup fails

Confirm that GitHub release assets, PyPI, AMD's ROCm repository (`stable.repo.amd.com`), and Hugging Face are reachable, update the GPU driver, and retry once. If the same package repeatedly fails, capture the full error and follow [Troubleshooting](/reference/troubleshooting/).
