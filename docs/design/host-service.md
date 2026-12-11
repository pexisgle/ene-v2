# キャラクターとコンパニオンの API を作り直す変更計画

この文書は、`HostService` を作り直し、キャラクターを「配布用の素材」、コンパニオンを「自分の設定を持つ実体」に分ける変更の方針、決定事項、作業項目をまとめた計画です。**一部だけ実装しています**（2026-12-12 時点）。実装が終わったら、残すべき内容を [ホスト API](../api.md)・[クライアント設計](client.md)・[心と記憶](mind.md) へ移して、この文書を削除します。

記憶・心の操作は開発用の `DebugService` へ移し、プレビューは削除しました（[作業実行の設計](work.md)）。購読の作り直し（`Cursor`・`SubscribeRequest`・`GetSnapshot` の削除）と、包むだけのメッセージの削除は実装済みです。

コンパニオンが自分の心・姿・声を持つ形（作業項目 2・3・5・11）も実装済みです。`character_id`・`AvatarOverride`・`VoiceOverride`・`PutCharacter` はなくなり、素材は取り込みで登録するだけ、書き出しはコンパニオンから行います。`PutCompanion` は古い `revision` での保存を断ります。実装で次の点を変えています。

- 声は今の `voice`（話者）と `VoiceTuning` のままです。`Voice` への置き換えは [モデルプロバイダの計画](model-providers.md) と一緒に行います。
- 姿は今のホスト上のパスのままです。`GetAvatar` と ID での保存（作業項目 4・9）は残っています。
- モニターと位置はもともとクライアントの配置ファイルに保存しているため、ホストからはなくしました。大きさは `Companion.size_percent` に残っています（作業項目 10 の残り）。
- 設定画面では、素材を選ぶたびにその素材にある要素を写します。順に選べば、心・姿・声を別々の素材から組み合わせられます。
- 削除でまとめて消すこと（作業項目 6）、`history_erased`（7）、`ErrorDetail`（8）は残っています。

## 方針

- **キャラクターは配布用の素材です。** 「心」「姿」「声」をひとまとめにしたもので、一部だけでも構いません。
- **コンパニオンは、自分の心・姿・声を持ちます。** 複数のキャラクターから選んで、コピーして作ります。
- コピーした後は、元のキャラクターとつながりません。キャラクターを消しても、コンパニオンは変わりません。
- 画面での位置と大きさは、端末ごとに決めます。
- 後方互換性は考えません。

```text
キャラクター A ── 心 ──┐
キャラクター B ── 姿 ──┼─ コピー → コンパニオン（心・姿・声＋会話・記憶・モデル）
キャラクター C ── 声 ──┘                  │
                                          └─ 書き出し → 配布用のファイル
```

## 今の問題

| 問題 | 内容 |
| --- | --- |
| 考え方と実装が違う | コンパニオンは 1 つのキャラクターを参照する。キャラクターを変えると全員が変わり、要素を組み合わせられない |
| 上書きの仕組みが複雑 | キャラクターの値を使うために、`AvatarOverride` と `VoiceOverride` がある |
| 別の PC でアバターが出ないことがある | 表示にも書き出しを使うため、再配布できない VRM は送られない |
| ホストの PC のパスを使う | VRM をパスで指定するため、別の PC からは選べない |
| ほかの変更を消すことがある | 大きさを変えるだけでも、コンパニオン全体を保存し直す。古い内容かどうかも確かめない |
| 位置と大きさがホストに保存される | 画面の違う PC でも同じ配置になる |
| 削除しても会話や記憶が残る | コンパニオンと予定だけを消している |
| エラーを英語の文章で見分けている | 文を変えると、日本語の説明が出なくなる |
| 使われていないものがある | 通知の途中からの受け直しと、`Notice.memory_status` |

## API

