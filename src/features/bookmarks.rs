use anyhow::Result;
use poise::serenity_prelude as serenity;
use serde_json::{json, Value};
use tracing::{error, warn};

use crate::api::firebase::{FirebaseClient, QueryFilter, TransactionWrite};

pub async fn handle_reaction_add(
    ctx: &serenity::Context,
    reaction: &serenity::Reaction,
    firebase: &FirebaseClient,
) -> Result<()> {
    let Some(user_id) = reaction.user_id else {
        return Ok(());
    };
    if user_id == ctx.cache.current_user().id {
        return Ok(());
    }

    match &reaction.emoji {
        serenity::ReactionType::Unicode(emoji) if emoji == "🔖" && reaction.guild_id.is_some() => {
            deliver_bookmark(ctx, reaction, user_id, firebase).await
        }
        serenity::ReactionType::Unicode(emoji) if emoji == "❌" && reaction.guild_id.is_none() => {
            delete_bookmark(ctx, reaction, user_id, firebase).await
        }
        _ => Ok(()),
    }
}

async fn deliver_bookmark(
    ctx: &serenity::Context,
    reaction: &serenity::Reaction,
    user_id: serenity::UserId,
    firebase: &FirebaseClient,
) -> Result<()> {
    let Some(guild_id) = reaction.guild_id else {
        return Ok(());
    };
    let source_id = reaction.message_id.to_string();
    let collection = bookmark_collection(user_id);

    let source = reaction.message(&ctx.http).await?;
    if firebase
        .get_document(&collection, &source_id)
        .await?
        .is_some()
    {
        return Ok(());
    }

    let reservation = json!({
        "user_id": user_id.to_string(),
        "dm_channel_id": Value::Null,
        "dm_message_id": Value::Null,
        "guild_id": guild_id.to_string(),
        "channel_id": reaction.channel_id.to_string(),
        "source_message_id": source_id,
        "created_at": chrono::Utc::now().to_rfc3339(),
        "status": "pending"
    });
    let transaction_id = firebase.begin_transaction().await?;
    if let Err(error) = firebase
        .commit_transaction(
            &transaction_id,
            vec![TransactionWrite::Create {
                document_path: bookmark_document_path(user_id, reaction.message_id),
                fields: reservation,
            }],
        )
        .await
    {
        if firebase
            .get_document(&collection, &source_id)
            .await?
            .is_some()
        {
            return Ok(());
        }
        return Err(error);
    }

    let dm_channel = match user_id.create_dm_channel(&ctx.http).await {
        Ok(channel) => channel,
        Err(error) => {
            error!(
                "[Bookmark] Could not open DM for user {}: {:?}",
                user_id, error
            );
            release_reservation(firebase, &collection, &source_id).await;
            return Ok(());
        }
    };
    let embed = build_bookmark(&source, guild_id);
    let sent = match dm_channel
        .send_message(
            &ctx.http,
            serenity::CreateMessage::new()
                .embed(embed)
                .allowed_mentions(serenity::CreateAllowedMentions::new()),
        )
        .await
    {
        Ok(message) => message,
        Err(error) => {
            error!(
                "[Bookmark] DM delivery failed for user {}: {:?}",
                user_id, error
            );
            release_reservation(firebase, &collection, &source_id).await;
            return Ok(());
        }
    };

    let delivered = json!({
        "user_id": user_id.to_string(),
        "dm_channel_id": dm_channel.id.to_string(),
        "dm_message_id": sent.id.to_string(),
        "guild_id": guild_id.to_string(),
        "channel_id": reaction.channel_id.to_string(),
        "source_message_id": source_id,
        "created_at": chrono::Utc::now().to_rfc3339(),
        "status": "delivered"
    });
    if let Err(error) = firebase
        .set_document(&collection, &source_id, &delivered)
        .await
    {
        error!(
            "[Bookmark] Could not persist delivered bookmark {}: {:?}",
            sent.id, error
        );
        if let Err(delete_error) = sent.delete(&ctx.http).await {
            error!(
                "[Bookmark] Could not remove untracked DM {}: {:?}",
                sent.id, delete_error
            );
        }
        release_reservation(firebase, &collection, &source_id).await;
        return Ok(());
    }

    if let Err(error) = sent
        .react(&ctx.http, serenity::ReactionType::Unicode("❌".to_owned()))
        .await
    {
        error!(
            "[Bookmark] Could not add dismissal reaction to DM {}: {:?}",
            sent.id, error
        );
    }
    Ok(())
}

