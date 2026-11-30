//! Imports the profile and appearance settings from the old host database.
//! The source is opened read-only. Existing v2 records always take precedence.

use crate::{actor::id, store};
use anyhow::Result;
use ene_rpc::{self as w, model_selection::Role};
use serde::Deserialize;
use sqlx::{Connection, FromRow, SqliteConnection, SqlitePool, sqlite::SqliteConnectOptions};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

const IMPORT_ID: &str = "legacy_companion_settings";

#[derive(FromRow)]
struct LegacyCompanion {
    id: String,
    name: String,
    mind: String,
    persona: Option<String>,
    profile: String,
    body: String,
    voice: String,
    voice_identifier: Option<String>,
    assignments: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Profile {
    facets: Vec<String>,
    examples: Vec<String>,
    background: Vec<String>,
    expression: Vec<String>,
}

#[derive(Deserialize)]
struct Document {
    schema: String,
    json: serde_json::Value,
}

fn document<T: serde::de::DeserializeOwned + Default>(input: &str, schema: &str) -> T {
    serde_json::from_str::<Document>(input)
        .ok()
        .filter(|doc| doc.schema == schema)
        .and_then(|doc| serde_json::from_value(doc.json).ok())
        .unwrap_or_default()
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Body {
    model: Option<String>,
    monitor: Option<String>,
    position: Option<[f32; 2]>,
    size_percent: Option<f32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Voice {
    connection_id: Option<String>,
    voice_id: Option<String>,
    speed: Option<f32>,
    pitch: Option<f32>,
    style: Option<String>,
}

#[derive(Deserialize)]
struct Model {
    connection_id: String,
    model_id: String,
}

pub(crate) async fn restore(db: &SqlitePool, state: &Path) -> Result<()> {
    let source = state.join("host.sqlite3");
    if !tokio::fs::try_exists(&source).await? {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    if store::get::<bool>(&mut tx, "upgrade", IMPORT_ID)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let mut legacy = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(source).read_only(true),
    )
    .await?;
    let rows = sqlx::query_as::<_, LegacyCompanion>(
        "SELECT id, name, mind, persona, profile, body, voice, voice_identifier, assignments FROM companions ORDER BY id",
    ).fetch_all(&mut legacy).await?;
    let providers: HashSet<_> = store::list::<w::Connection>(&mut tx, "connection")
        .await?
        .into_iter()
        .map(|provider| provider.id)
        .collect();
    for row in rows {
        if ene_domain::CompanionId::try_from(row.id.clone()).is_err()
            || store::get::<w::Companion>(&mut tx, "companion", &row.id)
                .await?
                .is_some()
        {
            continue;
        }
        let (character, companion) = convert(row, &providers);
        store::put(&mut tx, "character", &character.id, 0, &character).await?;
        store::put(&mut tx, "companion", &companion.id, 0, &companion).await?;
    }
    store::put(&mut tx, "upgrade", IMPORT_ID, 0, &true).await?;
    tx.commit().await?;
    Ok(())
}

fn convert(row: LegacyCompanion, providers: &HashSet<String>) -> (w::Character, w::Companion) {
    let profile: Profile = serde_json::from_str(&row.profile).unwrap_or_default();
    let body: Body = document(&row.body, "ene.body.v1");
    let voice: Voice = document(&row.voice, "ene.voice.v1");
    let speaker = voice
        .voice_id
        .filter(|id| !id.is_empty())
        .or(row.voice_identifier);
    let models = models(
        &row.assignments,
        providers,
        voice.connection_id,
        speaker.as_deref(),
    );
    let character = w::Character {
        id: id(),
        revision: 1,
        profile: Some(w::Profile {
            name: row.name.clone(),
            persona: row.mind,
            speech: row.persona.unwrap_or_default(),
            facets: profile.facets,
            examples: profile.examples,
            background: profile.background,
            expressions: profile.expression,
            ..Default::default()
        })
        .into(),
        avatar: "assets/ENE.vrm".into(),
        ..Default::default()
    };
    let companion = w::Companion {
        id: row.id,
        revision: 1,
        character_id: character.id.clone(),
        name: row.name,
        models,
        avatar_override: Some(w::AvatarOverride {
            model: body.model,
            monitor: body.monitor,
            position: body
                .position
                .map(|[x, y]| w::AvatarPosition {
                    x,
                    y,
                    ..Default::default()
                })
                .into(),
            size_percent: body.size_percent.map(|value| value.clamp(50.0, 200.0)),
            ..Default::default()
        })
        .into(),
        voice_override: Some(w::VoiceOverride {
            speaker,
            speed: voice.speed.map(|value| value.clamp(0.5, 2.0)),
            pitch: voice.pitch.map(|value| value.clamp(-0.15, 0.15)),
            style: voice.style,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    (character, companion)
}

fn models(
    input: &str,
    providers: &HashSet<String>,
    voice_provider: Option<String>,
    speaker: Option<&str>,
) -> Vec<w::ModelSelection> {
    let mut old: HashMap<String, Option<Model>> = serde_json::from_str(input).unwrap_or_default();
    let roles = [
        ("companion", Role::Dialogue),
        ("task", Role::Work),
        ("perception", Role::Perception),
        ("consolidation", Role::Reflection),
        ("decision", Role::Policy),
        ("embedding", Role::Embedding),
    ];
    let mut models: Vec<_> = roles
        .into_iter()
        .filter_map(|(name, role)| {
            let model = old.remove(name).flatten()?;
            (providers.contains(&model.connection_id) && !model.model_id.is_empty()).then_some(
                w::ModelSelection {
                    role: role.into(),
                    connection_id: model.connection_id,
                    model: model.model_id,
                    ..Default::default()
                },
            )
        })
        .collect();
    if let Some(connection_id) = voice_provider.filter(|id| providers.contains(id)) {
        models.push(w::ModelSelection {
            role: Role::Synthesis.into(),
            connection_id,
            model: speaker
                .filter(|value| !value.is_empty())
                .unwrap_or("default")
                .into(),
            ..Default::default()
        });
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Executor;

    #[tokio::test]
    async fn old_companion_settings_import_once_and_keep_current_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("host.sqlite3");
        let mut old = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&source)
                .create_if_missing(true),
        )
        .await?;
        old.execute(
            "CREATE TABLE companions (id TEXT, name TEXT, mind TEXT, persona TEXT, profile TEXT, body TEXT, voice TEXT, voice_identifier TEXT, assignments TEXT)",
        ).await?;
        let body = serde_json::json!({"schema": "ene.body.v1", "json": {
            "model":"old.vrm", "monitor":"left", "position":[30,40], "size_percent":130
        }});
        let voice = serde_json::json!({"schema": "ene.voice.v1", "json": {
            "voice_id":"old-speaker", "speed":1.25, "pitch":0.1, "style":"calm"
        }});
        for id in ["kept", "old"] {
            sqlx::query("INSERT INTO companions VALUES (?, 'old name', 'old mind', NULL, '{}', ?, ?, NULL, '{}')")
                .bind(id).bind(body.to_string()).bind(voice.to_string()).execute(&mut old).await?;
        }
        old.close().await?;
        let before = std::fs::read(&source)?;
        let db = store::open(dir.path()).await?;
        let mut live = db.acquire().await?;
        let kept = w::Companion {
            id: "kept".into(),
            name: "new name".into(),
            ..Default::default()
        };
        store::put(&mut live, "companion", &kept.id, 0, &kept).await?;
        restore(&db, dir.path()).await?;
        let imported: w::Companion = store::get(&mut live, "companion", "old")
            .await?
            .expect("imported companion");
        assert_eq!(imported.avatar_override.model.as_deref(), Some("old.vrm"));
        assert_eq!(imported.avatar_override.monitor.as_deref(), Some("left"));
        assert_eq!(imported.avatar_override.position.x, 30.);
        assert_eq!(imported.avatar_override.size_percent, Some(130.));
        assert_eq!(
            imported.voice_override.speaker.as_deref(),
            Some("old-speaker")
        );
        assert_eq!(imported.voice_override.speed, Some(1.25));
        assert_eq!(imported.voice_override.pitch, Some(0.1));
        assert_eq!(imported.voice_override.style.as_deref(), Some("calm"));
        assert_eq!(
            store::get(&mut live, "companion", "kept").await?,
            Some(kept)
        );
        store::delete(&mut live, "companion", "old", 1).await?;
        restore(&db, dir.path()).await?;
        assert!(
            store::get::<w::Companion>(&mut live, "companion", "old")
                .await?
                .is_none()
        );
        assert_eq!(std::fs::read(source)?, before);
        Ok(())
    }
}
