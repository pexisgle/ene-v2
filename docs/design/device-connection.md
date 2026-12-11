# 端末の接続を 1 本にまとめる変更計画

この文書は、`ClientService` を作り直し、端末とホストのやり取りを 1 本の接続にまとめる変更の方針、決定事項、作業項目をまとめた計画です。**まだ実装していません**（2026-12-11 時点）。実装が終わったら、残すべき内容を [クライアント設計](client.md)・[作業実行の設計](work.md)・[ホスト API](../api.md) へ移して、この文書を削除します。

音声の送受信（`VoiceService`）と、画面の状態の通知（`HostService.Subscribe`）は別の接続のまま残します。音声の変更は [音声入力と割り込みを作り直す変更計画](voice-input.md) を参照してください。

## 方針

- **つながっている間だけ、使える端末とします。**
- 端末は「できること」を申告して、頼まれたことを実行します。許可・承認・見張りの設定はホストが管理します。
- ホストは、頼んだ操作を途中で取り消せます。
- 同じことを 2 回実行しません。実行したかどうかわからないときは、そう報告します。
- 後方互換性は考えません。

## 今の問題

| 問題 | 内容 |
| --- | --- |
| 実行中の操作を取り消せない | ホストが作業や返事を止めても、端末には伝わらない。コマンドは最長 60 秒動き続ける |
| 切断がわからない | 一度登録した端末は、ホストの再起動まで「ある」ことになる。つながっていない端末への操作は、ほとんどが最長 3 分待つ |
| 目がオフだと、触られたことが伝わらない | アバターのクリックも `ReportPerception` で送っている |
| 同じ画面を何度も送る | コンパニオンの数だけ、画像の送信と判断を繰り返す |
| 窓の見張りが端末に 1 つだけ | 別のコンパニオンが `eye.watch` を設定すると、前のものが消える。クライアントを再起動しても消える |
| `Device` に申告と許可が混ざる | `capabilities`・`declared_capabilities`・`granted_names` が並び、`eyes_enabled` も `eye.watch` の有無と重なる |

## API

```proto
service ClientService {
  rpc Connect(stream DeviceMessage) returns (stream HostMessage);
  rpc SetCapability(CapabilityGrant) returns (Device);      // 利用者が許可を変える
  rpc Activate(ActivationRequest) returns (Activation);     // 呼び出す
}

message DeviceMessage {
  oneof payload {
    DeviceHello hello = 1;        // 最初に必ず送る。内容が変わったら送り直す
    OperationClaim claim = 2;     // 引き受けたい
    OperationResult result = 3;   // 終わった
    Perception perception = 4;    // 画面の様子
    Touch touch = 5;              // アバターが触られた
  }
}

message HostMessage {
  oneof payload {
    DeviceOperation operation = 1;  // この操作を頼みたい
    OperationStart start = 2;       // 始めてよい
    OperationCancel cancel = 3;     // やめる
    WatchRules watch = 4;           // 見張る窓の一覧（全部を置き換える）
  }
}

message DeviceHello {
  string id = 1;
  string label = 2;
  repeated Capability capabilities = 3;
  repeated string unfinished = 4;   // 引き受けたまま、結果を渡せていない操作
}

message DeviceOperation {
  string id = 1;
  string capability = 2;
  string arguments_json = 3;
  string companion_id = 4;
  string run_id = 5;
}
message OperationClaim { string id = 1; }
message OperationStart { string id = 1; }
message OperationCancel { string id = 1; }
message OperationResult {
  string id = 1;
  Outcome outcome = 2;
  string result_json = 3;
  ScreenFrame frame = 4;
}

message Perception {
  string observation = 1;
  string interpretation = 2;
  ScreenFrame frame = 3;
  repeated string fired = 4;        // 当てはまった見張りの id
}
message Touch {
  string companion_id = 1;
  string region = 2;                // "head"、"body"。不明なら空
}

message WatchRules { repeated WatchRule rules = 1; }
message WatchRule {
  string id = 1;
  string arguments_json = 2;        // 今の eye.watch の引数
}

// ホストから見た端末。Snapshot.devices には、使える端末だけが入る。
message Device {
  string id = 1;
  string label = 2;
  repeated DeviceCapability capabilities = 3;
}
message DeviceCapability {
  Capability capability = 1;
  bool granted = 2;
}
message CapabilityGrant {
  string device_id = 1;
  string name = 2;
  bool granted = 3;
}
message ActivationRequest {
  string device_id = 1;
  string companion_id = 2;
}
```

### 今の RPC の移動先

| 今 | 変更後 |
| --- | --- |
| `RegisterDevice` | `hello` |
| `Operations` | `operation` |
| `Claim` | `claim` と `start` |
| `Complete` | `result` |
| `ReportPerception` | `perception` と `touch` |
| `SetCapabilities` | `SetCapability`（1 つずつ変える） |
| `Activate` | そのまま（`only_if_unassigned` は廃止） |