async fn delete_bookmark(
    ctx: &serenity::Context,
    reaction: &serenity::Reaction,
    user_id: serenity::UserId,
    firebase: &FirebaseClient,
) -> Result<()> {
    let user_id_text = user_id.to_string();
    let channel_id_text = reaction.channel_id.to_string();
    let message_id_text = reaction.message_id.to_string();
    let collection = bookmark_collection(user_id);
    let matches = firebase
        .run_query(
            "users",
            &user_id_text,
            "bookmarks",
            vec![QueryFilter::string_eq("dm_message_id", &message_id_text)],
            None,
            1,
            None,
        )
        .await?;
    let Some((source_id, record)) = matches.into_iter().next() else {
        return Ok(());
    };
    if record.get("user_id").and_then(Value::as_str) != Some(user_id_text.as_str())
        || record.get("dm_channel_id").and_then(Value::as_str) != Some(channel_id_text.as_str())
        || record.get("dm_message_id").and_then(Value::as_str) != Some(message_id_text.as_str())
    {
        return Ok(());
    }

    match reaction
        .channel_id
        .message(&ctx.http, reaction.message_id)
        .await
    {
        Ok(message) if message.author.id == ctx.cache.current_user().id => {
            message.delete(&ctx.http).await?;
        }
        Ok(_) => {
            warn!(
                "[Bookmark] Tracked DM {} is not authored by this bot",
                reaction.message_id
            );
            return Ok(());
        }
        Err(error) if is_unknown_message(&error) => {}
        Err(error) => return Err(error.into()),
    }

    firebase.delete_document(&collection, &source_id).await?;
    Ok(())
}

async fn release_reservation(firebase: &FirebaseClient, collection: &str, source_id: &str) {
    if let Err(error) = firebase.delete_document(collection, source_id).await {
        error!(
            "[Bookmark] Could not clear reservation for source {}: {:?}",
            source_id, error
        );
    }
}

fn bookmark_collection(user_id: serenity::UserId) -> String {
    format!("users/{}/bookmarks", user_id)
}

fn bookmark_document_path(user_id: serenity::UserId, source_id: serenity::MessageId) -> String {
    format!("{}/{}", bookmark_collection(user_id), source_id)
}
fn build_bookmark(
    message: &serenity::Message,
    guild_id: serenity::GuildId,
) -> serenity::CreateEmbed {
    let jump_url = format!(
        "https://discord.com/channels/{}/{}/{}",
        guild_id, message.channel_id, message.id
    );
    let author = serenity::CreateEmbedAuthor::new(message.author.display_name()).icon_url(
        message
            .author
            .avatar_url()
            .unwrap_or_else(|| message.author.default_avatar_url()),
    );
    let description = if message.content.is_empty() {
        "*(No text content.)*"
    } else {
        message.content.as_str()
    };
    let mut embed = serenity::CreateEmbed::new()
        .title("Bookmarked message")
        .author(author)
        .description(description)
        .field(
            "Sent",
            format!("{}\n[Jump to message]({})", message.timestamp, jump_url),
            true,
        );

    let attachments = bounded_links(
        message
            .attachments
            .iter()
            .map(|attachment| format!("{}: <{}>", attachment.filename, attachment.url)),
        1024,
    );
    if !attachments.is_empty() {
        embed = embed.field("Attachments", attachments, false);
    }

    let embedded_links = bounded_links(
        message.embeds.iter().filter_map(|source_embed| {
            let url = source_embed
                .url
                .as_deref()
                .or_else(|| source_embed.image.as_ref().map(|image| image.url.as_str()))?;
            Some(format!(
                "{}: <{}>",
                source_embed.title.as_deref().unwrap_or("Embedded content"),
                url
            ))
        }),
        1024,
    );
    if !embedded_links.is_empty() {
        embed = embed.field("Embedded links", embedded_links, false);
    }

    if let Some(image_url) = message
        .attachments
        .iter()
        .find(|attachment| {
            attachment
                .content_type
                .as_deref()
                .is_some_and(|content_type| content_type.starts_with("image/"))
        })
        .map(|attachment| attachment.url.clone())
        .or_else(|| {
            message
                .embeds
                .iter()
                .find_map(|source_embed| source_embed.image.as_ref().map(|image| image.url.clone()))
        })
    {
        embed = embed.image(image_url);
    }
    embed
}

