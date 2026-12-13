---
title: 运行时、模型与硬件
description: 了解自动运行时选择、模型下载、缓存与 CPU 回退。
---

# 运行时、模型与硬件

Koharu 会为实际使用的功能准备所需原生库和模型文件，并非所有依赖都包含在应用安装包中。

## 运行时选择

启动时会检测硬件，并按以下优先级选择加速设备（同级按显存容量与计算能力排序）：

1. Apple 芯片 macOS 上的 Metal，或独立 NVIDIA CUDA GPU
2. 独立 AMD ROCm/HIP GPU
3. 集成 CUDA GPU
4. 集成 ROCm/HIP GPU
5. Vulkan 设备

完整的桌面运行时需要受支持的 GPU，因为 `llama.cpp` 和 `stable-diffusion.cpp` 不提供纯 CPU 原生包；在仅支持 Vulkan 的设备上，Torch 运行在 CPU，而 `llama.cpp` 与 `stable-diffusion.cpp` 使用 Vulkan。无 GPU 主机可通过 headless 服务端的 `--headless --cpu` 模式运行仅依赖 Torch 的阶段并配合远程翻译。

## 下载内容

- Torch、llama.cpp 与 diffusion 原生运行时包
- 固定版本或受版本管理的模型文件
- 本地翻译选择的 GGUF 量化文件

运行时包在桌面端保存在 `<resource_dir>/store`，在 headless 服务端保存在 `<data_dir>/packages`（默认 `<local_data>/Koharu/packages`），库默认目录为系统缓存下的 `koharu/packages`。项目数据位于 `Documents/Koharu`，设置位于 `~/.koharu/config.toml`。

下载先在临时位置完成，再发布到缓存。失败或中断后，可以在下次启动或再次使用模型时重试。

## 资源监控

编辑器会显示进程 CPU 占用、进程内存与系统总内存，以及所选 GPU 利用率和显存占用。流水线任务在短生命周期的 `pipeline-task` 子进程中执行：每个阶段排空后立即释放对应模型，任务结束即退出子进程将原生内存归还操作系统，而不在运行之间常驻模型；并发阶段发生显存不足时，会卸载其他模型并重试一次。

较小的本地模型量化节省内存与磁盘，但通常存在质量取舍。建议从中等量化开始，而不是直接选择磁盘能容纳的最大文件。

请确认能够访问 GitHub Release 资源、PyPI、AMD ROCm 仓库（`stable.repo.amd.com`）与 Hugging Face，并更新 GPU 驱动。同一个包反复失败时，请保存完整错误并查看[故障排除](/zh-CN/reference/troubleshooting/)。
