//! A companion as a file: its mind, avatar and voice, any of which may be left
//! out. Conversations, memories and keys are never part of it.

use super::avatars;
use crate::{actor::Host, error::invalid};
use anyhow::Result;
use ene_rpc as w;

/// The only form of a package this release reads and writes.
const VERSION: u32 = 1;

/// Packs the chosen parts of a companion.
pub(crate) async fn export(host: &Host, request: w::ExportRequest) -> Result<w::CharacterExport> {
    let companion = host
        .call(async move |actor| actor.companion(&request.companion_id).await)
        .await?;
    let mut package = w::CharacterPackage {
        version: VERSION,
        name: companion.name,
        ..Default::default()
    };
    if request.profile {
        package.profile = companion.profile;
    }
    if request.voice {
        package.voices = companion.voices;
    }
    let mut avatar_withheld = false;
    if request.avatar && !companion.avatar.is_empty() {
        let model = host.avatars.read(&companion.avatar).await?;
        if avatars::can_redistribute(&model) {
            package.avatar = model;
        } else {
            avatar_withheld = true;
        }
    }
    Ok(w::CharacterExport {
        package: Some(package).into(),
        avatar_withheld,
        ..Default::default()
    })
}

/// Gives what a package holds to the companion the request names, or to a new
/// one.
pub(crate) async fn import(host: &Host, request: w::ImportRequest) -> Result<w::Companion> {
    let package = request.package.into_option().unwrap_or_default();
    if package.version != VERSION {
        return Err(invalid("unsupported character package"));
    }
    let avatar = match package.avatar {
        avatar if avatar.is_empty() => None,
        avatar => Some(host.avatars.store(avatar).await?),
    };
    host.call(async move |actor| {
        let mut companion = if request.companion_id.is_empty() {
            w::Companion {
                name: package.name,
                ..Default::default()
            }
        } else {
            actor.companion(&request.companion_id).await?
        };
        if package.profile.is_set() {
            companion.profile = package.profile;
        }
        if let Some(avatar) = avatar {
            companion.avatar = avatar;
        }
        if !package.voices.is_empty() {
            companion.voices = package.voices;
        }
        actor.put_companion(companion).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestHost, answers};
    use serde_json::json;

    /// A host whose companion wears a model with this license and has a voice.
    async fn dressed(license: serde_json::Value) -> Result<(TestHost, w::Companion)> {
        let host = TestHost::new().await?;
        let avatar = host.avatars.store(avatars::vrm(&license)).await?;
        let companion = host
            .call(async move |actor| {
                let mut companion = actor.companion("ene").await?;
                companion.avatar = avatar;
                companion.voices = vec![w::Voice {
                    model: "fixture-model".into(),
                    voice: "fixture-speaker".into(),
                    settings: answers(&[("pitch", "-0.1")]),
                    ..Default::default()
                }];
                actor.put_companion(companion).await
            })
            .await?;
        Ok((host, companion))
    }

    #[tokio::test]
    async fn a_package_makes_a_companion_and_another_adds_to_it() -> Result<()> {
        let (host, companion) = dressed(json!({"allowRedistribution": true})).await?;
        let request = w::ExportRequest {
            companion_id: companion.id.clone(),
            profile: true,
            ..Default::default()
        };
        let mind = export(&host, request.clone()).await?;
        let made = w::ImportRequest {
            package: mind.package,
            ..Default::default()
        };
        let made = import(&host, made).await?;
        assert_ne!(made.id, companion.id);
        assert_eq!(made.name, companion.name);
        assert_eq!(made.profile, companion.profile);
        assert_eq!((made.avatar.as_str(), made.voices.len()), ("", 0));

        let rest = w::ExportRequest {
            profile: false,
            avatar: true,
            voice: true,
            ..request
        };
        let rest = export(&host, rest).await?;
        assert!(!rest.avatar_withheld);
        let dressed = w::ImportRequest {
            package: rest.package,
            companion_id: made.id.clone(),
            ..Default::default()
        };
        let dressed = import(&host, dressed).await?;
        assert_eq!((&dressed.id, &dressed.name), (&made.id, &made.name));
        assert_eq!(dressed.profile, made.profile, "it kept its own mind");
        assert_eq!(dressed.avatar, companion.avatar);
        assert_eq!(dressed.voices, companion.voices);
        Ok(())
    }

    #[tokio::test]
    async fn a_model_that_may_not_be_passed_on_stays_out_of_the_package() -> Result<()> {
        let (host, companion) = dressed(json!({"allowRedistribution": false})).await?;
        let exported = export(
            &host,
            w::ExportRequest {
                companion_id: companion.id,
                avatar: true,
                ..Default::default()
            },
        )
        .await?;
        assert!(exported.avatar_withheld);
        assert_eq!(exported.package.avatar, Vec::<u8>::new());
        Ok(())
    }
}
