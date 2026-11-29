//! VRM 1.0 extensions for Bevy's native glTF, scene, material and animation APIs.
//!
//! Bevy 0.20.0 の glTF 拡張フックに VRM 1.0／VRMA 1.0 を実装する非公開クレートです。glTFのデコード、シーン・スキン・モーフ、アニメーションの補間、描画はBevyが担当し、VRMC拡張の解析と、ヒューマノイド姿勢・表情・視線・ノード制約・SpringBone・MToon（輪郭を含む）の適用だけを担います。`VRMC_vrm`／`VRMC_vrm_animation`／`VRMC_springBone`／`VRMC_materials_mtoon`の型は`vrm-spec`を使い、ノード制約の依存順序は読み込み時にクレート内で解決します。
//!
//! ## 使い方
//!
//! `DefaultPlugins`の後に`VrmPlugin`を追加します。`.vrm`／`.vrma`は`AssetServer`で読み、モデルは標準どおり`default_scene`を`WorldAssetRoot`で生成し、モーションは`AnimationPlayer`で再生します。`Vrm`と`AnimationPlayer`は生成されたシーンルートに付きます。
//!
//! - `Vrm::bone(HumanBoneName::Hips)`でボーン、`vrm.meta`で`vrm-spec`のメタ情報を取得します。
//! - `SpringRig::paused`／`SpringJointProps`で物理を制御します。表情と視線はアニメーション入力に従います。
//! - モーションを停止すると、そのモーションがバインドしていたボーンはレストポーズへ戻ります。停止中のポーズを保持するには`AnimationPlayer::pause_all`を使います。
//! - 実行順はアニメーション→姿勢→LookAt→表情→制約→SpringBone→Transform伝播です。
//! - 表情と視線は専用の任意値として評価します。毎フレームの評価前に入力を消すため、停止・マスク・重み0では前フレームの値を保持しません。視線の単位回転は入力なしと区別します。
//! - 表情用の材質は`WorldInstanceReady`後にインスタンスごとに複製します。必要な材質が不足している間はハンドルを置き換えず、PostUpdateで未完了ルートの現在の子孫と材質を再確認します。完了後のルートは再走査しません。`WorldAssetRoot`外で追加した表情バインドにも対応します。
//! - SpringBoneはPostUpdate内のローカル`Timer`で16,666,667 nsごとに進め、1フレームの入力時間を15ステップ分までに制限します。余り時間は次フレームへ持ち越します。通常の`FixedUpdate`は当該フレームのアニメーション・制約より先に実行されるため使いません。
//!
//! ## 対象外と制限
//!
//! - VRM 0.x、BodyTracking、`firstPerson`、SpringBoneの拡張collider、MToonのpoint/spot light・プリパス（Depth／Normal／Motion Vector）・影、遅延描画、scene-less VRMA。
//! - モデル本体のglTF `animations`／`cameras`は読みません（VRMAでは読みます）。
//! - MToonの`renderQueueOffsetNumber`と`transparentWithZWrite`は対象外で、半透明はBevy標準の距離ソートと合成を使います。OITも無効です。
//! - MToon仕様の「Vertex Colors」に従い、glTFの頂点カラー（`COLOR_0`）は無視します。baseColorへは乗算しません。
//! - MToonのテクスチャは用途別の色空間（数値用途は線形、色用途はsRGB）で読みます。コア材質と共有してBevyが逆向きの形式を選んだ場合は、`(texture index, color space)`ごとに画像を複製します。GLB埋め込み画像だけが対象です。
//! - 表情の`emissionColor`はglTFの`emissiveFactor`として扱い、読み込み時の`KHR_materials_emissive_strength`倍率を目標値にも適用します。
//! - 表情が材質に書き込むのは、その表情のバインドが指定する色・UV・MToonパラメータだけです。バインドされていない項目はアプリ側の変更を保持します。
//! - MToonの`giEqualizationFactor`は読み込みません（方向依存のGIを扱わないため）。
//! - `normalTexture.scale`はBevyのglTFローダーが未実装のため反映されません。コア材質のテクスチャごとの`KHR_texture_transform`もBevyの単一`uv_transform`に合わせて対象外です。
//! - glTFの構造検証はBevyのglTFローダーに任せます。`extensionsRequired`にあるVRMC拡張はこのクレートが対応済みとして受け入れますが、それ以外の未対応拡張、参照範囲、制約の循環、割り当てる曲線のターゲットを一意に決められないVRMAはロードエラーにします。JSON Schemaの完全検証はしません。
//! - 仕様のデフォルトはthree-vrm互換です（`shadeColorFactor`は黒、`RangeMap.outputScale`の欠落はexpression=1／bone=10、`offsetFromHeadBone`は`[0, 0.06, 0]`）。
//! - 輪郭の頂点シェーダーは、WESLが別シェーダーのエントリーポイントを呼べないためBevy 0.20.0の標準処理をコピーしています。コピー元と自前の差分はファイル先頭に記載し、Bevy更新時に再同期します。
//!
//! ## 検証
//!
//! ```sh
//! cargo test --locked -p ene-vrm -p ene-vrm-wgpu
//! cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
//! ```
//!
//! 内部テストは各実装ファイル末尾の `#[cfg(test)] mod tests` に置きます。複数機能にまたがる読み込み・シーン・再生の検証は `lib.rs` にまとめ、補助コードもそのモジュール内に閉じ込めます。読み込み失敗、モデル間の参照分離、再生・停止、制約・物理の不変条件、表情による意図しない材質変更を重点的に確認します。
//!
//! GPUテストは`--ignored`です。合成シーンのMToonパイプラインスモーク、平行光・環境光・併用時に材質色と透過背景を保つ描画、UV0とUV1を分けたshading-shift勾配の変換後ピクセルをlavapipe（CI）で検証します。勾配には回転・負のスケール・ゼロスケールを含みます。Windows／Wayland実機の透過表示は未検証です。
//!
//! 姿勢・制約・SpringBoneの数式とMToon照明は、各`VRMC_*`拡張1.0仕様の非規範的な擬似コードに基づいて実装しています。輪郭の頂点シェーダーだけは、WESLが別シェーダーのエントリーポイントを呼べないため、前述のとおりBevy 0.20.0の標準処理をコピーしています。
#![forbid(unsafe_code)]
#![recursion_limit = "256"]

mod animation;
mod expressions;
mod extensions;
mod loader;
mod material;
mod retarget;
mod runtime;
mod schema;

use bevy::{app::AnimationSystems, prelude::*, transform::TransformSystems};
pub use expressions::{ExpressionWeights, FacialExpressions};
pub use runtime::{GazeOverride, SpringJointProps, SpringRig, Vrm};
pub use vrm_spec::vrmc_vrm_1_0::{HumanBoneName, Meta};

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VrmSystems {
    Pose,
    LookAt,
    Expressions,
    Constraints,
    SpringBone,
}

#[derive(Debug)]
pub struct VrmPlugin;

impl Plugin for VrmPlugin {
    fn build(&self, app: &mut App) {
        loader::setup(app);
        material::setup(app);
        app.configure_sets(
            PostUpdate,
            (
                VrmSystems::Pose,
                VrmSystems::LookAt,
                VrmSystems::Expressions,
                VrmSystems::Constraints,
                VrmSystems::SpringBone,
            )
                .chain()
                .after(AnimationSystems)
                .before(TransformSystems::Propagate),
        );
        animation::setup(app);
        expressions::setup(app);
        runtime::setup(app);
    }
    fn finish(&self, app: &mut App) {
        loader::finish(app);
    }
}

#[cfg(test)]
mod tests;
