# 設定の API を作り直す変更計画

この文書は、`SettingsService` を作り直す変更の方針、決定事項、作業項目をまとめた計画です。実装が終わったら、残すべき内容を [作業実行の設計](work.md)・[プラグイン拡張](plugins.md)・[ホスト API](../api.md) へ移して、この文書を削除します。

**実装の状況**（2026-12-12 時点）：作業項目の 2（ルールの相手と引数、カードと同じ「常に許可」）、3（取り消し）、4（`trust_read_only`）、7（`revision` の確認。全設定の保存に共通で入れた）、8（zip のプラグイン）、9（ホストを止めない消去）、10（クライアント）と 11 のテストは実装済みです。作業項目 5 は API キーを `PutConnection` に統合したところまでで、`Connection` を種類ごとの型に分けることと `last_test` は残っています。MCP のツール一覧は `McpTools` を廃止して接続テスト（今の `Probe`）の結果に含めました。モデルの一覧と導入は `ProviderService` へ移しました（[モデルプロバイダを統一する変更計画](model-providers.md)）。接続テストは MCP と同じ 1 つの `Probe` のまま残し、`TestConnection` への改名はしていません。作業項目 6（`Companion.work`）は、作業の役割を普通の `ModelSelection` のままにし、エージェントの接続も選べる形で済ませました。消去の「番号」は持たず、取り消したターン・作業・記憶の整理をメモリー上から消すことで、後から届いた結果を捨てています（どの結果も、保存の前に自分のターンや作業がまだあるかを確かめるため）。

モデルの提供元は [モデルプロバイダを統一する変更計画](model-providers.md)、監査記録は開発用の `DebugService`（[作業実行の設計](work.md)）、キャラクターとコンパニオンは [キャラクターとコンパニオンの API を作り直す変更計画](host-service.md) で扱います。

## 方針

- **許可は、利用者が画面で見た範囲より広がらないようにします。**
- 中身が変わったものは、もう一度利用者に確かめます。
- 1 つの変更は 1 回の RPC で終わらせます。片方だけ保存された状態を作りません。
- 設定の変更や履歴の消去で、ホストを止めません。
- 後方互換性は考えません。

## 今の問題

| 問題 | 内容 |
| --- | --- |
| 「常に許可」が広すぎる | 操作名だけを保存する。コマンドを 1 回許可すると、以後どんなコマンドも確認なしで動く |
| 別の相手にもルールが効く | MCP サーバー A の `create_issue` を許可すると、B の同じ名前のツールも許可される |
| MCP の自己申告を信じている | 「読み取り専用」と名乗ったツールは、確認なしで動く |
| プラグインを入れ替えても有効のまま | 新しい中身を確かめずに動く |
| 履歴を消すとホストが終了する | リモートのホストでは何も起きず、説明も出ない |
| プラグインのコピー中は、ホスト全体が待つ | コピーの完了をアクターの中で待っている |
| リモートのホストにプラグインを入れられない | ホスト側のフォルダの場所を指定する形になっている |
| 接続と API キーの保存が別 | 片方だけ成功することがある |
| 後から保存したほうが必ず勝つ | `revision` はあるが、保存するときに確かめていない |
| `Connection` の項目が多すぎる | MCP・検索・エージェントの項目が 1 つの型に混ざっている |

## API

```proto
service SettingsService {
  rpc Get(Empty) returns (Settings);

  // 承認
  rpc PutPolicy(Policy) returns (Policy);
  rpc PutRule(Rule) returns (Rule);
  rpc DeleteRule(Id) returns (Empty);

  // 外部との接続
  rpc PutConnection(ConnectionChange) returns (Connection);
  rpc DeleteConnection(Id) returns (Empty);
  rpc TestConnection(Id) returns (ConnectionTest);

  // プラグイン
  rpc PutPlugin(PluginChange) returns (Plugin);
  rpc DeletePlugin(Id) returns (Empty);

  // ホスト全体
  rpc PutResourceLevel(ResourceLevel) returns (Empty);
  rpc EraseHistory(Empty) returns (Empty);
}

service ChatService {
  // Send・GetHistory に加える
  rpc Answer(ApprovalAnswer) returns (Empty);
}

message Settings {
  Policy policy = 1;
  repeated Rule rules = 2;
  repeated Connection connections = 3;
  repeated ConnectionPreset presets = 4;   // 追加できる接続の候補
  repeated Plugin plugins = 5;
  ResourceLevel resource_level = 6;
}
```