```proto
service HostService {
  rpc Subscribe(Empty) returns (stream Event);          // 状態の通知

  rpc PutCompanion(Companion) returns (Companion);
  rpc DeleteCompanion(Id) returns (Empty);
  rpc GetAvatar(Id) returns (Avatar);                   // 表示する姿を受け取る

  rpc ImportCharacter(CharacterPackage) returns (Character);  // 素材に加える
  rpc ExportCharacter(ExportRequest) returns (ExportResult);  // コンパニオンから作る
  rpc DeleteCharacter(Id) returns (Empty);
}

// ホストに登録された素材。変更はできない。
message Character {
  string id = 1;
  string name = 2;
  optional Profile profile = 3;     // 心。なければ含まれない
  string avatar = 4;                // 姿の ID。空なら含まれない
  repeated Voice voices = 5;        // 声。空なら含まれない
}

message Companion {
  string id = 1;                    // 空なら新しく作る
  int64 revision = 2;
  string name = 3;
  Profile profile = 4;
  repeated ModelSelection models = 5;
  bool resident = 6;
  string avatar = 7;                // 姿の ID。空なら表示しない
  repeated Voice voices = 8;
  WorkSelection work = 9;
}

message Profile {                   // 今の形から name を除く
  string persona = 1;
  string speech = 2;
  repeated string facets = 3;
  repeated string examples = 4;
  repeated string background = 5;
  repeated string expressions = 6;
}

// 配布用のファイル
message CharacterPackage {
  uint32 version = 1;
  string name = 2;
  optional Profile profile = 3;
  bytes avatar = 4;                 // VRM の中身
  repeated Voice voices = 5;
}

message ExportRequest {
  string companion_id = 1;
  bool profile = 2;                 // 含めるもの
  bool avatar = 3;
  bool voices = 4;
}
message ExportResult {
  CharacterPackage package = 1;
  repeated string warnings = 2;
}

message Avatar {
  bytes vrm = 1;
}
```

