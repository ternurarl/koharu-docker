---
title: ランタイム、モデル、ハードウェア
description: 自動ランタイム選択、モデルダウンロード、キャッシュ、CPU フォールバックを説明します。
---

# ランタイム、モデル、ハードウェア

Koharu は使用する機能に必要なネイティブライブラリとモデルファイルを準備します。すべてがアプリのインストーラーに含まれているわけではありません。

## ランタイム選択

起動時にハードウェアを検出し、次の優先順でアクセラレーターを選びます（同順位内では VRAM 容量と計算能力で比較します）。

1. Apple シリコン macOS の Metal、または単体 NVIDIA CUDA GPU
2. 単体 AMD ROCm/HIP GPU
3. 統合 CUDA GPU
4. 統合 ROCm/HIP GPU
5. Vulkan デバイス

完全なデスクトップランタイムには対応 GPU が必要です（`llama.cpp` と `stable-diffusion.cpp` に CPU 専用パッケージが無いためです）。Vulkan のみの環境では Torch が CPU、その他が Vulkan で動作します。GPU 無し環境では headless サーバーの `--headless --cpu` で Torch 専用ステージとリモート翻訳を利用できます。

## ダウンロードされるもの

- Torch、llama.cpp、diffusion のネイティブランタイム
- 固定またはバージョン管理されたモデルファイル
- ローカル翻訳で選択した GGUF 量子化

ランタイムパッケージはデスクトップ版では `<resource_dir>/store`、headless サーバーでは `<data_dir>/packages`（既定 `<local_data>/Koharu/packages`）、ライブラリ既定では OS キャッシュの `koharu/packages` に保存されます。プロジェクトは `Documents/Koharu`、設定は `~/.koharu/config.toml` に分離されています。

ダウンロードは一時領域で完成させてからキャッシュへ公開します。失敗や中断があれば、次回の起動またはモデル使用時に再試行できます。

## リソース監視

エディターはプロセスの CPU 使用率、プロセス RAM と総 RAM、選択中の GPU 使用率・VRAM を表示します。パイプラインは短命の `pipeline-task` 子プロセスで実行され、各ステージ完了ごとにモデルを解放し、タスク終了時にプロセスごとメモリを OS へ返却します（実行をまたいでモデルを常駐させません）。ステージ重複時にメモリ不足となった場合は他モデルを解放して 1 回再試行します。

小さい量子化はメモリと保存容量を減らしますが、品質とのトレードオフがあります。最初から最大ファイルを選ばず、中程度の量子化から試してください。

GitHub リリースアセット、PyPI、AMD ROCm リポジトリ（`stable.repo.amd.com`）、Hugging Face への接続と GPU ドライバーを確認してください。同じパッケージが繰り返し失敗する場合は、完全なエラーを保存して[トラブルシューティング](/ja-JP/reference/troubleshooting/)へ進んでください。
