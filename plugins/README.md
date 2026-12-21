# ene のプラグイン

ホスト用とデスクトップ用は別物で、それぞれ `plugin.json` を置いたフォルダーです。仕様は [プラグイン拡張の設計](../docs/design/plugins.md) にあります。

| フォルダー | 対象 | 内容 |
| --- | --- | --- |
| [computer-use](computer-use/) | デスクトップ（同梱） | ほかのアプリの画面を読み、操作する。cua-driver と computer-use-linux を、有効にしたときにダウンロードして動かす |
| [host-hooks](examples/host-hooks/) | ホスト | 知覚からメールアドレスを消すフックと、ツールの利用を記録するフック（Python） |
| [reference](examples/reference/) | デスクトップ | コンパニオンが呼べるツール、見守りの解釈、触れたときの反応（JavaScript） |
| [native-echo](examples/native-echo/) | デスクトップ | ene の C ABI で作ったネイティブ拡張（Rust）と、それを呼ぶ JavaScript |

同梱のプラグインは実行ファイルと同じ場所の `plugins/<ID>/` に置き、配布物にも含めます。`examples/` はサンプルで、同梱しません。

組み込みのプロバイダー（OpenAI 互換・OpenRouter・Anthropic・Gemini・さくら・VOICEVOX）は本体に含まれ、プラグインは要りません。
