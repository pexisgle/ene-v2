//! What a script puts into the scene beside a character.

use super::*;
use ene_vrm_wgpu::PropConfig;

fn gone(id: &str) -> Cue {
    Cue::Detach { id: id.into() }
}

#[tokio::test]
async fn props_are_added_moved_removed_and_cleared_on_stop() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.tools.register({
                name: "hat",
                run: (args, ctx) => {
                    const hat = ene.scene.add("hat.glb", { bone: "head", offset: [0, 0.1, 0], character: ctx.companion });
                    ene.scene.set(hat, { scale: 2, spin: [0, 45, 0], duration: 0.5 });
                    ene.scene.remove(ene.scene.add("hat.glb"));
                    try { ene.scene.add("../outside.glb"); } catch (error) { return "refused"; }
                    return hat;
                },
            });
        }
    "#;
    let mut bench = Bench::with(json!({}), &[("hat.glb", "glTF")], main).await?;
    assert_eq!(bench.run("hat", json!({})).await?, json!("refused"));
    let hat = PropConfig {
        model: bench.dir.path().join("hat.glb"),
        bone: Some("head".into()),
        offset: [0., 0.1, 0.],
        rotation: [0.; 3],
        scale: 1.,
        spin: [0.; 3],
    };
    let larger = PropConfig {
        scale: 2.,
        spin: [0., 45., 0.],
        ..hat.clone()
    };
    for (prop, duration) in [(hat, 0.), (larger, 0.5)] {
        let effect = bench.effect().await?;
        assert_eq!(effect.character.as_deref(), Some("ene"));
        let attached = Cue::Attach {
            id: "party/1".into(),
            attachment: Attachment::Prop(prop),
            duration,
        };
        assert_eq!(effect.act, Act::Cue(attached));
    }
    assert!(matches!(bench.cue().await?, Cue::Attach { id, .. } if id == "party/2"));
    assert_eq!(bench.cue().await?, gone("party/2"));
    drop(bench.plugin);
    let cleared = bench.shown.recv().await.context("the hat goes")?;
    assert_eq!(cleared.character.as_deref(), Some("ene"));
    assert_eq!(cleared.act, Act::Cue(gone("party/1")));
    Ok(())
}

#[tokio::test]
async fn particles_take_options_and_a_shader_from_the_plugin_folder() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.tools.register({
                name: "sparkle",
                run: () => {
                    const id = ene.scene.emit({ bone: "rightHand", rate: 40, size: [0.05, 0],
                        color: [1, 0.8, 0.2, 1], shader: "spark.wgsl" });
                    ene.scene.set(id, { rate: 0 });
                    const refused = [
                        () => ene.scene.emit({ shader: "broken.wgsl" }),
                        () => ene.scene.emit({ rate: -1 }),
                        () => ene.scene.emit({ colour: [1, 1, 1, 1] }),
                        () => ene.scene.set(id, { scale: 2 }),
                    ].map((attempt) => { try { attempt(); return false; } catch { return true; } });
                    ene.scene.remove(id);
                    return refused;
                },
            });
        }
    "#;
    let spark = "fn shade(p: Particle) -> vec4f { return p.color * (1.0 - p.age); }";
    let broken = "fn shade(p: Particle) -> vec4f { return p.colour; }";
    let files = [("spark.wgsl", spark), ("broken.wgsl", broken)];
    let mut bench = Bench::with(json!({}), &files, main).await?;
    let refused = bench.run("sparkle", json!({})).await?;
    assert_eq!(refused, json!([true, true, true, true]));
    for rate in [40., 0.] {
        let Cue::Attach {
            id,
            attachment: Attachment::Emitter(emitter),
            ..
        } = bench.cue().await?
        else {
            bail!("expected an emitter");
        };
        assert_eq!(id, "party/1");
        assert_eq!(emitter.rate, rate);
        assert_eq!(emitter.bone.as_deref(), Some("rightHand"));
        assert_eq!(emitter.size, [0.05, 0.]);
        assert_eq!(emitter.color, [[1., 0.8, 0.2, 1.]; 2]);
        assert_eq!(emitter.shader.as_deref(), Some(spark));
    }
    assert_eq!(bench.cue().await?, gone("party/1"));
    Ok(())
}