### 今の RPC の移動先

| 今 | 変更後 |
| --- | --- |
| `PutConnection`、`SetCredential` | `PutConnection` |
| `Probe`、`McpTools` | `TestConnection` |
| `ResetHistory` | `EraseHistory` |
| `Answer` | `ChatService.Answer`（設定ではなく、会話中のやり取りのため） |
| `AuditHistory` | `DebugService.AuditHistory` |
| `ListProviders`、`Models`、モデルの接続と接続テスト | `ProviderService` |

### 古い内容での上書きを断る

- `PutPolicy`・`PutRule`・`PutConnection` は、渡された `revision` が保存済みのものと違えばエラーにします。新しく作るときは 0 です。確認と保存は同じトランザクションで行います。
- 断られたクライアントは設定を読み直し、入力中の内容を残したまま「ほかの端末で変更されました」と伝えます。

## 承認

モードの動きと、`deny`＞`ask`＞`allow` の順は変えません。

```proto
message Rule {
  string id = 1;
  int64 revision = 2;
  RuleEffect effect = 3;
  string receiver = 4;         // 相手。空ならすべて
  string operation = 5;        // 操作名
  string pattern = 6;          // 対象のパスやコマンド。空ならすべて
  string arguments_json = 7;   // 空でなければ、この引数と同じときだけ
}

message Approval {
  // 今の項目に加える
  Rule always = 12;            // 「常に許可」で保存されるルール。なければボタンを出さない
}
```

### ルールに相手を加える

- `receiver` には、承認が結び付けている受け取り先（`mcp/<接続の ID>`、`workspace/<フォルダ>`、`device/<端末の ID>` など）をそのまま使います。
- 設定画面では、相手を名前で選べるようにします。「すべての相手」も選べます。
- ルールの ID は、相手・操作名・対象・引数から作ります。
- 今のルールのうち `allow` は、範囲が広すぎるため引き継ぎません。`ask` と `deny` は、すべての相手に効くルールとして残します。

### 「常に許可」の範囲

| 操作 | 許可する範囲 |
| --- | --- |
| コマンドの実行（引数に `command`・`cmd`・`script` があるもの） | **同じ相手・同じ操作・同じ引数**のときだけ |
| それ以外 | 同じ相手・同じ操作 |

- 保存するルールはホストが作り、`Approval.always` に入れて送ります。カードにはその範囲を表示し、選ばれたら**表示したものをそのまま**保存します。
- 引数の比較には、承認と同じ正規化した値を使います。
- `ask` のルールで確認になったときは、「常に許可」を出しません。`ask` のほうが優先され、押しても効かないためです。
- 引数には個人の情報が入ることがあります。ルールの引数はログと監査記録に残しません。

