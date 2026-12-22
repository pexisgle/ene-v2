# 抽象化設計の実装着手計画

> **ステータス**: 段階 0 と段階 1 の中核を実装（2026-12-22、ブランチ `refactor/stage1-approval-core`）。§1〜§4 は着手時点（PR スタック #36〜#50 を main へマージした直後）の現状把握と計画で、記録としてそのまま残します。いまの状態は [§5](#5-進捗) を見てください。

- 対象の設計書: [根本概念アーキテクチャ](core-concepts.md)・[モデルプロバイダの抽象化設計](provider-abstraction.md)・[ツール・Node・承認エンジンの抽象化設計](tool-and-approval-abstraction.md)・[エージェントループ・Work Harness の抽象化設計](harness-abstraction.md)

---

## 1. 現状：設計書はまだ 1 行も実装されていない

#50 はドキュメントのみの PR で、コードの変更を含みません。設計書が導入する主要な型は、main（e9025c0）のどこにも存在しません。

| 設計書 | 導入する主な型・クレート | main での有無 |
| --- | --- | --- |
| 根本概念 | `Presence`・`Node`・`Stimulus`・`AmbientState`・`SkillRegistry`・インライン `Expression` ストリーム | なし（`Expression` はアバターの表情コマンドとして別物が存在） |
| プロバイダ | `ProviderRegistry`・`ProviderTypeId`・`LanguageModel`・`EmbeddingModel`・`SpeechStream`・`Transcriber`・`ModelInstaller` | なし |
| ツール・承認 | `ToolSource`・`ToolRegistry`・`ToolExecutor`・`PermissionIntent`・4 ステージ承認エンジン・`ene-mcp`・`McpBridge` | なし（`ene-mcp` クレートもない） |
| ハーネス | `DialogueEngine`・`WorkManager`・`HarnessRegistry`・`WorkHarness`・`WorkContext` | なし |

各設計書の「解決したい現状の課題」に書かれた歪みも、そのまま残っています（2026-12-22 に確認）。

- 承認と検証の呼び出し口が分散している: `authorize` / `verify` は `device.rs`・`web_search.rs`・`work/harness.rs`・`work/runner.rs`・`workspace.rs`・`approval.rs` に、`before_tool` / `observe_tool` は前記に加えて `plugins/` にある。
- `crates/ene-core/src/policy.rs` の `TARGET_KEYS` によるキー名での対象推定が残っている。
- `apps/ene-host/src/web_search.rs`（329 行）が独自の HTTP 実装として残っている。
- `work/runner.rs` 冒頭の `if connection.kind == w::ProviderKind::Agent` 分岐が残っている。
- `model/response.rs` の `respond()` にツールループが同居している。
- `"ene-local"` / `ProviderKind::Search` への参照が 21 箇所残っている。

---

## 2. 既知の問題（PR スタックの検証と実機確認で見つかったもの）

PR スタックのマージ前に行ったレビュー・CI・Windows 実機確認で見つかり、まだ直していない問題です。「関係する段階」は §3 の段階番号で、その段階の作業に含めて直すものを示します。

### 2-1. 承認・安全性

| # | 問題 | 場所 | 関係する段階 |
| --- | --- | --- | --- |
| A1 | **リース中のローカルサーバーが無期限に残り、メモリ予算を超えて起動できる**。承認待ちのあいだサーバーを止めないためのリースに期限がなく、リースを持ったまま放置されると reap も evict もされない。また新しいサーバーの起動時に予算超過を断らない | `apps/ene-host/src/local/supervisor.rs`（`leased()`・`reap()`・`evictions()`） | 段階 2 |
| A2 | **純粋な承認ルールがホストにある**。`for_run`・`with_rules`・`revoke` の範囲判定は状態に依存しない純粋関数だが `apps/ene-host/src/approval.rs`（842 行）にあり、AGENTS.md の「純粋な承認とプロンプトの規則は ene-core に置く」に反している | `apps/ene-host/src/approval.rs:343`・`:412`・`:460` | 段階 1 |
| A3 | **「この作業の間は許可」の意味が場面で変わる**。対話ターンの中で出た承認カードでもこの選択肢が出るが、実際の効力は「このターンのあいだ」で、ターンが終わると失効する（#50 の修正で意図どおり）。また引数を伴う操作（例: 画面操作の `type_text`）は実行許可の対象外のため、同じ作業中でも毎回カードが出る。ラベルと実際の効力が合っていない | `apps/ene-client/src/window/approvals.rs`・`approval.rs` の `for_run` | 段階 1（§7-4 ルール保存の寿命の UI） |
| A4 | **承認カードの受け手表示が機械向け**。受け手が `device/8938e848-…` のような UUID のまま表示され、下部の要約文も途中で切れる。人間向けの要約・対象・リスクを表示できていない | `apps/ene-client/src/window/approvals.rs` | 段階 1（§7-2 `PermissionIntent` の人間向け要約） |

