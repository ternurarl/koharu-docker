---
title: Koharu のインストール
description: リリース版をインストールし、初回起動と更新を行います。
---

# Koharu のインストール

Koharu 自体を変更する目的でなければ、リリース版を使用してください。現在は 64-bit Windows、64-bit Linux、Apple シリコン搭載 macOS 向けにビルドされています。

## リリースを入手する

[最新の GitHub リリース](https://github.com/mayocream/koharu/releases/latest)を開き、OS に合ったインストーラーまたはパッケージを選びます。

Windows では WinGet も使用できます。

```powershell
winget install --id mayocream.koharu
```

Linux 版は `.deb` と `.rpm` 形式で提供され、WebKitGTK ではなく組み込み CEF と GTK デスクトップライブラリ（`libgtk-3`、AppIndicator、`librsvg2`）を使用します。利用できるならディストリビューション向けパッケージを優先してください。

## 初回起動

ネイティブランタイムの準備が完了すると、プロジェクトブラウザーが表示されます。初回はネイティブパッケージをダウンロードするため、通常より時間がかかることがあります。各モデルのファイルは、そのモデルを初めて使用するときに解決されます。

ダウンロードには GitHub リリースアセット、PyPI（CUDA ランタイム用）、AMD ROCm リポジトリ（`stable.repo.amd.com`、ROCm ランタイム用）、およびモデル重み用の Hugging Face への接続が必要です。進捗はアクティビティセンターに表示されます。パッケージをローカルキャッシュへ公開している途中で終了しないでください。

## 更新

リリース版には署名済み GitHub リリースフィードを確認するアップデーターがあります。更新が表示されたら、ダウンロード完了後に再起動してください。

次は[最初のプロジェクト](/ja-JP/getting-started/first-project/)を作成します。ハードウェア選択とキャッシュについては[ランタイム、モデル、ハードウェア](/ja-JP/getting-started/runtime-models-and-hardware/)を参照してください。

ソースからビルドする場合は[開発環境のセットアップ](/ja-JP/development/setup/)へ進んでください。
