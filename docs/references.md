# 参考元

> **ステータス: 目標とする設計（一部だけ実装済み）**　この文書では ene の現行設計（[設計思想とシステム原則](principles.md)・[全体アーキテクチャ](architecture.md)・[中核概念モデル](design/core-concepts.md)）で参照した既存プロダクト・プロトコル・研究資料と、それぞれの採否範囲をまとめます。

<a id="alpha-design-sources"></a>
## 1. 領域別の設計参照と採否

<a id="alpha-rig"></a>
### ホストカーネルとプラグイン境界（`ene-host-kernel` ＋ `ene-plugin-abi`）

初期検討では `rig-ecs` への全面委譲や、すべての内部プラグインを双方向 `stdio` JSON-RPC sidecar と同一のシリアライズ DTO 境界に閉じ込める案も比較しました。しかし `deepseek-harness`（Cordis）・`Pi`・`OpenCode`・`Claude Code` の実績ある構造にならい、コンパニオンごとの常駐ループを持つ最小マイクロカーネル（`ene-host-kernel`）の上に、**「同一プロセス内の役割別型付きプラグイン（`Extension` / `ModelProvider` / `WorkHarness` を実装する個別クレート `plugins/builtin/ene-plugin-*`）」と「標準規格ベースの外部 `plugin.json` パッケージ（MCP・ACP・単発 1 往復 Hook・`SKILL.md`）」を明確に分ける二層設計**を採用します。
これにより、コアを最小核に保ったまま、組み込みプラグイン（承認・記憶・見守り選別・作業戦略・クラウドプロバイダー・ローカル推論ランタイム・ホストツール）は `HostContext` 越しに単一 `rusqlite` の名前空間ストレージ／日本語ハイブリッド検索索引・`rig-core` ネイティブ型・`BlobStore` を損失ゼロかつ原子的なトランザクションで共有でき、実行時に利用者が追加する拡張も独自 RPC を学ばずに MCP・ACP・1 往復 Hook で完結します。接続・状態同期・停止制御は [全体アーキテクチャ](architecture.md) と [ホスト API](api.md) に定めます。

<a id="alpha-mind"></a>
### 人格・心

キャラクターの編集項目と推論時の扱いは、AIRI・SillyTavern・Kindroid の資料と MRBench の評価手法を踏まえて [心・記憶・成長・会話圧縮の設計](design/mind.md) にまとめています。