### 2-2. 実機確認で見つかった使い勝手の問題

| # | 問題 | 場所 | 関係する段階 |
| --- | --- | --- | --- |
| B1 | **「この端末の公開機能」の一覧でプラグインの機能が隠れる**。一覧は高さ 216px のスクロール領域で、スクロールバーも目立たない。12 件のうち末尾の「画面操作（`plugin.computer-use`）」が見えず、許可を見つけられなかった | `apps/ene-client/src/settings/widgets.rs` の `checklist()`・`settings/administration.rs` の `capabilities_block()` | 段階 1（グループ表示の UI） |
| B2 | **ene 自身の設定画面が開いていると画面操作に失敗する**。1 回目の依頼は「設定画面か確認のカードが開いたままで、メモ帳を触れない」と失敗し、設定画面を閉じて頼み直す必要があった。操作前に ene のウィンドウを退避するか、失敗理由をもっと具体的に返す必要がある | 画面操作プラグイン（`plugins/computer-use`）と ene-client のウィンドウ管理 | 段階 3（作業ハーネスの実行前準備） |
| B3 | **デバッグ版の音声モデルが読み込めない**。起動ログに「the voice models could not be loaded error=the ONNX runtime could not start」が出て、音声検出は「モデル未取得」と表示された | ene-client の音声モデル読み込み（ONNX Runtime の DLL 探索） | 段階 2（`SpeechStream` / `Transcriber` への移行時） |
| B4 | **設定画面のドロップダウンとスクロール一覧が支援技術から操作できない**。アクセシビリティ API からはコンボボックスを開けず、スクロール領域の外の項目もクリックできなかった | GPUI の設定ウィジェット | 横断（各段階の UI 変更時） |

### 2-3. 構成・保守

| # | 問題 | 場所 | 関係する段階 |
| --- | --- | --- | --- |
| C1 | **OS 固有のコードがクライアントの中心にある**。/proc から親プロセスをたどる処理が ene-client にあり、AGENTS.md の「OS 固有のコードは ene-platform-os とクライアントの端に置く」に反している | `apps/ene-client/src/plugins.rs`（`/proc/{pid}/status` の読み取り） | 段階 1（`ene-mcp` 抽出時） |
| C2 | `ene-vrm-wgpu` の依存がワークスペース依存（`.workspace = true`）でなくパス指定になっている | `apps/ene-client/Cargo.toml:26` | 段階 0 |
| C3 | **使われないコードを lint の抑制で残している**。テストからしか呼ばれない関数を `cfg_attr(not(test), allow(dead_code))` で残し、Windows 以外で使われない関数を `cfg_attr(not(windows), expect(dead_code))` で残している。前者はテスト側へ移すか本番で使い、後者は `cfg(windows)` で切り分ける | `apps/ene-host/src/local/budget.rs:125`・`apps/ene-host/src/voice/synthesis.rs:495`・`apps/ene-client/src/plugins/js.rs:48`・`:160` | 段階 0（または該当段階で解消） |
| C4 | **不安定なテスト**。`voice_tests::an_utterance_without_a_pause_is_transcribed_once_at_its_end` が負荷の高いときに 1 回失敗した（単独では 5/5 成功。CI の再試行 1 回で隠れている） | ene-host の voice テスト | 段階 0 |
| C5 | **ローカル開発の前提が README にない**。Windows で wgpu の静的 DXC（mach-dxcompiler-rs）をリンクするには Visual Studio の ATL コンポーネントが必要。また Windows ストア版の Python スタブでは `approved_stdio_mcp` テストがタイムアウトする | README の開発手順 | 段階 0 |
| C6 | CI の Rust キャッシュが古いと ort-sys が onnxruntime を見つけられず失敗する（キャッシュキーの更新で解消済み。依存更新のたびに再発しうる） | `.github/workflows/ci.yml` | 横断 |

