// Relays a tool call to the native extension and shows its event.
export function start(ene) {
  ene.native.on("pong", ({ text }) => console.log("native says", text));
  ene.tools.register({
    name: "echo",
    description: "ネイティブ拡張に文字列を渡して返してもらう",
    parameters: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
    run: async (args) => {
      await ene.native.call("ping", args);
      return ene.native.call("echo", args);
    },
  });
}
