# プラグイン拡張の設計

この文書では [用語集](../terms.md) と [全体アーキテクチャ](../architecture.md) を前提に、ホストとクライアントそれぞれのプラグインの仕組みと、追加できる機能をまとめます。
利用手順は [環境設定・権限・拡張](../features/setup.md)、操作の確認は [作業実行の設計](work.md)、端末能力と知覚は [クライアント設計](client.md) を参照してください。

## 基本方針

- **ホスト用とクライアント用は別物です。** ホスト用は「頭」と「手」、つまりコンパニオンの能力を増やし、クライアント用は「目」と「体」、つまりその端末でできることを増やします。保存場所・仕様・導入先をすべて分け、両方にまたがるパッケージは作りません。両者は既存の `端末能力` と知覚の報告だけでつながります。
- **標準があるものは標準に合わせます。** ツールは MCP、ハーネスは ACP の上位互換、フックは Claude Code の hooks と同じ「JSON を受け取り JSON を返すコマンド」です。
- **宣言で済むものにはコードを書かせません。** 既知の API 形式のプロバイダーや、モーション・3D オブジェクトなどの素材は `plugin.json` の宣言だけで追加できます。
- **サンドボックスは設けません。** 導入時に利用者が内容を確認して信頼する方式で、OpenClaw・VS Code・Claude Code と同じ水準です。