---

## 3. 段階計画

後方互換性を考慮しない方針（各設計書の冒頭）に従い、各段階で旧経路を残さず置き換えます。各段階は 1 つの PR（大きければ 2〜3 の PR に分割）とし、段階ごとに main を緑に保ちます。

| 段階 | 内容 | 依存 | 主な設計書 |
| --- | --- | --- | --- |
| 0 | 準備：C2〜C5 の片付け、計測と回帰テストの足場 | なし | — |
| 1 | ツールと承認の抽象化（`ToolSpec`・`ToolRegistry`・`ToolExecutor`・`PermissionIntent`・承認エンジン）、承認の純粋規則の ene-core 移設 | 0 | [tool-and-approval-abstraction.md](tool-and-approval-abstraction.md) |
| 2 | プロバイダの抽象化（`ProviderRegistry`・役割ごとの trait・3 層スキーマ設定・ローカル推論の分解） | 1（ツール供給元としての MCP / Web 検索の扱いが決まっていること） | [provider-abstraction.md](provider-abstraction.md) |
| 3 | ハーネスの分離（`DialogueEngine` と `WorkManager` / `WorkHarness`、`respond()` からのループ分離） | 1・2 | [harness-abstraction.md](harness-abstraction.md) |
| 4 | 根本概念（`Presence` / `Node`・`Stimulus` と注意層・心の 3 層・`Expression` ストリーム） | 1〜3 | [core-concepts.md](core-concepts.md) |

ツールと承認を最初に置く理由:

- AGENTS.md の不変条件「承認が受け手・正規化した引数・対象の実行や端末に結び付くまで、ツール呼び出しを公開しない」を担う中心であり、後続の段階はすべてこの実行経路の上に乗る。
- 現状の分散（呼び出し口 6 箇所、`before_tool` の順序ずれ）は、ほかの段階で新しいツールを足すたびに悪化する。
- 既知の問題 A2〜A4・B1・C1 をまとめて解消できる。

---

## 4. 段階 1 の着手準備

### 4-1. 範囲

1. `ene-core` に純粋な承認規則を移す: `for_run`・`with_rules`・`revoke` の範囲判定（A2）。あわせて、`policy.rs` の `TARGET_KEYS` を `PermissionIntent` の自己申告に置き換える土台（型と評価関数）を ene-core に置く。
2. `ToolSpec` / `ToolId` / `ToolRegistry` を導入し、Workspace・端末能力・ホスト MCP（手動＋プラグイン）・Web 検索の名前空間を 1 つにまとめる。
3. `ToolExecutor` を唯一の実行経路にする: `prepare()`（引数の検証・正規化・`PermissionIntent` の構築）→ 承認 → 1 アクターターン内での `verify()` と `commit_on_actor()`。`before_tool` は承認の前に、制限を強める方向にだけ働くフィルターとして一本化する。
4. 承認カードの表示を `PermissionIntent` の人間向け要約に切り替え、受け手の UUID 表示（A4）と「この作業の間は許可」の寿命表示（A3）を直す。公開機能の一覧をグループ表示にする（B1）。
5. `web-search` を MCP に統一し、`web_search.rs` と `ProviderKind::Search` を削除する（段階 2 と境界が接するため、段階 1 の最後か段階 2 の最初に置く）。

`ene-mcp` の抽出（ホストとクライアントの rmcp 実装の共通化、C1 を含む）は量が大きいため、段階 1 の後半に別 PR として切り出す。

### 4-2. 守る不変条件とテスト

- 承認は受け手（`device/<id>`・プラグイン・MCP サーバー）、正規化した引数、適用範囲（実行・ターン・端末）に結び付いてから公開する。移行の前後で同じテストが通ることを確認する。
- 次の既存テストを、新しい `ToolExecutor` 経由でも通す:
  - `a_run_grant_never_covers_a_call_that_carries_a_command`
  - `an_edited_plugin_is_a_different_receiver_and_is_allowed_again`
  - `a_replaced_plugin_is_allowed_again_after_a_restart`
  - `a_capability_outside_the_group_it_is_granted_with_is_refused`
  - 実行やターンの終了で実行許可とカードが失効するテスト群
