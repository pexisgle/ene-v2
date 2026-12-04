// The desktop plugin API in one file: a tool the companion can call, an
// interpreter for what the eyes see, and a reaction to being touched.
export function start(ene) {
  ene.tools.register({
    name: "cheer",
    description: "うれしい表情で手を振る",
    parameters: { type: "object", properties: { loud: { type: "boolean" } } },
    run: async (args, ctx) => {
      ene.avatar.expression("happy", { character: ctx.companion });
      await new Promise((done) => setTimeout(done, args.loud ? 1500 : 800));
      ene.avatar.expression(null, { character: ctx.companion });
      return { cheered: true };
    },
  });

  // Only the application name leaves this computer; the window title stays here.
  ene.perception.interpret(({ application, idle }) => ({
    observation: application,
    interpretation: idle ? "席を外している" : "前面アプリを検出",
  }));

  ene.on("touch", ({ character, region }) => {
    ene.avatar.expression(region === "head" ? "relaxed" : "surprised", { character });
  });
}
