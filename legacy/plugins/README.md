# ene のプラグイン

> ここにあるものは以前の版の形式で、今の `apps/ene-host` はまだ読み込みません。これからの形は [プラグイン拡張の設計](../../docs/design/plugins.md) にあります。

ホスト用とデスクトップ用は別物で、それぞれ `plugin.json` を置いたフォルダーです。

| フォルダー | 対象 | 内容 |
| --- | --- | --- |
| [computer-use](computer-use/) | デスクトップ（同梱） | ほかのアプリの画面を読み、操作する。cua-driver と computer-use-linux を、有効にしたときにダウンロードして動かす |
| [web-search](../../host-plugins/web-search/) | ホスト（同梱） | Web 検索の MCP サーバー `ene-web-search`。mwmbl・SearXNG・Brave・Tavily・Exa から選び、API キーは設定画面から入れる |
| [host-hooks](examples/host-hooks/) | ホスト | 知覚からメールアドレスを消すフックと、ツールの利用を記録するフック（Python） |
| [reference](examples/reference/) | デスクトップ | コンパニオンが呼べるツール、見守りの解釈、触れたときの反応（JavaScript） |

同梱のプラグインは配布物に含め、デスクトップ用はクライアントの実行ファイルと同じ場所の `plugins/<ID>/`、ホスト用はホストの実行ファイルと同じ場所の `host-plugins/<ID>/` に置きます（ソースはリポジトリの [host-plugins/](../../host-plugins/)）。`examples/` はサンプルで、同梱しません。

組み込みのプロバイダー（OpenAI 互換・OpenRouter・Anthropic・Gemini・さくら・VOICEVOX）は本体に含まれ、プラグインは要りません。