- 新しく足すテスト:
  - `before_tool` が承認を緩められないこと（deny → allow に変えられない）
  - 全ツール経路で `verify` と `commit_on_actor` が同じアクターターンで走ること（TOCTOU）
  - `PermissionIntent` を申告しないツールは公開されないこと

### 4-3. 着手前に決めること

設計書の「実装しながら検証・見直しするポイント」のうち、段階 1 の型を決める前に答えが要るもの:

1. `before_tool` の返り値を `deny` だけにするか、`ask`（強制確認）も許すか（[tool-and-approval-abstraction.md §9-1](tool-and-approval-abstraction.md)）。
2. `eye.watch` を `DeviceSource` 内のフックにするか、ホスト側ツールへ移すか（同 §9-2）。
3. 承認ルールに `group` / `subject` を足したときの保存形式。後方互換は考えないので、旧ルールは移行せず破棄してよいか（同 §9-3）。

### 4-4. 進め方

- 型とインターフェース（`ToolSpec`・`PermissionIntent`・`ToolExecutor` の trait 境界）をオーケストレーター側で先に決め、実装とテストは小さな PR に分けて進める。
- 各 PR で `cargo fmt --all -- --check`・`cargo clippy --workspace`・`cargo nextest run --workspace` を通し、承認経路を変える PR では承認の不変条件について独立したレビューを行う。
- 段階 1 の完了時に、Windows 実機で画面操作プラグインの承認（メモ帳への入力）を再確認する。

---

## 5. 進捗

### 5-1. 段階

| 段階 | 状態 |
| --- | --- |
| 0 | 完了（A1・C2・C3・C5。C4 は一部、下記） |
| 1 | 中核を完了：`PermissionIntent` と純粋な承認規則の ene-core 移設、唯一の実行経路 `guarded`、承認カード、MCP サーバーの一本化と Web 検索の同梱プラグイン化。続く PR で、ツールの表（定義と実行を一緒に持つ。`external_N` は廃止）、ホストと端末で共通の作業フォルダーのツール、端末の能力の申告を入れた。trait の `ToolRegistry` と `ene-mcp` は、共通になる実装が足りないため作っていない |
| 2 | 一部：通信方式を閉じた列挙 `Protocol`（rig・VOICEVOX・プラグイン）にまとめ、プロバイダの設定項目・管理用の接続・導入の失敗理由をホストが申告する形にした。プロバイダごとの事実（名前・資格情報のヘッダー・推論の深さ・話し方）は `adapters.rs` の 1 行ずつの表に、設定項目の宣言はモデルもプラグインも `SettingField` の 1 つの型にした。`Provider` と `Connection` の分離、`ProviderTypeId` は未着手 |
| 3・4 | 未着手 |

§4-3 の決定: `before_tool` は `deny` だけ。`eye.watch` は端末の目 `eye.sense` とホストのツール `watch` に分けた。承認ルールの保存形式は変えず、対象の照合を `PermissionIntent` の申告に切り替えた。詳細は [tool-and-approval-abstraction.md §10](tool-and-approval-abstraction.md#10-実装の状況2026-12-22-時点)。

### 5-2. 既知の問題

| # | 状態 |
| --- | --- |
| A1 | 解消。リースは実行中のリクエストだけが持ち、予算に収まらない起動は断る |
| A2 | 解消。保存ルール・実行許可・受け手の範囲判定を ene-core に移した |
| A3 | 解消。ホストが `grant_scope` を送り、対話ターンでは「この応答の間は許可」と表示する。コマンドを申告しない引数付きの操作も実行許可の対象になった |
| A4 | 解消。カードはホストが送る操作名・受け手の表示名・対象・リスクを表示し、要約を切らない |
| B1 | 解消。供給元ごとの見出しで分け、内側のスクロールをやめた |
| B2〜B4 | 未対応（関係する段階のまま） |
| C1 | 解消。`ene-platform-os` の `process` に移した |
| C2・C3・C5 | 解消。C3 のうち `apps/ene-client/src/overlay/core/avatar.rs` の `Event::PerchLost` の抑制だけが残る |
| C4 | 一部。音声認識の待ちを固定の待ち時間からイベント待ちに変えたが、待つ前の 0.36 秒で失敗した例が 1 回あり、原因は未特定 |
| C6 | 変わらず（横断） |