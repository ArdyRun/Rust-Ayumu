use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{bail, Result};
use dashmap::{DashMap, DashSet};
use poise::serenity_prelude as serenity;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tracing::{debug, error, warn};

use crate::api::firebase::FirebaseClient;

const NOTE_ROOT: &str = "message_feature_state";
const NOTE_PARENT: &str = "moderator_notes";
const NOTE_SUBCOLLECTION: &str = "channels";
const NOTE_COLLECTION: &str = "message_feature_state/moderator_notes/channels";
const STICKY_DELAY_COLLECTION: &str = "message_feature_state/moderator_notes/sticky_delays";

static ACTIVE_NOTES: LazyLock<DashMap<serenity::ChannelId, NoteRecord>> =
    LazyLock::new(DashMap::new);
static STICKY_BUMPING: LazyLock<DashSet<serenity::ChannelId>> = LazyLock::new(DashSet::new);
static STICKY_BUMP_AGAIN: LazyLock<DashSet<serenity::ChannelId>> = LazyLock::new(DashSet::new);
static CHANNEL_LOCKS: LazyLock<DashMap<serenity::ChannelId, Arc<Mutex<()>>>> =
    LazyLock::new(DashMap::new);

static SELECTION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NoteStyle {
    #[default]
    Plain,
    Embed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct NoteRecord {
    guild_id: String,
    channel_id: String,
    thread_id: Option<String>,
    source_message_id: String,
    note_message_id: Option<String>,
    #[serde(default)]
    previous_note_message_id: Option<String>,
    source_content: String,
    source_jump_url: String,
    #[serde(default)]
    style: NoteStyle,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    selection_order: String,
    #[serde(default)]
    delay_secs: Option<i64>,
}

pub async fn handle_reaction_add(
    ctx: &serenity::Context,
    reaction: &serenity::Reaction,
    firebase: &FirebaseClient,
) -> Result<()> {
    let Some(user_id) = reaction.user_id else {
        return Ok(());
    };
    if user_id == ctx.cache.current_user().id || reaction.guild_id.is_none() {
        return Ok(());
    }
    let serenity::ReactionType::Unicode(emoji) = &reaction.emoji else {
        return Ok(());
    };
    if emoji == "❌" {
        if !is_authorized(ctx, reaction, user_id).await {
            debug!("[ModeratorNote] User {} is not authorized", user_id);
            return Ok(());
        }
        return remove_note(ctx, firebase, reaction.channel_id).await;
    }
    let Some(style) = note_style(emoji) else {
        return Ok(());
    };
    let selection_order = next_selection_order();
    if !is_authorized(ctx, reaction, user_id).await {
        debug!("[ModeratorNote] User {} is not authorized", user_id);
        return Ok(());
    }

    let Some(guild_id) = reaction.guild_id else {
        return Ok(());
    };
    let channel_id = reaction.channel_id;
    let source = reaction.message(&ctx.http).await?;
    let channel = channel_id.to_channel(&ctx.http).await?;
    let thread_id = channel.guild().and_then(|channel| {
        matches!(
            channel.kind,
            serenity::ChannelType::PublicThread
                | serenity::ChannelType::PrivateThread
                | serenity::ChannelType::NewsThread
        )
        .then(|| channel_id.to_string())
    });
    let bot_id = ctx.cache.current_user().id;
    let lock = channel_lock(channel_id);
    let _guard = lock.lock().await;

    ensure_note_parent(firebase).await?;
    let channel_id_text = channel_id.to_string();
    let mut existing = firebase
        .get_document(NOTE_COLLECTION, &channel_id_text)
        .await?
        .map(serde_json::from_value::<NoteRecord>)
        .transpose()?;
    if existing
        .as_ref()
        .is_some_and(|stored| is_stale_selection(&stored.selection_order, &selection_order))
    {
        return Ok(());
    }
    if let Some(existing) = existing.as_mut() {
        clear_previous_note(&ctx.http, firebase, channel_id, existing, bot_id).await?;
    }
    let previous_message = fetch_note_message(
        &ctx.http,
        channel_id,
        existing
            .as_ref()
            .and_then(|note| note.note_message_id.as_deref()),
        bot_id,
    )
    .await?;

    let now = chrono::Utc::now().to_rfc3339();
    let delay_secs_value = firebase
        .get_document(STICKY_DELAY_COLLECTION, &channel_id_text)
        .await?
        .and_then(|value| value.get("delay_secs").and_then(|delay| delay.as_i64()))
        .unwrap_or(0)
        .max(0);
    let mut note = NoteRecord {
        guild_id: guild_id.to_string(),
        channel_id: channel_id_text.clone(),
        thread_id,
        source_message_id: source.id.to_string(),
        note_message_id: existing
            .as_ref()
            .and_then(|previous| previous.note_message_id.clone()),
        previous_note_message_id: None,
        source_content: source.content.clone(),
        source_jump_url: format!(
            "https://discord.com/channels/{}/{}/{}",
            guild_id, channel_id, source.id
        ),
        style,
        created_at: existing
            .as_ref()
            .map(|previous| previous.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
        selection_order,
        delay_secs: Some(delay_secs_value),
    };

    note.previous_note_message_id = previous_message
        .as_ref()
        .map(|previous| previous.id.to_string());
    let delay_secs = note.delay_secs.unwrap_or(0).max(0);
    if delay_secs > 0 {
        tokio::time::sleep(Duration::from_secs(delay_secs as u64)).await;
    }
    let sent = channel_id
        .send_message(&ctx.http, render_note(&note))
        .await?;
    note.note_message_id = Some(sent.id.to_string());
    let stored = serde_json::to_value(&note)?;
    if let Err(error) = firebase
        .set_document(NOTE_COLLECTION, &channel_id_text, &stored)
        .await
    {
        error!(
            "[ModeratorNote] Could not persist note for channel {}: {:?}",
            channel_id, error
        );
        if let Err(delete_error) = sent.delete(&ctx.http).await {
            error!(
                "[ModeratorNote] Could not remove untracked note {}: {:?}",
                sent.id, delete_error
            );
        }
        return Ok(());
    }

    ACTIVE_NOTES.insert(channel_id, note.clone());
    if let Some(previous_message) = previous_message {
        if let Err(error) = delete_old_note(&previous_message, &ctx.http).await {
            error!(
                "[ModeratorNote] Could not delete replaced note {}: {:?}",
                previous_message.id, error
            );
            return Ok(());
        }
        note.previous_note_message_id = None;
        if let Err(error) = firebase
            .set_document(
                NOTE_COLLECTION,
                &channel_id_text,
                &serde_json::to_value(&note)?,
            )
            .await
        {
            error!(
                "[ModeratorNote] Could not clear replaced note reference {}: {:?}",
                previous_message.id, error
            );
        }
    }
    Ok(())
}

pub async fn create_sticky(
    ctx: &serenity::Context,
    firebase: &FirebaseClient,
    guild_id: serenity::GuildId,
    channel_id: serenity::ChannelId,
    source_content: &str,
    style: NoteStyle,
) -> Result<serenity::Message, anyhow::Error> {
    let bot_id = ctx.cache.current_user().id;
    let lock = channel_lock(channel_id);
    let _guard = lock.lock().await;
    if let Some(existing_note) = ACTIVE_NOTES.get(&channel_id) {
        if let Some(existing_id) = existing_note.note_message_id.clone() {
            if let Ok(Some(message)) =
                fetch_note_message(&ctx.http, channel_id, Some(&existing_id), bot_id).await
            {
                let _ = delete_old_note(&message, &ctx.http).await;
            }
        }
        ACTIVE_NOTES.remove(&channel_id);
    }

    let delay_secs_value = firebase
        .get_document(STICKY_DELAY_COLLECTION, &channel_id.to_string())
        .await?
        .and_then(|value| value.get("delay_secs").and_then(|delay| delay.as_i64()))
        .unwrap_or(0)
        .max(0);
    let now = chrono::Utc::now().to_rfc3339();
    let mut note = NoteRecord {
        guild_id: guild_id.to_string(),
        channel_id: channel_id.to_string(),
        thread_id: None,
        source_message_id: "0".to_owned(),
        note_message_id: None,
        previous_note_message_id: None,
        source_content: source_content.to_owned(),
        source_jump_url: format!("https://discord.com/channels/{}/{}/{}", guild_id, channel_id, 0),
        style,
        created_at: now.clone(),
        updated_at: now,
        selection_order: format!(
            "{:020}-{:020}",
            chrono::Utc::now().timestamp_micros(),
            SELECTION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ),
        delay_secs: Some(delay_secs_value),
    };
    let sent = channel_id
        .send_message(&ctx.http, render_note(&note))
        .await?;
    note.note_message_id = Some(sent.id.to_string());
    let stored = serde_json::to_value(&note)?;
    if let Err(error) = firebase
        .set_document(NOTE_COLLECTION, &channel_id.to_string(), &stored)
        .await
    {
        let _ = sent.delete(&ctx.http).await;
        return Err(anyhow::anyhow!("Failed to persist sticky note: {:?}", error));
    }
    ACTIVE_NOTES.insert(channel_id, note.clone());
    Ok(sent)
}

pub fn handle_message(
    ctx: &serenity::Context,
    message: &serenity::Message,
    firebase: Arc<FirebaseClient>,
) {
    if message.guild_id.is_none() || !ACTIVE_NOTES.contains_key(&message.channel_id) {
        return;
    }

    if message.author.bot {
        return;
    }

    let channel_id = message.channel_id;
    if !STICKY_BUMPING.insert(channel_id) {
        STICKY_BUMP_AGAIN.insert(channel_id);
        return;
    }

    let http = Arc::clone(&ctx.http);
    tokio::spawn(async move {
        'worker: loop {
            loop {
                STICKY_BUMP_AGAIN.remove(&channel_id);
                if let Err(error) = bump_sticky(http.clone(), firebase.clone(), channel_id).await {
                    error!(
                        "[ModeratorNote] Could not reposition note in channel {}: {:?}",
                        channel_id, error
                    );
                }
                if STICKY_BUMP_AGAIN.remove(&channel_id).is_none() {
                    break;
                }
            }
            STICKY_BUMPING.remove(&channel_id);
            if STICKY_BUMP_AGAIN.remove(&channel_id).is_none() || !STICKY_BUMPING.insert(channel_id)
            {
                break 'worker;
            }
        }
    });
}

pub async fn restore_notes(
    http: Arc<serenity::Http>,
    firebase: Arc<FirebaseClient>,
    bot_id: serenity::UserId,
) -> Result<()> {
    ensure_note_parent(&firebase).await?;
    let records = firebase
        .query_subcollection_with_ids(NOTE_ROOT, NOTE_PARENT, NOTE_SUBCOLLECTION)
        .await?;
    let mut channel_ids = Vec::new();
    for (channel_id, data) in records {
        let Ok(channel_u64) = channel_id.parse::<u64>() else {
            warn!("[ModeratorNote] Ignoring invalid channel id in note index");
            continue;
        };
        let note: NoteRecord = match serde_json::from_value(data) {
            Ok(note) => note,
            Err(error) => {
                warn!(
                    "[ModeratorNote] Ignoring invalid note {}: {:?}",
                    channel_id, error
                );
                continue;
            }
        };
        let channel_id = serenity::ChannelId::new(channel_u64);
        ACTIVE_NOTES.insert(channel_id, note);
        channel_ids.push(channel_id);
    }

    tokio::spawn(async move {
        for channel_id in channel_ids {
            if let Err(error) = reposition_note(http.as_ref(), &firebase, channel_id, bot_id).await
            {
                error!(
                    "[ModeratorNote] Could not restore note in channel {}: {:?}",
                    channel_id, error
                );
            }
        }
    });
    Ok(())
}

async fn is_authorized(
    ctx: &serenity::Context,
    reaction: &serenity::Reaction,
    user_id: serenity::UserId,
) -> bool {
    let bot_owner_id = std::env::var("BOT_OWNER_ID")
        .ok()
        .and_then(|id| id.parse::<u64>().ok())
        .map(serenity::UserId::new);
    if bot_owner_id == Some(user_id) {
        return true;
    }
    let Some(guild_id) = reaction.guild_id else {
        return false;
    };
    let guild = match guild_id.to_partial_guild(&ctx.http).await {
        Ok(guild) => guild,
        Err(error) => {
            warn!(
                "[ModeratorNote] Could not resolve guild {}: {:?}",
                guild_id, error
            );
            return false;
        }
    };
    if guild.owner_id == user_id {
        return true;
    }

    let member = match reaction
        .member
        .as_ref()
        .filter(|member| member.user.id == user_id)
        .cloned()
    {
        Some(member) => member,
        None => match guild_id.member(&ctx.http, user_id).await {
            Ok(member) => member,
            Err(error) => {
                warn!(
                    "[ModeratorNote] Could not resolve member {}: {:?}",
                    user_id, error
                );
                return false;
            }
        },
    };
    if member.user.bot {
        return false;
    }

    let everyone_role = serenity::RoleId::new(guild_id.get());
    let mut permissions = guild
        .roles
        .get(&everyone_role)
        .map(|role| role.permissions)
        .unwrap_or_default();
    for role_id in &member.roles {
        if let Some(role) = guild.roles.get(role_id) {
            permissions |= role.permissions;
        }
    }
    has_note_authority(
        user_id,
        bot_owner_id,
        guild.owner_id,
        permissions,
        has_note_role(&member.roles),
    )
}

// Roles allowed to manage sticky notes regardless of guild permissions.
const NOTE_ROLE_IDS: [u64; 3] = [
    1381150250454224989, // Helper
    1381148056178659399, // Kontributor Server
    1450115145278947428, // Kontributor Umum
];

fn has_note_role(roles: &[serenity::RoleId]) -> bool {
    roles
        .iter()
        .any(|role_id| NOTE_ROLE_IDS.contains(&role_id.get()))
}

fn has_note_authority(
    user_id: serenity::UserId,
    bot_owner_id: Option<serenity::UserId>,
    guild_owner_id: serenity::UserId,
    permissions: serenity::Permissions,
    has_note_role: bool,
) -> bool {
    user_id == guild_owner_id
        || Some(user_id) == bot_owner_id
        || permissions.contains(serenity::Permissions::MANAGE_GUILD)
        || permissions.contains(serenity::Permissions::ADMINISTRATOR)
        || has_note_role
}

fn channel_lock(channel_id: serenity::ChannelId) -> Arc<Mutex<()>> {
    let lock = CHANNEL_LOCKS
        .entry(channel_id)
        .or_insert_with(|| Arc::new(Mutex::new(())));
    Arc::clone(&lock)
}

async fn ensure_note_parent(firebase: &FirebaseClient) -> Result<()> {
    firebase
        .set_document(NOTE_ROOT, NOTE_PARENT, &json!({ "schema_version": 1 }))
        .await?;
    Ok(())
}

async fn reposition_note(
    http: &serenity::Http,
    firebase: &FirebaseClient,
    channel_id: serenity::ChannelId,
    bot_id: serenity::UserId,
) -> Result<()> {
    let lock = channel_lock(channel_id);
    let _guard = lock.lock().await;
    let channel_id_text = channel_id.to_string();
    let Some(data) = firebase
        .get_document(NOTE_COLLECTION, &channel_id_text)
        .await?
    else {
        ACTIVE_NOTES.remove(&channel_id);
        return Ok(());
    };
    let mut note: NoteRecord = serde_json::from_value(data)?;
    if note.channel_id != channel_id_text {
        bail!("note channel does not match its Firestore document id");
    }
    clear_previous_note(http, firebase, channel_id, &mut note, bot_id).await?;

    let latest = channel_id
        .messages(http, serenity::GetMessages::new().limit(1))
        .await?
        .into_iter()
        .next();
    if let (Some(latest), Some(note_id)) = (latest.as_ref(), note.note_message_id.as_deref()) {
        if note_id == latest.id.to_string() {
            if latest.author.id == bot_id {
                ACTIVE_NOTES.insert(channel_id, note);
                return Ok(());
            }
            bail!("tracked note message is not authored by this bot");
        }
    }

    let previous_message =
        fetch_note_message(http, channel_id, note.note_message_id.as_deref(), bot_id).await?;
    note.previous_note_message_id = previous_message
        .as_ref()
        .map(|previous| previous.id.to_string());
    let sent = channel_id.send_message(http, render_note(&note)).await?;
    note.note_message_id = Some(sent.id.to_string());
    note.updated_at = chrono::Utc::now().to_rfc3339();
    let stored = serde_json::to_value(&note)?;
    if let Err(error) = firebase
        .set_document(NOTE_COLLECTION, &channel_id_text, &stored)
        .await
    {
        error!(
            "[ModeratorNote] Could not persist repositioned note {}: {:?}",
            sent.id, error
        );
        if let Err(delete_error) = sent.delete(http).await {
            error!(
                "[ModeratorNote] Could not remove untracked note {}: {:?}",
                sent.id, delete_error
            );
        }
        return Ok(());
    }

    if let Some(previous_message) = previous_message {
        if let Err(error) = delete_old_note(&previous_message, http).await {
            error!(
                "[ModeratorNote] Could not delete repositioned note {}: {:?}",
                previous_message.id, error
            );
            return Ok(());
        }
        note.previous_note_message_id = None;
        if let Err(error) = firebase
            .set_document(
                NOTE_COLLECTION,
                &channel_id_text,
                &serde_json::to_value(&note)?,
            )
            .await
        {
            error!(
                "[ModeratorNote] Could not clear repositioned note reference {}: {:?}",
                previous_message.id, error
            );
        }
    }
    ACTIVE_NOTES.insert(channel_id, note);
    Ok(())
}

async fn bump_sticky(
    http: Arc<serenity::Http>,
    firebase: Arc<FirebaseClient>,
    channel_id: serenity::ChannelId,
) -> Result<()> {
    let lock = channel_lock(channel_id);
    let _guard = lock.lock().await;
    let Some(mut note) = ACTIVE_NOTES.get(&channel_id).map(|note| note.clone()) else {
        return Ok(());
    };
    let delay_secs = firebase
        .get_document(STICKY_DELAY_COLLECTION, &channel_id.to_string())
        .await?
        .and_then(|value| value.get("delay_secs").and_then(|delay| delay.as_i64()))
        .unwrap_or(0)
        .max(0);
    if delay_secs > 0 {
        tokio::time::sleep(Duration::from_secs(delay_secs as u64)).await;
    }
    let sent = channel_id
        .send_message(http.as_ref(), render_note(&note))
        .await?;
    let previous_message_id = note.note_message_id.replace(sent.id.to_string());
    note.updated_at = chrono::Utc::now().to_rfc3339();
    ACTIVE_NOTES.insert(channel_id, note.clone());
    if let Err(error) = firebase
        .set_document(
            NOTE_COLLECTION,
            &channel_id.to_string(),
            &serde_json::to_value(&note)?,
        )
        .await
    {
        error!(
            "[ModeratorNote] Could not persist repositioned note {}: {:?}",
            sent.id, error
        );
    }
    let Some(previous_message_id) = previous_message_id
        .and_then(|id| id.parse::<u64>().ok())
        .map(serenity::MessageId::new)
    else {
        return Ok(());
    };
    if let Err(error) = channel_id
        .delete_message(http.as_ref(), previous_message_id)
        .await
    {
        if !is_unknown_message(&error) {
            error!(
                "[ModeratorNote] Could not delete replaced note {}: {:?}",
                previous_message_id, error
            );
        }
    }
    Ok(())
}

async fn fetch_note_message(
    http: &serenity::Http,
    channel_id: serenity::ChannelId,
    message_id: Option<&str>,
    bot_id: serenity::UserId,
) -> Result<Option<serenity::Message>> {
    let Some(message_id) = message_id else {
        return Ok(None);
    };
    let message_id = serenity::MessageId::new(message_id.parse::<u64>()?);
    match channel_id.message(http, message_id).await {
        Ok(message) if message.author.id == bot_id => Ok(Some(message)),
        Ok(_) => bail!("tracked note message is not authored by this bot"),
        Err(error) if is_unknown_message(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn clear_previous_note(
    http: &serenity::Http,
    firebase: &FirebaseClient,
    channel_id: serenity::ChannelId,
    note: &mut NoteRecord,
    bot_id: serenity::UserId,
) -> Result<()> {
    let Some(previous_id) = note.previous_note_message_id.clone() else {
        return Ok(());
    };
    if let Some(previous_message) =
        fetch_note_message(http, channel_id, Some(&previous_id), bot_id).await?
    {
        delete_old_note(&previous_message, http).await?;
    }
    note.previous_note_message_id = None;
    firebase
        .set_document(
            NOTE_COLLECTION,
            &note.channel_id,
            &serde_json::to_value(&*note)?,
        )
        .await?;
    Ok(())
}

async fn delete_old_note(message: &serenity::Message, http: &serenity::Http) -> Result<()> {
    match message.delete(http).await {
        Ok(()) => Ok(()),
        Err(error) if is_unknown_message(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn remove_note(
    ctx: &serenity::Context,
    firebase: &FirebaseClient,
    channel_id: serenity::ChannelId,
) -> Result<()> {
    let bot_id = ctx.cache.current_user().id;
    let lock = channel_lock(channel_id);
    let _guard = lock.lock().await;
    let channel_id_text = channel_id.to_string();
    let Some(data) = firebase
        .get_document(NOTE_COLLECTION, &channel_id_text)
        .await?
    else {
        ACTIVE_NOTES.remove(&channel_id);
        return Ok(());
    };
    let note: NoteRecord = serde_json::from_value(data)?;
    for message_id in [
        note.note_message_id.as_deref(),
        note.previous_note_message_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(message) =
            fetch_note_message(&ctx.http, channel_id, Some(message_id), bot_id).await?
        {
            delete_old_note(&message, &ctx.http).await?;
        }
    }
    firebase
        .delete_document(NOTE_COLLECTION, &channel_id_text)
        .await?;
    ACTIVE_NOTES.remove(&channel_id);
    Ok(())
}

fn note_style(emoji: &str) -> Option<NoteStyle> {
    match emoji {
        "✏️" => Some(NoteStyle::Plain),
        "📝" => Some(NoteStyle::Embed),
        _ => None,
    }
}

fn render_note(note: &NoteRecord) -> serenity::CreateMessage {
    const HEADER: &str = "## Sticky Message";
    let jump_link = format!("\n\n[Jump to message]({})", note.source_jump_url);
    // Discord rejects content over 2000 chars, so clamp the quoted message text.
    let content_limit =
        2000usize.saturating_sub(jump_link.chars().count() + HEADER.chars().count() + 2);
    let content = if note.source_content.is_empty() {
        "(No text content.)".to_owned()
    } else {
        note.source_content.chars().take(content_limit).collect()
    };
    let body = format!("{HEADER}\n\n{content}{jump_link}");
    let message = match note.style {
        NoteStyle::Plain => serenity::CreateMessage::new().content(body),
        NoteStyle::Embed => {
            serenity::CreateMessage::new().embed(serenity::CreateEmbed::new().description(body))
        }
    };
    message.allowed_mentions(serenity::CreateAllowedMentions::new())
}

fn is_unknown_message(error: &serenity::Error) -> bool {
    matches!(
        error,
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))
            if response.status_code.as_u16() == 404 || response.error.code == 10008
    )
}

fn next_selection_order() -> String {
    format!(
        "{:020}-{:020}",
        chrono::Utc::now().timestamp_micros(),
        SELECTION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn is_stale_selection(stored: &str, incoming: &str) -> bool {
    stored > incoming
}
#[cfg(test)]
mod tests {
    use super::{
        has_note_authority, has_note_role, is_stale_selection, note_style, render_note, NoteRecord,
        NoteStyle,
    };
    use poise::serenity_prelude as serenity;

    #[test]
    fn configured_bot_owner_can_set_notes_without_guild_permissions() {
        assert!(has_note_authority(
            serenity::UserId::new(42),
            Some(serenity::UserId::new(42)),
            serenity::UserId::new(7),
            serenity::Permissions::empty(),
            false,
        ));
    }

    #[test]
    fn guild_owner_can_set_notes_without_moderator_permissions() {
        assert!(has_note_authority(
            serenity::UserId::new(7),
            Some(serenity::UserId::new(42)),
            serenity::UserId::new(7),
            serenity::Permissions::empty(),
            false,
        ));
    }

    #[test]
    fn manage_guild_moderators_can_set_notes() {
        assert!(has_note_authority(
            serenity::UserId::new(10),
            Some(serenity::UserId::new(42)),
            serenity::UserId::new(7),
            serenity::Permissions::MANAGE_GUILD,
            false,
        ));
    }

    #[test]
    fn regular_members_cannot_set_notes() {
        assert!(!has_note_authority(
            serenity::UserId::new(10),
            Some(serenity::UserId::new(42)),
            serenity::UserId::new(7),
            serenity::Permissions::empty(),
            false,
        ));
    }
    #[test]
    fn administrators_can_set_notes() {
        assert!(has_note_authority(
            serenity::UserId::new(10),
            Some(serenity::UserId::new(42)),
            serenity::UserId::new(7),
            serenity::Permissions::ADMINISTRATOR,
            false,
        ));
    }

    #[test]
    fn allowlisted_roles_grant_note_access() {
        for role_id in [1381150250454224989, 1381148056178659399, 1450115145278947428] {
            assert!(has_note_role(&[serenity::RoleId::new(role_id)]));
        }
        // A lesser role alongside an allowlisted one still grants access.
        assert!(has_note_role(&[
            serenity::RoleId::new(42),
            serenity::RoleId::new(1381150250454224989),
        ]));
        assert!(has_note_authority(
            serenity::UserId::new(10),
            Some(serenity::UserId::new(42)),
            serenity::UserId::new(7),
            serenity::Permissions::empty(),
            true,
        ));
    }

    #[test]
    fn roles_outside_the_allowlist_do_not_grant_note_access() {
        assert!(!has_note_role(&[]));
        assert!(!has_note_role(&[serenity::RoleId::new(42)]));
    }
    #[test]
    fn an_older_concurrent_selection_cannot_replace_a_newer_one() {
        assert!(is_stale_selection(
            "00000000000000000002-00000000000000000000",
            "00000000000000000001-00000000000000000000"
        ));
    }

    #[test]
    fn a_newer_concurrent_selection_remains_authoritative() {
        assert!(!is_stale_selection(
            "00000000000000000001-00000000000000000000",
            "00000000000000000002-00000000000000000000"
        ));
    }
    fn note_record(source_content: &str, style: NoteStyle) -> NoteRecord {
        NoteRecord {
            guild_id: "100".to_owned(),
            channel_id: "200".to_owned(),
            thread_id: None,
            source_message_id: "300".to_owned(),
            note_message_id: Some("500".to_owned()),
            previous_note_message_id: None,
            source_content: source_content.to_owned(),
            source_jump_url: "https://discord.com/channels/100/200/300".to_owned(),
            style,
            created_at: "2026-11-13T00:00:00Z".to_owned(),
            updated_at: "2026-11-13T00:00:00Z".to_owned(),
            selection_order: "00000000000000000001-00000000000000000000".to_owned(),
            delay_secs: None,
        }
    }

    #[test]
    fn plain_sticky_is_chat_content_with_a_jump_link() {
        let rendered = serde_json::to_value(render_note(&note_record(
            "Saved source text",
            NoteStyle::Plain,
        )))
        .unwrap();
        assert_eq!(
            rendered["content"],
            "## Sticky Message\n\nSaved source text\n\n[Jump to message](https://discord.com/channels/100/200/300)"
        );
        assert!(rendered["embeds"]
            .as_array()
            .is_none_or(|embeds| embeds.is_empty()));
    }

    #[test]
    fn embed_sticky_has_the_header_without_a_title() {
        let rendered = serde_json::to_value(render_note(&note_record(
            "Saved source text",
            NoteStyle::Embed,
        )))
        .unwrap();
        let embed = &rendered["embeds"][0];
        assert!(embed.get("title").is_none());
        assert_eq!(
            embed["description"],
            "## Sticky Message\n\nSaved source text\n\n[Jump to message](https://discord.com/channels/100/200/300)"
        );
    }

    #[test]
    fn notes_without_text_render_a_visible_fallback() {
        let rendered =
            serde_json::to_value(render_note(&note_record("", NoteStyle::Plain))).unwrap();
        assert_eq!(
            rendered["content"],
            "## Sticky Message\n\n(No text content.)\n\n[Jump to message](https://discord.com/channels/100/200/300)"
        );
    }

    #[test]
    fn long_source_text_is_clamped_to_the_chat_limit() {
        let rendered = serde_json::to_value(render_note(&note_record(
            &"x".repeat(2500),
            NoteStyle::Plain,
        )))
        .unwrap();
        let content = rendered["content"].as_str().unwrap();
        assert!(content.chars().count() <= 2000);
        assert!(content.ends_with("[Jump to message](https://discord.com/channels/100/200/300)"));
    }

    #[test]
    fn reaction_emoji_selects_the_sticky_style() {
        assert_eq!(note_style("✏️"), Some(NoteStyle::Plain));
        assert_eq!(note_style("📝"), Some(NoteStyle::Embed));
        assert_eq!(note_style("🔖"), None);
    }

}