`Connect` の中では端末の ID も世代（`generation`）も送りません。どの端末かは接続で決まり、コンパニオンが端末を移ったときはホストが `cancel` を送るためです。音声の RPC では今までどおり世代を使います。

## 接続と切断

```text
つなぐ → hello → 使える端末
                   │ 通信が切れる
                   ▼
                 待機（最長 30 秒）
                   ├ つなぎ直す → 続きから
                   └ 戻らない   → 使えない端末
```

| | 待機中 | 使えなくなったとき |
| --- | --- | --- |
| まだ始めていない操作 | 待つ（下記の例外を除く） | 失敗にする |
| 実行中の操作 | 端末は続ける（下記の例外を除く） | 端末は止める。ホストは「結果不明」にする |
| 新しい操作 | 今の許可と承認を確かめて待つ（下記の例外を除く） | AI に「端末がつながっていない」と返す |
| 承認待ち | 残す | 失効させる |
| 画面の様子 | 使わない | 捨てる |
| 見張りの設定 | 残す | 残す |

- **例外**：画面の操作と `body.*`（仕草）は待機しません。対象は能力の `immediate` で決めます（[画面操作をクライアントプラグインにする変更計画](computer-use.md)。それまでは `desktop.input` と `body.*` の名前で決めます）。切れたらすぐ終わりにし、実行中だったものは「結果不明」、まだのものは失敗にします。つなぎ直した頃には画面や会話が進んでいて、古い操作が危険か無意味になるためです。
- 端末が終了したときも、ホストには通信の切断として見えるため、同じ扱いです。
- 終わった操作の結果は、つなぎ直すまで端末が持ちます。30 秒たったら捨てます。
- 同じ ID の端末から新しい接続が来たら、新しいほうを使います。接続ごとに内部の番号を付け、**古い接続が後から切れても、新しい接続に影響しない**ようにします。
- `hello` を受けたホストは、行き先のないコンパニオンをその端末に割り当てます。すでに別の端末にいるコンパニオンは移しません。
- コンパニオンがいる端末が使えなくなっても、割り当ては変えません。移すのは利用者が `Activate` したときだけです。

## 操作の実行

```mermaid
sequenceDiagram
  participant AI as 会話・作業の AI
  participant H as ホスト
  participant D as 端末
  AI->>H: ファイルを書き換えたい
  H->>H: 許可を確かめ、承認を得る
  H->>D: operation（この操作を頼みたい）
  D->>H: claim（引き受けたい）
  H->>H: 取り消し・期限・許可を確かめる
  H->>D: start（始めてよい）
  D->>D: 実行
  D->>H: result（終わった）
  H->>AI: 結果
```

承認より前に `operation` を送ってはいけません。この順序と、承認を受け取り先・引数・作業・端末に結び付ける仕組みは今と同じです。

### 2 回実行しない

端末は `start` が届くまで始めません。ホストは `start` を送る前に「始めた」と記録します。つなぎ直したときは、次のように扱います。

| ホストの記録 | 端末の `unfinished` | 扱い |
| --- | --- | --- |
| まだ始めていない | ない | `operation` を送り直す |
| まだ始めていない | ある | 端末が引き受けを待っている。確かめ直してから `start` を送る |
| 始めた | ある | 端末が実行中か、結果を持っている。結果を待つ |
| 始めた | ない | 「結果不明」にする。送り直さない |
| 記録がない | ある | `cancel` を送る |

端末は、`start` を受けたかどうかを操作の ID ごとに覚え、同じ ID の `start` が 2 回届いても 1 回しか実行しません。

### 取り消し

次のとき、ホストは操作を記録から消して `cancel` を送ります。

- 作業や返事が止められた。
- コンパニオンが別の端末へ移った。
- 能力の許可が外された、または端末が申告をやめた。**その能力を使う操作だけ**を取り消します。今は能力が 1 つ変わると、その端末の操作をすべて捨てています。
- 期限（3 分）が過ぎた。

端末は、まだ始めていなければ捨て、実行中なら止めます。コマンドは起動した子プロセスごと終了します。結果は送りません。取り消しが届くまでに終わった変更は元に戻せないため、AI と利用者には「取り消した」ではなく「途中で止めた」と伝えます。

利用者が端末側で画面の操作をオフにしたときは、今と同じく、ホストを待たずに手元で止めます。

## 目（画面の様子）

- 画面の様子は、**端末から 1 回だけ**送ります。ホストが、その端末にいる全員の文脈に加えます。
- 話しかけるかどうかの判断も 1 回だけです。最後に利用者と会話した 1 体のモデルで判断し、その 1 体が話しかけます。会話したことがなければ、ID が最も小さいものにします。
- 目のオンとオフは、`eye.watch` を申告するかどうかで表します。オフにした端末は、`perception` も画像も送りません。ホストも、申告と許可の両方がない端末の報告を受け付けません。
- 報告の間隔、除外と伏せ字の処理、60 秒の有効期限は変えません。

