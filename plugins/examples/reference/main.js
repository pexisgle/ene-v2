// The desktop plugin API in one file: a tool the companion can call, an
// interpreter for what the eyes see, and a reaction to being touched.
export function start(ene) {
  ene.tools.register({
    name: "cheer",
    description: "うれしい表情で手を振る",
    parameters: { type: "object", properties: { loud: { type: "boolean" } } },
    run: async (args, ctx) => {
      const character = ctx.companion;
      ene.avatar.expression("happy", { character });
      const sparkles = ene.scene.emit({
        character,
        bone: "rightHand",
        burst: 30,
        rate: 0,
        speed: 0.4,
        spread: 60,
        gravity: [0, -0.8, 0],
        color: [[1, 0.85, 0.3, 1], [1, 0.5, 0.8, 0]],
        shader: "twinkle.wgsl",
      });
      if (args.loud) ene.speak("やったー！", { character });
      await new Promise((done) => setTimeout(done, args.loud ? 1500 : 800));
      ene.scene.remove(sparkles);
      ene.avatar.expression(null, { character });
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