承認カードに加える「この作業の間は許可」は、[画面操作をクライアントプラグインにする変更計画](computer-use.md#承認) で扱います。

### MCP の「読み取り専用」

- 利用者が信頼した接続（`trust_read_only`）でだけ、`readOnlyHint` を読み取り専用として扱います。初期値はオフです。
- オフなら、読み取り専用と名乗るツールもほかと同じく確認します。
- プラグインの MCP サーバーは、プラグインを有効にした時点で信頼したものとします。どちらも同じ作者のプログラムで、すでにホスト上で動いているためです。

### 中身が変わったら許可を取り消す

| 出来事 | 扱い |
| --- | --- |
| MCP の接続先・コマンドなどを変えた | その接続への `allow` を削除し、`trust_read_only` をオフにする |
| 接続を削除した | その接続へのルールをすべて削除する |
| プラグインを入れ替えた | 無効に戻し、その MCP サーバーへの `allow` を削除する |
| プラグインを削除した | その MCP サーバーへのルールをすべて削除する |

どの場合も、その相手の承認待ちは失効させ、実行の直前の確認でも拒否します。変更前に得た承認を、変更後の相手に使わないためです。

## 外部との接続

```proto
message Connection {
  string id = 1;
  int64 revision = 2;
  string name = 3;
  bool enabled = 4;
  bool credential_configured = 5;
  optional string credential_env = 6;   // API キーを環境変数から読むとき
  ConnectionTest last_test = 7;         // 設定を変えたら消える
  oneof kind {
    McpHttp mcp_http = 8;
    McpStdio mcp_stdio = 9;
    WebSearch search = 10;
    Agent agent = 11;
  }
}
message McpHttp {
  string endpoint = 1;
  map<string, string> headers = 2;
  string auth_header = 3;
  McpToolScope tools = 4;
  bool trust_read_only = 5;
}
message McpStdio {
  string command = 1;
  repeated string args = 2;
  string cwd = 3;
  map<string, string> env = 4;
  string secret_env_var = 5;
  McpToolScope tools = 6;
  bool trust_read_only = 7;
}
message WebSearch {
  string engine = 1;                    // "brave"、"searxng" など
  string endpoint = 2;
}
message Agent {
  string command = 1;
  repeated string args = 2;
  string cwd = 3;
  string plugin_id = 4;                 // プラグインのエージェントのとき
}

message ConnectionPreset {
  string label = 1;
  string signup_url = 2;
  Connection connection = 3;            // 入力欄の初期値
}

message ConnectionChange {
  Connection connection = 1;
  optional string secret = 2;           // 未指定なら変えない。空なら消す
}

message ConnectionTest {
  Status status = 1;                    // 今の ProbeResult.Status と同じ
  string message = 2;
  repeated McpTool tools = 3;
}
message McpTool {
  string name = 1;
  bool read_only = 2;                   // サーバーの自己申告
}
```

- `PutConnection` は、新しい API キーをキーチェーンの別の場所に書いてから、接続とキーの場所を 1 回で保存します。失敗したら、新しいキーを消して元のままにします。成功したら古いキーを消します。
- API キーは応答にも記録にも含めません。
- URL だけを変えたときはキーを残し、ほかの送り先の変更ではキーを消す動きは今と同じです。`secret` が指定されていれば、それを使います。
- `credential_configured` と `last_test` はホストが決めます。`PutConnection` で渡されても無視します。
- Web 検索で有効にできるのは、今と同じく 1 件だけです。
- `TestConnection` は、MCP なら使えるツールの一覧も返します。テスト中に設定が変わったら、結果を保存せずエラーにします。

### 作業の担当

エージェントは `ProviderService` の一覧に入らないため、`ModelSelection.provider_id` では選べません。作業の役割だけ、モデルとエージェントのどちらかを選べる形にします。

```proto
message WorkSelection {
  oneof worker {
    ModelSelection model = 1;
    string agent_id = 2;                // Agent の Connection.id
  }
}
message Companion {
  repeated ModelSelection models = 5;   // 作業以外の役割
  WorkSelection work = 9;               // 作業の役割
}
```

- `work` がなければ、今と同じく対話のモデルを使います。
- 安全判定のモデルを割り当てていないときは、作業のモデル、対話のモデルの順に使います。作業がエージェントなら飛ばして、対話のモデルを使います。エージェントに操作の可否は判定させません。
- 保存するとき、`agent_id` がエージェントの接続でなければエラーにします。`models` に作業の役割があるときも同じです。
- 選んだエージェントが無効なら、作業はエラーになります。対話のモデルに黙って切り替えません。
- 担当に選ばれているエージェントの接続は削除できません。エラーで、選んでいるコンパニオンの名前を返します。
- 設定画面では、モデルとエージェントを 1 つの一覧に並べます。エージェントを選んだときは、モデルの設定（推論の深さなど）を出しません。

## プラグイン

```proto
message PluginChange {
  string id = 1;               // archive があれば空でよい
  optional bool enabled = 2;   // 未指定なら変えない
  optional bytes archive = 3;  // プラグインのフォルダの zip
}
```

クライアントは、選ばれたフォルダを zip にして送ります。手元のホストでもリモートのホストでも同じです。ID は `plugin.json` から決めます。

1. **確かめる**：zip を一時フォルダに展開し、`plugin.json` を検査する。フォルダの外へ出るパス、リンク、大きすぎるもの、ファイルが多すぎるものは断る。
2. **止める**：古いプラグインを無効にし、その子プロセスをすべて止める。
3. **入れ替える**：フォルダを置き換える。失敗したら古いフォルダに戻す。
4. **待つ**：新旧どちらでも、無効のままにする。利用者が有効にすると動く。

- `archive` と `enabled: true` を同時に渡されたら断ります。
- 展開・検査・コピーはアクターの外で行い、その間も会話を続けられるようにします。同じプラグインの変更は 1 つずつ順番に行います。
- プラグインのフォルダを利用者が直接書き換えたことは検知しません。

## 履歴の消去

消すものは今と同じで、**全コンパニオンの会話・作業・記憶・心の状態・スキル**です。キャラクター、設定、予定、監査記録は残します。

1. 新しい返事と作業を受け付けるのを止める。
2. 進行中の返事・作業・読み上げ・記憶の整理を取り消し、終わるのを待つ。
3. 承認待ちを失効させる。
4. 1 つのトランザクションでデータを消し、メモリー上の会話と状態も空にする。
5. 受け付けを再開し、全クライアントに [`history_erased`](host-service.md#状態の通知) を送って画面の履歴を空にする。

- 待つ間もアクターは止めません。
- 消去の前に始まった処理の結果が後から届いても、保存しません。消去のたびに番号を変え、番号が違うものを捨てます。
- 今の消去の印（`reset-history`）は残し、データが完全に消えたら外します。途中でホストが落ちたときは、次の起動で消去を終わらせます。途中で失敗したときは印を外し、エラーを返します。
- リモートのホストでも使えます。確認の画面には、対象のホストの名前と、記憶やスキルも消えることを表示します。
- 起動時のオプション `--reset-history` は変えません。

## 作業項目

1. **API**：`host.proto` を上の形に変え、`Answer` を `ChatService` へ移す。
2. **ルール**（`ene-core/src/policy.rs`・`approval.rs`）：相手と引数を加え、「常に許可」のルールをカードと一緒に作る。
3. **許可の取り消し**：接続とプラグインの変更に合わせて、ルールと承認待ちを消す。
4. **MCP**（`work/runner.rs`）：`trust_read_only` を見るようにする。
5. **接続**（`configuration.rs`・`configuration/credential.rs`）：種類ごとの型に分け、API キーの保存を 1 回にまとめる。
6. **作業の担当**（`actor.rs`・`configuration.rs`・`work/runner.rs`・`ene-rpc/src/roles.rs`）：`Companion.work` を加え、モデルとエージェントの選択を分ける。[モデルプロバイダを統一する変更計画](model-providers.md) の `provider_id` への変更と同時に行う。
7. **上書きの確認**：`revision` を確かめて保存する。
8. **プラグイン**（`plugins/mod.rs`）：zip の受け取りと、アクターの外での入れ替えにする。
9. **履歴の消去**（`server/history.rs`）：ホストを止めずに消す。
10. **クライアント**：接続・承認・プラグインの設定画面、承認カード、履歴の消去を新しい API に合わせる。
11. **テスト**
    - エージェントを作業の担当に選べる。安全判定には使われず、使用中は削除できない。
    - あるコマンドを「常に許可」しても、別のコマンドは確認になる。
    - ある MCP サーバーへの許可が、別のサーバーの同じ名前のツールに効かない。
    - カードに表示したルールと、保存したルールが同じになる。
    - 信頼していない MCP の「読み取り専用」のツールは確認になる。
    - 接続先を変えると、前の許可と承認待ちが使えなくなる。
    - プラグインを入れ替えると無効になる。展開先の外へ書く zip を断る。
    - 古い `revision` での保存を断り、保存済みの内容が変わらない。
    - API キーの保存に失敗したら、接続も元のままになる。キーが応答と記録に出ない。
    - 履歴を消した後もホストが動き続け、遅れて届いた返事や記憶が保存されない。
12. **文書**：[作業実行の設計](work.md)、[プラグイン拡張](plugins.md)、[環境設定](../features/setup.md)、[ホスト API](../api.md) を更新する。
13. `cargo fmt --all -- --check`、`cargo clippy --workspace`、`cargo nextest run --workspace` を通す。

## 実装時に決める値

| 値 | 初期値の案 |
| --- | --- |
| プラグインの zip の上限 | 32 MiB（RPC が受け取れる大きさも合わせて確かめる） |
| 展開後の上限 | 128 MiB、2,000 ファイル |