`Voice` は [モデルプロバイダを統一する変更計画](model-providers.md#保存声はエンジンとセットで持つ)、`WorkSelection` は [設定の API を作り直す変更計画](settings-service.md#作業の担当) で定めたものです。

### 今の RPC の移動先

| 今 | 変更後 |
| --- | --- |
| `GetSnapshot` | 廃止。`Subscribe` の最初の通知で同じものが届く |
| `PutCharacter` | 廃止。編集はコンパニオンで行い、配布するときに書き出す |
| `Preview` | 廃止 |
| `GetMind`・`PutMind`・`SearchMemories`・`ChangeMemory` | `DebugService` |
| そのほか | 同じ名前で残す |

## コンパニオン

### 作る・変える

- コピーはクライアントが行います。素材の値を `Companion` に入れて `PutCompanion` を呼ぶだけで、専用の RPC は作りません。
- 心・姿・声は、別々の素材から選べます。作った後に、一部だけ選び直すこともできます。心を空にして、一から書くこともできます。
- 名前は `Companion.name` の 1 つだけです。AI への指示にもこの名前を使います。作るときの初期値は、心を選んだ素材の名前です。
- `PutCompanion` は、`revision` が保存済みのものと違えば断ります。新しく作るときは 0 です（[古い内容での上書きを断る](settings-service.md#古い内容での上書きを断る)）。
- 姿の ID は、ホストに保存されているものだけを受け付けます。

### 消す

| 消すもの | 残すもの |
| --- | --- |
| 設定、会話、要約、個別の記憶、心の状態、スキル、予定、作業の記録、窓の見張り | 共有の記憶（ほかのコンパニオンも使うため）、監査記録 |

- 1 つのトランザクションで消します。
- 会話中・作業中は、今と同じく断ります。記憶の整理は取り消してから消します。
- 消した後に遅れて届いた結果は保存しません。
- 確認の画面に、会話と記憶も消えて元に戻せないことを表示します。

## キャラクター（素材）

- 取り込みのたびに新しい素材になります。上書きはしません。直したいときは、取り込み直して古いほうを消します。
- 心・姿・声のどれか 1 つは必要です。
- いつでも消せます。使っているコンパニオンがいても構いません。
- 書き出しはコンパニオンから行います。会話、記憶、心の状態、API キーは含めません。
- 再配布の許可を確かめるのは、**書き出すときだけ**です。許可を確認できない VRM は今と同じく除き、`warnings` で伝えます。
- 同梱のキャラクターは、今と同じく状態が空のときに、素材とコンパニオンの両方として登録します。

## 姿（VRM）

- ホストは、VRM を中身から作った ID（SHA-256）で保存します。同梱の VRM も同じように扱い、パスでの指定はなくします。
- クライアントは `GetAvatar` で受け取り、ID を名前にして手元に保存します。受け取った中身が ID と合わなければ使いません。**手元のホストでも別の PC のホストでも、同じ動き**です。
- `GetAvatar` では、再配布の許可を確かめません。利用者自身の画面に出すだけで、配布ではないためです。渡すのは、素材かコンパニオンが使っている VRM だけです。
- 利用者が VRM ファイルを選んだら、クライアントは姿だけの素材として `ImportCharacter` で送り、返ってきた ID をコンパニオンに設定します。
- どこからも使われなくなった VRM は、ホストの起動時に消します。
- 大きさの上限（32 MiB）と VRM の検査は変えません。

## 位置と大きさ

モニター、位置、大きさを、クライアントの設定ファイルに保存します。ホストとコンパニオンの組ごとに 1 つです。同梱のコンパニオンの ID は、どのホストでも同じためです。

決めていなければ、今と同じく端末の「表示サイズ」と既定の位置を使います。

## 状態の通知

```proto
message Event {
  oneof payload {
    Snapshot snapshot = 1;
    Message message = 2;
    TextDelta delta = 3;
    TurnState turn = 4;
    Approval approval = 5;
    Activation activation = 6;
    Notice notice = 7;
    Empty history_erased = 8;       // 画面の会話履歴を空にする
  }
}
message Snapshot {
  string host_version = 1;
  repeated Character characters = 2;
  repeated Companion companions = 3;
  repeated Approval approvals = 4;
  repeated Device devices = 5;
  repeated Activation activations = 6;
  repeated ActiveTurn active_turns = 7;
}
message Notice {
  string companion_id = 1;
  string text = 2;
}
```

- つなぐと、最初に必ず `Snapshot` が届きます。その後は変化だけが届きます。キャラクターやコンパニオンの設定が変わったときは、`Snapshot` を送り直します。
- 途中から受け直す仕組み（`Cursor`、`SubscribeRequest`、ホストの再送用の記録）はなくします。クライアントは使っておらず、つなぎ直せば `Snapshot` が届くためです。
- 購読の開始と `Snapshot` の作成は、今と同じくアクターの中で続けて行います。その間の変化を取りこぼさないためです。
- つなぎ直したクライアントは、前の接続の表示を捨てて `Snapshot` から作り直します。
- 通知が追いつかないときは、今と同じく `Snapshot` を送り直します。

## エラー

すべてのサービスで、エラーに種類を付けます。クライアントは種類を見て日本語の説明を出します。

```proto
message ErrorDetail {
  ErrorReason reason = 1;
  string subject = 2;       // 対象の名前など。表示してよいものだけ
}
enum ErrorReason {
  ERROR_REASON_UNSPECIFIED = 0;
  ERROR_REASON_CHANGED_ELSEWHERE = 1;   // ほかの端末で変更された
  ERROR_REASON_COMPANION_TALKING = 2;   // 会話中
  ERROR_REASON_COMPANION_WORKING = 3;   // 作業中
  // ほかの種類は、今クライアントが説明している文章と 1 対 1 で決める
}
```

- 知らない種類なら「操作に失敗しました」と表示します。ホストの英語の文章は画面に出しません。
- 内部のエラー、API キー、会話や記憶の内容は、今と同じく含めません。

## 設定画面

```text
コンパニオン                             [コンパニオンを追加]
┌──────────────────────────────────────┐
│ ミカ   常駐中          [編集] [書き出す] […] │
└──────────────────────────────────────┘

キャラクター（素材）                     [ファイルから取り込む]
┌──────────────────────────────────────┐
│ キャラクター A   心・姿・声  [これで作る] [削除] │
│ キャラクター B   姿           [これで作る] [削除] │
└──────────────────────────────────────┘
```

- 「コンパニオンを追加」では、心・姿・声をそれぞれ素材から選びます。
- 「これで作る」は、その素材にある要素をすべて選んだ状態で始めます。
- 編集画面では、心・姿・声の値をそのまま変えられます。「素材から選び直す」で、一部だけ置き換えられます。
- 「位置と大きさ」には「この端末だけの設定」と表示します。

プラグインの `ene.avatar` などにある `character` という引数は、コンパニオンの ID を指します。この変更では名前を変えません。

## 作業項目

1. **通信の確認**：Connect のエラーに `ErrorDetail` を付けて、クライアントで読めるか確かめる。できなければ、応答のヘッダーで送る。
2. **API**：`crates/ene-rpc/proto/host.proto` を上の形に変える。
3. **ホストの設定**（`configuration.rs`・`character.rs`）：コンパニオンに心・姿・声を持たせる。会話（`chat/dialogue.rs`）と声（`voice/mod.rs`）も、キャラクターではなくコンパニオンから読む。
4. **姿**（`character.rs`）：ID での保存、`GetAvatar`、起動時の掃除を加える。同梱のもの（`character/bundled.rs`）も ID で保存する。
5. **取り込みと書き出し**（`character.rs`）：素材の登録だけにし、書き出し元をコンパニオンに変える。
6. **削除**（`configuration.rs`・`configuration/storage.rs`）：コンパニオンのデータをまとめて消す。
7. **通知**（`actor.rs`）：`Cursor` と再送用の記録を削除する。履歴の消去で `history_erased` を送る。
8. **エラー**：種類を付け、クライアントの `explain`（`network/requests.rs`）を置き換える。
9. **クライアントの表示**（`overlay/models.rs`・`network/avatar_models.rs`）：`GetAvatar` に一本化し、パスからの読み込みを削除する。開発用の `override_model` は残す。
10. **位置と大きさ**（`overlay/desktop/layout.rs`・`window/menu.rs`）：端末の設定ファイルに保存する。
11. **設定画面**（`settings/characters.rs`・`companions.rs`・`character_form.rs`・`save.rs`）：上の形に作り直す。初期設定（`network/settings.rs`）も、`GetSnapshot` を使わず購読で届いたものを使う。
12. **テスト**
    - 3 つの素材から作ったコンパニオンが、元の素材を消しても変わらない。
    - 古い `revision` での保存を断り、保存済みの内容が変わらない。
    - 再配布できない VRM を、`GetAvatar` では受け取れ、書き出しでは除く。
    - どこからも使われていない ID や、ID の形をしていない文字列で、ファイルを読み出せない。
    - 使用中の VRM は起動時に消えない。
    - 書き出したファイルに、会話・記憶・API キーが含まれない。
    - コンパニオンを消すと会話と個別の記憶も消え、共有の記憶とほかのコンパニオンのデータは残る。遅れて届いた結果が保存されない。
    - 大きさを変えても、ホストの設定が変わらない。
    - 購読の開始と同時に起きた変化を取りこぼさない。
13. **文書**：[ホスト API](../api.md)、[クライアント設計](client.md)、[心と記憶](mind.md)、[プラグイン拡張](plugins.md)、ルートの [README](../../README.md) を更新する。
14. `cargo fmt --all -- --check`、`cargo clippy --workspace`、`cargo nextest run --workspace` を通す。

声の項目は [モデルプロバイダを統一する変更計画](model-providers.md) の作業項目 7 と、`Companion.work` は [設定の API を作り直す変更計画](settings-service.md) の作業項目 6 と同時に行います。