```text
 ┌── クライアント（各 PC で動くデスクトップ） ───────────────────┐
 │  目：その端末で見たものを解釈する                              │
 │  体：アバター・3D・エフェクト・常駐の振る舞い・端末のツール    │
 └──────┬─────────────────────────────────────────┘
        │ 知覚の要約（生データは端末に残る）／端末能力の申告と実行
        ▼
 ┌── ホスト（自分の PC・VPS・自宅サーバー。1 か所） ──────────────┐
 │  プロバイダー：LLM・埋め込み・読み上げ・音声認識の接続先          │
 │  ツール：手が使う道具（MCP）                                      │
 │  ハーネス：手そのもの（ACP ＋ `_ene/*` 拡張）                     │
 │  フック：処理の途中で受け取って加工・観察・反応する                │
 └──────────────────────────────────────────────┘
```

## ホストプラグイン

ホストのデータフォルダー（既定は OS 標準のデータ領域の `ene-host/`、`--state-dir` で変更）の `plugins/<id>/plugin.json` に置きます。
ホストは起動時と設定変更時にフォルダーを読み、有効なプラグインを登録します。有効・無効はどの端末の設定画面からでも切り替えられます。
本体に同梱するプロバイダー（OpenAI 互換・Anthropic・Gemini・VOICEVOX）は組み込みで、プラグインとしては扱いません。

```jsonc
{
  "id": "acme",
  "name": "Acme",
  "version": "1.0.0",
  "providers": [
    // 宣言だけ：既知の API 形式（openai / anthropic / gemini / ollama / voicevox）
    { "id": "acme-llm", "kind": "llm", "api": "openai",
      "endpoint": "https://api.acme.ai/v1",
      "auth": { "header": "Authorization", "prefix": "Bearer " } },
    // 独自 API は子プロセスで実装する
    { "id": "acme-tts", "kind": "tts", "command": ["./acme-tts"] }
  ],
  "mcp_servers": { "acme": { "command": ["./acme-mcp"] } },
  "agents": [{ "id": "acme-agent", "name": "Acme 調査", "command": ["./agent"] }],
  "hooks": { "perception": [["./mask"]], "before_speech": [["./tune"]], "after_tool": [["./log"]] }
}
```

`command` は配列で、先頭がプラグインフォルダーからの相対パスか PATH 上のコマンドです。OS ごとに分ける場合は `{"windows": [...], "linux": [...], "macos": [...]}` と書きます。
子プロセスとは標準入出力の改行区切り JSON-RPC 2.0 で通信します（MCP の stdio と同じ形）。API キーはホストが OS キーチェーンなどで保管し、`initialize` でプラグインへ渡します。
子プロセスはホストのプロセスグループまたは Job Object の下で動き、ホストの終了とともに回収されます。プラグインのコードが各 OS で動くかは作者の責任で、MCP サーバーと同じ慣習（OS ごとのバイナリ、または `uvx`・`npx` などのランタイム）に従います。

| 種類 | 追加できるもの | 仕組み |
| --- | --- | --- |
| プロバイダー | LLM・埋め込み・読み上げ・音声認識の接続先 | 既知の API 形式は宣言だけ。独自 API は子プロセスが `models/list`・`generate`（差分は `generate/delta` 通知）・`synthesize`・`transcribe`・`embed` を実装する |
| ツール | 「手」が使う道具 | 同梱した MCP サーバー。既存の MCP サーバーもそのまま使える |
| ハーネス | 「手」の進め方そのもの | ACP の上位互換（下記） |
| フック | 処理の途中での加工・観察・反応 | イベントの JSON を標準入力で受け取り、判断の JSON を標準出力に返すコマンド |

### ハーネス：ACP ＋ `_ene/*` 拡張

ハーネスは ACP（Agent Client Protocol）と同じメソッドで動きます。ホストはクライアント側、ハーネスはエージェント側です。

- ホスト → ハーネス：`initialize`、`session/new`、`session/prompt`、`session/cancel`
- ハーネス → ホスト：`session/update`（進捗・本文・ツール呼び出しの報告）、`session/request_permission`（ene の承認につながる）

`session/new` では、ホストの組み込み作業ツール・MCP プラグイン・`端末能力` を一つの MCP サーバーとしてハーネスへ渡します。ハーネスからのツール呼び出しは、すべて ene の承認を通ります。

自作のハーネスは、ACP が認める拡張メソッドの形でホストの機能も使えます。ハーネスは `initialize` で `_meta.ene` を宣言した場合にだけこれらを呼べます。

| メソッド | 内容 |
| --- | --- |
| `_ene/generate` | コンパニオンの作業用モデルで生成する。ハーネスが API キーを持つ必要はない |
| `_ene/memory/search` | コンパニオンの記憶を検索する |
| `_ene/skills` | 依頼に関係するスキル記憶を取得する |
| `_ene/report` | 「頭」へ途中経過を伝え、会話で報告させる |

外部の ACP エージェントは拡張を使わない「機能を絞ったハーネス」としてそのまま動きます。利用規約で API を直接呼べないサービスを、その枠の中で使う選択肢として扱います。

### フック

| イベント | 受け取るもの | 返せるもの |
| --- | --- | --- |
| `perception` | 端末からの観測と解釈 | 観測・解釈の一部を消す（個人情報の除去） |
| `before_speech` | 発話の本文とコンパニオン | 話す速さの調整 |
| `before_tool` | ツール名と引数 | 拒否（理由付き）。引数の書き換えはできない |
| `after_tool` | ツール名・成否 | なし（観察のみ） |
| `activated`・`conversation_finished` | コンパニオンと会話の要約 | キャラクターの動作（発話・表情・モーション） |

フックの失敗やタイムアウト（既定 5 秒）は無視して処理を続けます。会話ログや記憶の本文はフックから変更できません。

## クライアントプラグイン

クライアントの設定フォルダー（既定は OS 標準の領域の `ene/`、`--config-dir` で変更）の `plugins/<id>/` に置くか、設定画面から取り込みます。
クライアントは組み込みの JavaScript エンジン（QuickJS）でプラグインを動かすため、同じプラグインが Windows と Linux で同じように動きます。
スマホは別のクライアントとして作るため、このプラグインの対象外です。

```jsonc
// plugins/party/plugin.json
{
  "id": "party",
  "name": "パーティー",
  "version": "1.0.0",
  "main": "main.js",
  // 任意：OS 機能を足すネイティブ拡張
  "native": { "windows": "native/party.dll", "linux": "native/libparty.so" },
  "motions": { "wave": "motions/wave.vrma" },
  "assets": ["paper.png", "hat.glb", "sparkle.wgsl"]
}
```

```js
// plugins/party/main.js
export function start(ene) {
  ene.tools.register({
    name: "confetti",
    description: "紙吹雪を降らせる",
    run: async () => {
      const fx = await ene.scene.particles({ texture: "paper.png", count: 200, attach: "avatar.head" });
      setTimeout(() => fx.remove(), 3000);
    },
  });
  ene.on("pointer", (p) => ene.avatar.lookAt(p));
}
```

| 領域 | API | 内容 |
| --- | --- | --- |
| アバター | `ene.avatar` | モーション・表情・視線・位置・窓の上に座る |
| シーン | `ene.scene` | 3D オブジェクト（glTF）の追加と骨への取り付け、パーティクル、独自シェーダー（WGSL）、移動・回転・拡大縮小のアニメーション |
| 発話 | `ene.speak` | キャラクターに話させる（読み上げはホスト経由） |
| ツール | `ene.tools.register` | コンパニオンが使えるツールを `端末能力` として申告する |
| 目 | `ene.on("observation")`・`ene.perception.report` | 端末の観測を受け取って解釈し、要約だけをホストへ送る |
| イベント | `ene.on(...)` | 毎フレーム・ポインター・前面ウィンドウ・アイドル・画面ロックなど |
| ネイティブ拡張 | `ene.native` | 同梱したネイティブ拡張の関数を呼び、イベントを受け取る |

描画はすべて ene のレンダラー（wgpu）が行い、プラグインは素材と命令を渡すだけなので、OS による違いはありません。重い計算はシェーダーで行います。
JavaScript は本体のプロセスで動きます。例外や無限ループは QuickJS の中で捕まえて止めるので、プラグインの誤りで本体が落ちることはありません。

### ネイティブ拡張

組み込みの JavaScript でできないこと（グローバルな入力イベント、特定アプリや機器との連携、重い処理）は、Rust・C・C++ などで作った `.dll`/`.so` で足します。Godot の GDExtension や Node の N-API と同じく、ene が決めた小さな C の窓口だけを使い、QuickJS には触れません。そのため QuickJS の更新で作り直す必要はありません。

```c
// ene が呼ぶ入口。ene の関数表を受け取り、拡張の関数表を返す
const EneExtension *ene_extension_init(const EneHost *host);
// call(name, json) -> json と、host->emit(event, json) によるイベント通知だけで連携する
```

ネイティブ拡張は、ene が管理する拡張用プロセスに読み込まれます（VS Code の Extension Host と同じ方式）。`ene.native.call("hotkeys.register", {...})` や `ene.native.on("hotkey", ...)` の中継は ene が行うので、作者がプロセスや通信を意識する必要はありません。拡張が落ちても本体は動き続け、拡張用プロセスを再起動して設定画面で知らせます。呼び出しは 1 回あたり数十マイクロ秒かかるため、OS イベントや機器の操作に使い、毎フレームの処理は JavaScript かシェーダーで行います。

OS ごとの違いは拡張の中で吸収します。Rust なら入力イベントやウィンドウ操作の各 OS 対応をまとめたクレートを使い、同じソースを OS ごとにビルドするのが簡単です。

プラグインが自分の判断で行う演出には承認をかけません。コンパニオンがツールとして呼ぶ場合も既定では自動で許可し、プラグインが `confirm: true` を宣言したツール（キー入力やファイル削除など）だけを [操作の確認](work.md#操作の確認) の対象にします。
今の OS 用のネイティブ拡張がないプラグインでは `ene.native` が使えず、それを使うツールは申告されません。
