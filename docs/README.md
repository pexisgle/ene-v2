# ドキュメント一覧

このディレクトリには ene が目指す構想・用語・機能仕様・設計文書を置いており、現行の実装状況は各パッケージのソースコードとテストを参照してください。

## まず読む文書

ene の目的と共通の言葉を押さえたいときは、まず次の 2 つから読んでください。

| ドキュメント | 内容 |
| --- | --- |
| [構想](vision.md) | 目的、設計方針、想定ユーザー、主要な価値 |
| [用語集](terms.md) | 姿・声・心、頭・手・目・体、記憶や作業の単位など共通の用語 |

## 機能仕様と利用イメージ

利用者から見た機能の全体像と、具体的な使い方の流れをまとめています。

| ドキュメント | 内容 |
| --- | --- |
| [対話・音声・キャラクター](features/interaction.md) | テキストと音声での対話、キャラクターの作成・配布、クライアントでの表示と常駐 |
| [記憶とスキル](features/memory.md) | 個別と共有のエピソード記憶、記憶の整理と想起、対話による確認・訂正・忘却、スキル記憶 |
| [感情とキャラクターの成長](features/mind.md) | 文脈に沿った感情の保持と時間変化、一時的な仕草との区別、交流を通じた成長 |
| [作業・見守り・スケジュール](features/tasks.md) | 作業と調査の依頼、最小限の「手」とプラグイン拡張、「目」による見守り、「頭」によるスケジュール実行 |
| [環境設定・権限・拡張](features/setup.md) | ホスト配置と複数端末利用、プロバイダーとモデル設定、リスク明示と確認制御、プラグイン拡張 |
| [利用シナリオ](scenarios.md) | 各機能を組み合わせて ene でできることの具体例 |

## 開発者向けの設計

全体構成、ホスト API、機能別の設計を参照できます。

| ドキュメント | 内容 |
| --- | --- |
| [全体アーキテクチャ](architecture.md) | ホストとクライアントの責務、プロセス境界、採用技術 |
| [根本概念アーキテクチャ（仮決定）](design/core-concepts.md) | `Presence`×`Node`・`Tool`×`Expression`・目 (`Stimulus`/`Attention`)・3 層性格 (`Profile`/`Growth`/`Mind`) と統合記憶・ホスト/キャラ設定境界 |
| [ホスト API](api.md) | ホストとクライアント間の通信仕様 |
| [心と記憶](design/mind.md) | 人格設定、記憶、心の状態、記憶の整理、会話の圧縮、スキル記憶の設計 |
| [作業実行の設計](design/work.md) | 作業セッション、実行ターン、スケジュール、操作の確認制御、ホスト接続保護の設計 |
| [クライアント設計](design/client.md) | 端末能力、知覚、身体表現、音声対話、デスクトップクライアントの統合設計 |
| [設定の API を作り直す変更計画](design/settings-service.md) | `SettingsService` の作り直し、許可の範囲、外部との接続、プラグインの追加、履歴の消去（未実装） |
| [画面操作をクライアントプラグインにする変更計画](design/computer-use.md) | 画面操作の特別扱いの廃止、cua-driver と computer-use-linux の導入、クライアントプラグインの MCP 対応（未実装） |
| [音声入力と割り込みを作り直す変更計画](design/voice-input.md) | 音声入力 API の簡素化、割り込みの判定、話を聞きながらの返答準備（未実装） |
| [ローカル推論ランタイム](design/local-models.md) | llama.cpp / whisper.cpp の管理ダウンロード、ハードウェアに応じた推奨、更新と実行 |
| [モデルプロバイダを統一する変更計画](design/model-providers.md) | クラウド・ローカル推論・VOICEVOX の扱いと設定項目の統一（未実装） |
| [抽象化設計の実装着手計画](design/implementation-plan.md) | 仮決定の設計書 4 本の実装状況、既知の問題、段階計画と段階 1（ツールと承認）の着手準備 |
| [モデルプロバイダの抽象化設計（仮決定）](design/provider-abstraction.md) | `ProviderRegistry`・役割ごとの trait・3 層スキーマ設定・`SentenceStreamAdapter`・プラグイン JSON-RPC 拡張の設計 |
| [ツール・Node・承認エンジンの抽象化設計（仮決定）](design/tool-and-approval-abstraction.md) | Node モデル・`ToolSource` / `ToolRegistry` / `ToolExecutor`・`PermissionIntent` による 4 ステージ承認・`ene-workspace` / `ene-mcp` 共通化 |
| [エージェントループ・Work Harness の抽象化設計（仮決定）](design/harness-abstraction.md) | 頭 (`DialogueEngine` / Quick Reply Fast-Loop / Prompt Cache) と手 (`WorkManager` / `HarnessRegistry` / `WorkHarness` / 2 軸割り当て) の設計 |
| [プラグイン拡張](design/plugins.md) | 拡張領域、プロバイダーのプラグイン化、フック整合性、隔離とプライバシー保護の設計 |

## 調査資料

設計の参考にした既存サービスや論文のメモは次にまとめています。

| ドキュメント | 内容 |
| --- | --- |
| [参考元](references.md)・[調査索引](research/mind-sources.md) | 設計時に参考にした既存サービス、論文、一次資料のまとめ |
