---
title: アーキテクチャ
description: React から Tauri、シーン、処理、描画、ネイティブランタイムまでの所有関係です。
---

# アーキテクチャ

Koharu は主に 1 つのデスクトップアプリ（`gui` feature）として構築され、同じコアクレート上で動作するヘッドレス HTTP サーバー（`headless` feature と `--headless` による `koharu-rpc`）も備えています。

```mermaid
flowchart TB
  frontend["packages/koharu<br/>(React + Next.js)"]
  entry["crates/koharu<br/>(起動、診断、ビルド統合)"]
  app["crates/koharu-app<br/>(アプリ状態、コマンド、ライフサイクル)"]
  desktop["crates/koharu-desktop<br/>(CEF + WGPU 合成)"]
  rpc["crates/koharu-rpc<br/>(ヘッドレス REST + SSE)"]
  scene["koharu-scene"]
  storage["koharu-storage"]
  config["koharu-config"]
  secrets["koharu-secrets"]
  pipeline["koharu-pipeline"]
  ml["koharu-ml"]
  leptonica["koharu-leptonica"]
  runtime["koharu-runtime"]
  native["ネイティブバインディング (-sys + bindgen)"]
  translator["koharu-translator"]
  renderer["koharu-renderer"]
  canvas["koharu-canvas"]
  psd["koharu-psd"]
  agent["koharu-agent"]

  frontend -->|"生成された Tauri コマンド<br/>と型付きチャンネル"| app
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

## フロントエンドとアプリ

`packages/koharu` はプロジェクトブラウザー、ページレール、キャンバス操作、インスペクター、設定、アクティビティ、Agent パネルを所有します。`packages/ui` は再利用可能な React 部品とスタイルを所有します。

フロントエンドは名前付き Tauri コマンドを直接呼び出し、HTTP クライアントや汎用イベント封筒を持ちません。

`crates/koharu` はプロセス起動、診断、Tauri 設定、ビルド統合を所有し、`gui` ビルドでは `koharu-app` と `koharu-desktop` を構成し、`headless` ビルドでは `--headless` を `koharu-rpc` へ渡します。`koharu-app` は Tauri 状態、プロジェクトライフサイクル、コマンド直列化、処理ジョブ、デスクトップ同期、Agent ホストを所有します。5 つの独立した型付きチャンネルがプロジェクト、キャンバス、ジョブ、ダウンロード、リソースの更新を配信し、設定は起動状態とコマンドで扱われます。Rust 署名から `protocol.ts` を生成します。

`koharu-config` は `~/.koharu/config.toml` のセクション設定を、`koharu-secrets` は OS 資格情報サービスを管理します。

## ドメイン、処理、描画

`koharu-scene` はページ階層、意味コンポーネント、関係、パッチ、リビジョン、セッション undo を持つ正規プロジェクトです。`koharu-storage` は不透明な状態ペイロードと blob を永続化します。

`koharu-pipeline` は固定ワークフロー、モデル寿命、スケジューリング、進捗、停止、段階コミット、およびタスク子プロセス分離（`pipeline-task`）を所有します。`koharu-ml` はモデルと共有デバイスを所有し、`koharu-leptonica` を画像・マスク解析に使います。`koharu-translator` はローカル・ホスト翻訳接続を所有します。

`koharu-renderer` はシーンページを保持ベクターへ変換し、`koharu-canvas` と PNG が同じフレームを利用し、`koharu-psd` も `koharu-renderer` に依存して PSD を出力します。`koharu-desktop` はネイティブキャンバスを先に描画し、その上へオフスクリーン CEF UI を重ねて 1 つの WGPU ウィンドウサーフェスへ合成します。

安全な Rust ラッパー（`koharu-torch`、`koharu-llama`、`koharu-diffusion`）は `koharu-bindgen` で生成される unsafe な `-sys` 動的ロードクレート（`koharu-torch-sys`、`koharu-llama-sys`、`koharu-diffusion-sys`）と分離されており、`koharu-runtime` がパッケージの発見・取得・ロードを担います。