| 参照資料 | 取り入れるもの | そのまま採らないもの |
| --- | --- | --- |
| [AIRI のカード](https://airi.moeru.ai/docs/en/docs/manual/tamagotchi/character-card-template)、[SillyTavern](https://docs.sillytavern.app/usage/core-concepts/characterdesign/)、[MRPrompt](https://aclanthology.org/2026.findings-acl.1175/) | 小さな人格の核（不変 `Profile`）、関連する側面・例・背景の利用 | 全設定の常時投入、固定台詞表、カードの指示を権限へ昇格させること |
| [AIRI の ADR](https://github.com/moeru-ai/airi/blob/b2f3e7d327b96b3c012f39f4eb5543c06710b48b/docs/ai/adr/2026-10-10-skills-automations-and-memory.md)・[記憶ツール](https://github.com/moeru-ai/airi/blob/b2f3e7d327b96b3c012f39f4eb5543c06710b48b/packages/stage-ui/src/tools/memory.ts) | 人格別の記憶、必要時の詳細参照、出所付きの作業通知 | 親の保存ツールだけへの依存、ene と異なる削除・共有・履歴保持数 |
| [SocioMind](https://arxiv.org/html/2312.04547)・[公式実装](https://github.com/AlanJiang98/DLP-SocioMind/blob/main/README.md) | 人格・感情・関係・経験の結び付け | 心理尺度の固定採用、社会全体のシミュレーター、多数のモデル呼び出し |
| [DualMem](https://arxiv.org/html/2605.25693) | 出来事と人格に沿う解釈を区別し、根拠で結ぶ構造 | 学習手順や実験成績が ene でもそのまま成立するという推定 |
| [AITuberKit](https://docs.aituberkit.com/en/guide/character/common)、[OnAir](https://github.com/shinshin86/aituber-onair/blob/main/packages/core/README.md)、[表情分類](https://docs.sillytavern.app/extensions/expression-images/) | 応答と声・表情をつなぐインライン表現情報（`[[kind:name]]`） | 表情タグを持続する感情・関係性そのものと同一視すること |

作者が作った会話例や架空の背景は実体験として扱いません。共有された話を自分の直接経験にせず、想起や再整理を新しい経験として強化しません。長期成長（`Growth`）は不変の `Profile` と分離し、長期熟成（`Slow Reflection`）でのみ更新します。

<a id="alpha-memory"></a>
### 自動記憶と検索

[Letta](https://docs.letta.com/configuration/memory) と [LangMem の遅延処理](https://langchain-ai.github.io/langmem/guides/delayed_processing/) を参考に、会話中の即時ツール更新と、裏側の会話圧縮と並列に走る整理（`on_compact` による記憶・心の整理および長期熟成）を分けます。[Mem0](https://arxiv.org/html/2504.19413v1) の既存記憶との照合、[Nemori](https://arxiv.org/html/2508.03341) の経験をまとまりとして扱う考え方、[Hermes Agent](#hermes-agent) の上限付きプロンプトメモ・過去会話検索（`session_search`）・自律スキル管理（`SKILL.md` / `skill_manage` / `skill_nudge`）を組み合わせ、差し替え可能なプラグイン `ene-plugin-memory` と専用データ領域へ収めます（「手」の `SKILL.md` と `context_memory` は「手」だけに隔離します）。

[RisuAI](https://github.com/kwaroran/Risuai/blob/main/src/ts/process/memory/hypav3.ts) の複数の想起手掛かりを参考に、全文・意味・時間・関連およびスコープ分離（`Companion` / `Shared`、および「手」専用の作業先 `Context`）を利用します。[Graphiti](https://help.getzep.com/v2/graphiti/getting-started/overview) や [A-Mem](https://arxiv.org/html/2502.12110) は比較対象にとどめ、全記憶をグラフ DB へは入れません。[MemoryBank](https://arxiv.org/abs/2305.10250) 等の時間減衰の考え方も固定の自動消去式には変換しません。検索基盤には `rusqlite` 上に登録した日本語対応 FTS5（1〜2 文字の日本語名詞・人名も索引ヒットする文字 unigram/bigram トークナイザ）と、SQLite BLOB を永続化マスターとしつつメモリ上の連続配列キャッシュ（または `sqlite-vec`）で高速コサイン類似度計算を行うハイブリッド検索を採用し、`HostContext` の名前空間付き検索索引を通じてコアと記憶プラグインで単一実装を共用します。

<a id="alpha-reasoning"></a>
### 推論の持ち回り

[OpenCode](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/session/runner/to-llm-message.ts)、[DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/llm/llm-pi-ai/src/prefix-binding.ts)、[Hermes Agent](https://github.com/NousResearch/hermes-agent/blob/main/agent/turn_context.py) は、どれも推論と提供元の署名を会話と一緒に保存し、ターンをまたいで返します。ene では `rig-core`（`AssistantMessage` の生成元プロバイダー・モデル追跡と `native_item` 保持、`foreign_reasoning` 切り替え）を内部標準として活用し、同じ効果をより少ない自作コードで実現します（[設計](design/models.md#7-2-推論の持ち回り)）。

- `rig-core` 生成元追跡：同じ接続・ワイヤ・モデルへの呼び出しでは `native_item`（署名付き推論ブロック等）をそのまま再生し、別モデルや別プロバイダーへ切り替えたときは署名を落として読める推論テキストのみを渡します。
- 過去ターンの不変維持：一時的な想起記憶や現在日時（`dynamic_tail`）は過去ターンの `turn_steps` へ焼き込まず最新入力の直前にのみ置き、また未圧縮ターンが参照する画像 `Blob` は次の `on_compact` まで保持することで、プレフィックス変化による KV キャッシュ破棄や推論署名の失効を防ぎます（それでも提供元が署名を断ったら推論を外して 1 回再送します）。

提供元の決まりは [Claude](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks)、[OpenAI](https://developers.openai.com/api/docs/guides/keep-prefix-unchanged.md)、[Gemini](https://ai.google.dev/gemini-api/docs/generate-content/thought-signatures)、[DeepSeek](https://api-docs.deepseek.com/guides/thinking_mode) の文書で確かめました。

<a id="alpha-permissions"></a>
### 権限・隔離

承認ロジックは差し替え可能なプラグイン `ene-plugin-approval` へ分離しつつ、カーネル側の 5 つの安全不変条件（拒否権・Fail-Closed 区分・`FrozenCall` 引数凍結＋直前観測コンテキスト `ToolApprovalContext` の読み取り付与・プラグイン管理境界と `on_stimulus` 改ざん禁止・回答者の区別）を前提とします。`ene-sidecar` の非特権 OS 軽量サンドボックスは [Sandbox Runtime](https://github.com/anthropics/sandbox-runtime/blob/main/README.md) や [Codex](https://learn.chatgpt.com/docs/agent-approvals-security) を参考にした各ツール／Node 側の補助的な誤書き込み防止機構として位置づけ、ユーザーの上位フォルダー ACL は書き換えません。Codex が作業中の通信を既定で切るのに対し、ene は日常作業を止めない利便性を優先して既定で許可します。そのうえで既定を 3 段 Auto-First（①高速静的ルールと広い許可スコープ → ②自然言語ポリシーを設定できる Auto判断LLM `approval.decision` → ③「頭」による会話文脈での承認 `Ask(companion)`、および外部送信・決済など重要な操作のみの [Rig の承認待機](https://github.com/0xPlaygrounds/rig/blob/v0.46.0/plugins/rig-basics/src/approval.rs) を参考にした `Ask(user)` 本人確認）とすることで、普段の確認負担を最小限に抑えます。

MCP サーバーは [MCP のツール注釈](https://blog.modelcontextprotocol.io/posts/2026-03-16-tool-annotations/)（`readOnlyHint` / `destructiveHint`）を尊重しつつ、未指定ツールも `tools/list` 取得時に「読み取り／通常更新／外部送信・破壊」へ自動分類してサーバー別プリセット（おまかせ／すべて許可／慎重）と組み合わせます。[Cedar](https://docs.cedarpolicy.com/) 等の専用ポリシー DSL は現段階では採用しません。

<a id="alpha-work"></a>
### 作業相手と ACP・MCP

[ACP セッション](https://agentclientprotocol.com/protocol/session-setup)、[prompt turn](https://agentclientprotocol.com/protocol/prompt-turn)、[公式 Rust SDK](https://agentclientprotocol.com/libraries/rust) を基準に、ene の `WorkSession`・入力・更新・停止を `WorkHarness` 仕様のアダプターへ対応づけます。ACP v1 の型には `agent-client-protocol-schema` を利用でき、ホストプラグインの `WorkHarness` として外部エージェントを差し替え可能にします。外部常駐プロセス（MCP サーバー・ACP エージェント・ローカル推論エンジン・単発 Hook）の閉じ込め・kill-on-drop は `ene-sidecar`（`process-wrap`）に委譲し、MCP 接続・宣言型 MCP ラッパー（`mcp_servers`）・および `Node` ツール契約の共通型には [MCP 公式 Rust SDK](https://github.com/modelcontextprotocol/rust-sdk)（`rmcp`）を用います。

<a id="alpha-evaluation"></a>
### 評価の採り方

[InCharacter](https://arxiv.org/abs/2310.17976)、[REMP](https://aclanthology.org/2026.findings-emnlp.602/)、[LongMemEval](https://arxiv.org/abs/2410.10813)、[LoCoMo](https://aclanthology.org/2024.acl-long.747/) を評価観点の参考とします。[Persistent Personas?](https://aclanthology.org/2026.eacl-long.246/) を踏まえて雑談以外の実務も長期に評価し、[匿名評価](https://aclanthology.org/2026.sigdial-1.15/) を踏まえて独自キャラクターも検証に使います。論文の実験条件や採点法をそのまま ene の性能保証へ置き換えることはしません。

---

## 2. 主な参照プロダクト・研究

各機能仕様・構想文書から参照する代表的なプロダクトと研究の要点です。

- <a id="desktop-mate"></a>**[Desktop Mate](https://www.infiniteloop.co.jp/desktopmate/)**：ウィンドウの縁への腰掛け、クリックや撫で操作・視線追従、作業を邪魔しない画面端退避など、デスクトップ上でキャラクターが暮らす常駐演出の基準として参照します。
- <a id="aituberkit"></a>**[AITuberKit](https://github.com/tegnike/aituber-kit)**：自分の芯や距離感を持つ実在キャラクターとしての表現、発話と表情・仕草の連動、および環境知覚や無言時間からの自発発話トリガーの参考とします。
- <a id="shizuku-duplex"></a>**Shizuku-Duplex**：日本語対応の全二重音声対話モデルです。自然な相槌や発話中の割り込み（バージイン）、即時応答モデルと裏側の思考・ツール実行モデルの分離を、将来の音声対話と「頭」・「手」分離の参考とします。
- <a id="claude-cowork"></a>**[Claude Cowork](https://support.claude.com/en/articles/13345190-get-started-with-claude-cowork)**：モードを切り替えずに日常会話の流れから調査・資料作成・ローカル操作を任せ、途中の方針変更も会話で完結させる体験の基準として参照します（確認モードは Manual ではなく Auto-First を既定とします）。
- <a id="grok-bot"></a>**[Grok Bot](https://x.ai/bot)**：常時稼働する裏側の実行環境でオフライン中もタスクを継続し、役割分担と自動安全性レビューを組み合わせる常駐アシスタント比較対象として参照します。
- <a id="openclaw"></a>**[OpenClaw](https://github.com/openclaw/openclaw)**：セルフホスト型の常駐 Gateway と複数端末チャネル・プロバイダー・実行ランタイムの階層分離、および認証保存と疎通確認を段階分離する設定フローの参考とします。
- <a id="hermes-agent"></a>**[Hermes Agent](https://hermes-agent.nousresearch.com/docs/)**：文字数上限付きプロンプトメモ、ホスト主導の単発・定期スケジュール発火、過去会話検索（`session_search`）、および「手」による `SKILL.md` 自律スキル学習（`skill_manage` / `skill_nudge`）の参考とします。
- <a id="letta"></a>**[Letta](https://docs.letta.com/v1-sdk/memory/memory-blocks)**：メモリブロックの構造化と権限分離を参照し、「手」に個人の思い出や人格設定の書き換え権限を与えず、`SKILL.md` と `context_memory` の自動注入先も「手」だけに隔離する境界設計に採用します。
- <a id="mem0"></a>**[Mem0](https://mem0.ai)**：会話からの事実・好みの抽出と既存記憶との競合整理（追加・更新・削除・維持）、および参照日時の更新ガードの参考とします。
- <a id="generative-agents"></a>**[Generative Agents](https://arxiv.org/abs/2304.03442)**：重要度・経過時間による減衰・現在の話題との関連度を組み合わせて自然な想起順位を決めるエピソード想起モデルの基礎として採用します。
- <a id="replika"></a>**[Replika](https://help.replika.com/hc/en-us/articles/37208679176077-How-does-Replika-s-memory-work)**：日常の自然なやり取りの積み重ねから利用者への理解や関係性が育つ体験を参照します（ブラックボックス化は避け、対話と設定画面の双方から確認・訂正・忘却できるようにします）。
- <a id="kindroid"></a>**[Kindroid](https://kindroid.ai/v2/docs/ember-llm-guide/)**：キャラクターの不変の人格設定（`Profile`）と、日々の交流で蓄積する出来事記憶や長期成長（`Growth`）を分離し、日常会話だけで人格の核が崩れない構造の参考とします。
- <a id="deepseek-harness"></a>**deepseek-harness**：「Everything is a plugin」の設計思想にならい、ツール・プロバイダー・記憶・承認・作業戦略を同一基盤（`ene-plugin-abi`）上のプラグインとして追加・差し替え可能にする拡張構造の参考とします。