fn bounded_links(lines: impl IntoIterator<Item = String>, limit: usize) -> String {
    let mut result = String::new();
    let mut length = 0;
    for line in lines {
        let separator = if result.is_empty() { 0 } else { 1 };
        let line_length = line.chars().count();
        if length + separator + line_length > limit {
            break;
        }
        if separator != 0 {
            result.push('\n');
        }
        result.push_str(&line);
        length += separator + line_length;
    }
    result
}

fn is_unknown_message(error: &serenity::Error) -> bool {
    matches!(
        error,
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))
            if response.status_code.as_u16() == 404 || response.error.code == 10008
    )
}

#[cfg(test)]
mod tests {
    use super::{bookmark_document_path, bounded_links, build_bookmark};
    use poise::serenity_prelude as serenity;

    #[test]
    fn the_same_source_has_a_separate_bookmark_per_member() {
        let source = serenity::MessageId::new(300);
        assert_ne!(
            bookmark_document_path(serenity::UserId::new(100), source),
            bookmark_document_path(serenity::UserId::new(200), source)
        );
    }

    #[test]
    fn bookmark_document_path_uses_the_per_user_subcollection() {
        assert_eq!(
            bookmark_document_path(serenity::UserId::new(100), serenity::MessageId::new(300)),
            "users/100/bookmarks/300"
        );
    }

    #[test]
    fn bookmark_attachment_links_are_never_truncated() {
        let link = "[file](https://cdn.example/file.png)".to_owned();
        let limit = link.chars().count();
        assert_eq!(bounded_links([link.clone()], limit), link);
        assert_eq!(bounded_links([link], limit - 1), "");
    }
    #[test]
    fn bookmark_embed_preserves_message_context_and_image_attachment() {
        let mut source = serenity::Message::default();
        source.id = serenity::MessageId::new(300);
        source.channel_id = serenity::ChannelId::new(200);
        source.author.name = "source_user".to_owned();
        source.author.global_name = Some("Source Display".to_owned());
        source.content = "Saved source text".to_owned();
        source.attachments.push(
            serde_json::from_value(serde_json::json!({
                "id": "400",
                "filename": "image.png",
                "height": 100,
                "width": 100,
                "proxy_url": "https://cdn.example/image.png",
                "size": 10,
                "url": "https://cdn.example/image.png",
                "content_type": "image/png"
            }))
            .unwrap(),
        );

        let embed = build_bookmark(&source, serenity::GuildId::new(100));
        let rendered = serde_json::to_value(embed).unwrap();
        let fields = rendered["fields"].as_array().unwrap();
        assert_eq!(rendered["title"], "Bookmarked message");
        assert_eq!(rendered["description"], "Saved source text");
        assert_eq!(rendered["author"]["name"], "Source Display");
        assert_eq!(rendered["image"]["url"], "https://cdn.example/image.png");
        assert!(!fields.iter().any(|field| {
            matches!(
                field["name"].as_str(),
                Some("Username" | "Server" | "Channel")
            )
        }));
        assert!(fields.iter().any(|field| {
            field["name"] == "Sent"
                && field["value"]
                    .as_str()
                    .unwrap()
                    .contains("[Jump to message](https://discord.com/channels/100/200/300)")
        }));
        assert!(!fields.iter().any(|field| field["name"] == "Original"));
        assert!(fields.iter().any(|field| {
            field["name"] == "Attachments"
                && field["value"]
                    .as_str()
                    .unwrap()
                    .contains("https://cdn.example/image.png")
        }));
    }
}
