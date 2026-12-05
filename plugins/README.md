# ene のプラグイン

ホスト用とデスクトップ用は別物で、それぞれ `plugin.json` を置いたフォルダーです。仕様は [プラグイン拡張の設計](../docs/design/plugins.md) にあります。

| 例 | 対象 | 内容 |
| --- | --- | --- |
| [host-hooks](examples/host-hooks/) | ホスト | 知覚からメールアドレスを消すフックと、ツールの利用を記録するフック（Python） |
| [reference](examples/reference/) | デスクトップ | コンパニオンが呼べるツール、見守りの解釈、触れたときの反応（JavaScript） |
| [native-echo](examples/native-echo/) | デスクトップ | ene の C ABI で作ったネイティブ拡張（Rust）と、それを呼ぶ JavaScript |

組み込みのプロバイダー（OpenAI 互換・OpenRouter・Anthropic・Gemini・さくら・VOICEVOX）は本体に含まれ、プラグインは要りません。
