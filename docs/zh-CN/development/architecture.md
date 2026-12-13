---
title: 架构
description: 从 React 经 Tauri 到场景、处理、渲染与原生运行时的所有权路径。
---

# 架构

Koharu 主要构建为单体桌面应用（`gui` feature），同时通过 `koharu-rpc` 在同一组核心 crate 之上提供无图形界面 HTTP 服务（`headless` feature 与 `--headless` 参数）。

```mermaid
flowchart TB
  frontend["packages/koharu<br/>(React + Next.js)"]
  entry["crates/koharu<br/>(启动、诊断、构建集成)"]
  app["crates/koharu-app<br/>(应用状态、命令、生命周期)"]
  desktop["crates/koharu-desktop<br/>(CEF + WGPU 合成)"]
  rpc["crates/koharu-rpc<br/>(无头 REST + SSE)"]
  scene["koharu-scene"]
  storage["koharu-storage"]
  config["koharu-config"]
  secrets["koharu-secrets"]
  pipeline["koharu-pipeline"]
  ml["koharu-ml"]
  leptonica["koharu-leptonica"]
  runtime["koharu-runtime"]
  native["原生绑定 (-sys + bindgen)"]
  translator["koharu-translator"]
  renderer["koharu-renderer"]
  canvas["koharu-canvas"]
  psd["koharu-psd"]
  agent["koharu-agent"]

  frontend -->|"生成的 Tauri 命令<br/>与类型化通道"| app
  entry --> app
  entry --> desktop
  entry --> rpc
  app --> desktop
  app --> scene --> storage
  app --> pipeline --> ml --> leptonica
  ml --> runtime --> native
  app --> translator
  app --> config
  app --> secrets
  desktop --> renderer --> canvas
  app --> psd --> renderer
  app --> agent
  rpc --> pipeline
  rpc --> scene
  rpc --> translator
  rpc --> renderer
  rpc --> config
  rpc --> secrets
```

## 前端与应用

`packages/koharu` 拥有项目浏览器、页面栏、画布控制、检查器、设置、活动中心和智能体面板。`packages/ui` 拥有可复用 React 组件与样式。

前端直接调用具名 Tauri 命令，不维护 HTTP 客户端，也不解析通用应用事件信封。

`crates/koharu` 拥有进程启动、诊断、Tauri 配置和构建集成：桌面构建组合 `koharu-app` 与 `koharu-desktop`，无头构建把 `--headless` 交给 `koharu-rpc`。`koharu-app` 拥有 Tauri 状态、项目生命周期、命令串行化、处理任务、桌面同步和智能体宿主。五个独立类型化通道发布项目、画布、任务、下载与资源更新；偏好设置随启动状态加载并通过命令保存。`protocol.ts` 由 Rust 签名生成。

`koharu-config` 管理 `~/.koharu/config.toml` 的分段实时配置，`koharu-secrets` 管理操作系统凭据服务访问。

## 领域、处理与渲染

`koharu-scene` 是权威内存项目，拥有页面层级、语义组件、关系、补丁、修订与会话撤销。`koharu-storage` 负责磁盘上的不透明完整状态和不可变 blob。

`koharu-pipeline` 拥有固定页面工作流、模型生命周期、调度、进度、停止、阶段提交以及任务子进程隔离（`pipeline-task`）。`koharu-ml` 拥有模型与共享设备抽象，并借助 `koharu-leptonica` 进行图像与蒙版分析。`koharu-translator` 拥有本地及托管翻译连接。

`koharu-renderer` 把场景页解释为保留矢量内容，`koharu-canvas` 与 PNG 共享该帧，`koharu-psd` 也基于 `koharu-renderer` 输出分层文件。`koharu-desktop` 先绘制原生画布，再把离屏 CEF 界面叠加到同一个 WGPU 窗口表面。

安全 Rust 包装层（`koharu-torch`、`koharu-llama`、`koharu-diffusion`）与使用 `koharu-bindgen` 生成的 unsafe `-sys` 动态加载 crate（`koharu-torch-sys`、`koharu-llama-sys`、`koharu-diffusion-sys`）分离，由 `koharu-runtime` 负责原生包的发现、下载与加载。