### 窓の見張り

`eye.watch` の設定は、ホストがコンパニオンごとに保存します。

- 1 体につき 8 件までです。対象と条件が同じものは上書きします。
- 端末には、そこにいるコンパニオンの分をまとめて `watch` で送ります。つないだとき、設定が変わったとき、コンパニオンが移ったときに送り直します。
- 当てはまったら、端末は `perception.fired` に ID を入れて送ります。ホストは、それを設定したコンパニオンに判断させます。前の節の「1 回だけ」の判断より優先します。
- `eye.watch` の呼び出しは端末に送らず、ホストの中で終わります。許可と監査の経路は今と同じです。

### アバターに触られたとき

- 目の設定に関係なく `touch` を送ります。ene 自身の操作であり、画面の中身を含まないためです。
- ホストは、触られたコンパニオンに出来事として直接伝えます。知覚用のモデルの判断は通しません。
- 端末は 0.5 秒以内の連打を 1 回とみなします。ホストは、そのコンパニオンが返事をしている間と、前に反応してから 10 秒間は無視します。
- プラグインと手元の動きによる反応は、今と同じです。

## 許可

許可の考え方は変えません。能力を使うには、次のすべてが必要です。

| 段階 | 決めるもの |
| --- | --- |
| 端末が申告する | クライアントの設定（目、画面の操作など） |
| 利用者が許可する | `SetCapability` |
| 操作ごとに承認する | 承認の設定とルール |

- 許可は今と同じく、ホストが端末ごとに保存します。申告が一時的に消えても、許可は残します。
- 手元で起動したホストが、その端末に標準の許可を与える動きも変えません。
- 申告にない能力は許可できません。

## 作業項目

1. **通信の確認**：双方向のストリームで、切断を両側が数秒以内に検知できるかを確かめる。できなければ、定期的な生存確認を `DeviceMessage` と `HostMessage` に加える。PC のスリープからの復帰も試す。
2. **API**：`crates/ene-rpc/proto/host.proto` を上の形に変える。
3. **ホストの接続管理**（`device.rs`）：接続の番号、待機、使えなくなったときの処理をアクターに置く。`Snapshot.devices` を使える端末だけにする。
4. **ホストの操作**（`device.rs`）：記録を「未開始・開始済み」に分け、`cancel` と再接続の扱いを加える。能力の変更では、その能力の操作だけを取り消す。
5. **許可**（`device/grants.rs`）：`SetCapability` に変える。
6. **クライアントの接続**（`network/session.rs`）：`register_devices`・`Claim`・`Complete` を `Connect` に置き換える。実行中の操作は、通信が切れても 30 秒は続くように、`Session` の外で管理する。
7. **目**（`network/observation.rs`・`device/perception.rs`）：送信と判断を 1 回にし、見張りをホストに移す。`Device.eyes_enabled` を削除する。
8. **触られたとき**：`touch` を分け、目がオフでも送る。
9. **設定画面**（`settings/administration.rs`）：新しい `Device` と `SetCapability` に合わせる。
10. **テスト**
    - 承認の前に `operation` が送られない。承認した引数・作業・端末と違うものは実行されない。
    - `start` の前には実行されない。つなぎ直しても 2 回実行されない。
    - 取り消すと、実行中のコマンドが子プロセスごと止まる。取り消しと完了がすれ違っても、状態が壊れない。
    - 短い切断では操作が続き、30 秒を超えると「結果不明」になる。画面の操作と `body.*` は切断ですぐ終わる。
    - 古い接続の切断や、遅れて届いた結果が、新しい接続に影響しない。
    - 別の端末が、ほかの端末の操作に `claim` や `result` を送っても拒否される。
    - 目がオフの端末からの `perception` を拒否し、`touch` は受け付ける。
    - 2 体が別々の窓を見張れる。画面の判断は 1 回だけ行われる。
11. **文書**：[クライアント設計](client.md)、[作業実行の設計](work.md)、[ホスト API](../api.md) を更新する。クライアントが不在のとき、端末の操作は「保留」ではなく失敗になると直す。
12. `cargo fmt --all -- --check`、`cargo clippy --workspace`、`cargo nextest run --workspace` を通す。

## 実装時に調整する値

| 値 | 初期値の案 |
| --- | --- |
| つなぎ直しを待つ時間 | 30 秒 |
| 操作の期限 | 3 分（今と同じ） |
| 触られたときに、次の反応まで空ける時間 | 10 秒 |
| 見張りの上限 | 1 体につき 8 件 |
