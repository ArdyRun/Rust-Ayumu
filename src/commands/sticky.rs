use poise::serenity_prelude as serenity;
use tracing::info;

use crate::utils::config::colors;
use crate::commands::config::check_access;
use crate::{Context, Error};

#[derive(Debug, Clone, Copy, poise::ChoiceParameter)]
pub enum StickyStyle {
    #[name = "Plain"]
    Plain,
    #[name = "Embed"]
    Embed,
}

/// Manage the sticky message feature
#[poise::command(slash_command, prefix_command, subcommands("set", "get", "create"))]
pub async fn sticky(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Set the sticky message delay
#[poise::command(slash_command)]
pub async fn set(
    ctx: Context<'_>,
    #[description = "Delay in seconds before the sticky message appears (0-3600)"] delay: i64,
    #[description = "Channel to set the sticky delay for"] channel: serenity::Channel,
) -> Result<(), Error> {
    if !check_access(ctx).await? {
        ctx.say(
            "You do not have permission to use this command (Requires MANAGE_GUILD or Bot Owner).",
        )
        .await?;
        return Ok(());
    }

    if !(0..=3600).contains(&delay) {
        ctx.say("Delay must be between 0 and 3600 seconds.").await?;
        return Ok(());
    }

    ctx.defer().await?;
    let channel_id = channel.id().to_string();
    ctx.data().firebase
        .set_document(
            "message_feature_state/moderator_notes/sticky_delays",
            &channel_id,
            &serde_json::json!({ "delay_secs": delay }),
        )
        .await?;
    info!("Updated sticky message delay for channel {}: {}", channel_id, delay);

    let embed = serenity::CreateEmbed::new()
        .title("Sticky Message Updated")
        .description(format!(
            "Sticky message delay for channel <#{}> set to **{} seconds**.",
            channel_id, delay
        ))
        .color(colors::SUCCESS);
    ctx.send(poise::CreateReply::default().embed(embed)).await?;

    Ok(())
}

/// Create a sticky message manually
#[poise::command(slash_command)]
pub async fn create(
    ctx: Context<'_>,
    #[description = "Sticky message content"] content: String,
    #[description = "Channel to create the sticky in"] channel: serenity::Channel,
    #[description = "Sticky message style"] style: StickyStyle,
    #[description = "Delay in seconds before the sticky appears (optional, uses channel default)"] delay: Option<i64>,
) -> Result<(), Error> {
    if !check_access(ctx).await? {
        ctx.say(
            "You do not have permission to use this command (Requires MANAGE_GUILD or Bot Owner).",
        )
        .await?;
        return Ok(());
    }
    let content = content.trim().to_owned();
    if content.is_empty() {
        ctx.say("Sticky content cannot be empty.").await?;
        return Ok(());
    }
    let Some(guild_id) = ctx.guild_id() else {
        ctx.say("This command can only be used in a server.").await?;
        return Ok(());
    };
    let channel_id = serenity::ChannelId::new(channel.id().get());
    let channel_id_text = channel.id().to_string();
    if let Some(delay) = delay {
        if !(0..=3600).contains(&delay) {
            ctx.say("Delay must be between 0 and 3600 seconds.").await?;
            return Ok(());
        }
        ctx.data().firebase
            .set_document(
                "message_feature_state/moderator_notes/sticky_delays",
                &channel_id_text,
                &serde_json::json!({ "delay_secs": delay }),
            )
            .await?;
    }
    let serenity_ctx: &serenity::Context = ctx.serenity_context();
    if let Err(error) = crate::features::moderator_notes::create_sticky(
        serenity_ctx,
        &ctx.data().firebase,
        guild_id,
        channel_id,
        &content,
        match style {
            StickyStyle::Plain => crate::features::moderator_notes::NoteStyle::Plain,
            StickyStyle::Embed => crate::features::moderator_notes::NoteStyle::Embed,
        },
    )
    .await
    {
        let _ = ctx.say(format!("Failed to create sticky message: {}", error)).await;
        return Ok(());
    }

    let embed = serenity::CreateEmbed::new()
        .title("Sticky Message Created")
        .description(format!(
            "Sticky message created in channel `<#{}>` with {:?} style.",
            channel.id(),
            style
        ))
        .color(colors::SUCCESS);
    ctx.send(poise::CreateReply::default().embed(embed)).await?;

    Ok(())
}

/// Get the sticky message delay
#[poise::command(slash_command)]
pub async fn get(ctx: Context<'_>, #[description = "Channel to get the sticky delay for"] channel: serenity::Channel) -> Result<(), Error> {
    if !check_access(ctx).await? {
        ctx.say(
            "You do not have permission to use this command (Requires MANAGE_GUILD or Bot Owner).",
        )
        .await?;
        return Ok(());
    }

    ctx.defer().await?;
    let channel_id = channel.id().to_string();
    let doc = ctx
        .data()
        .firebase
        .get_document("message_feature_state/moderator_notes/sticky_delays", &channel_id)
        .await?;
    let delay = doc
        .and_then(|value| value.get("delay_secs").and_then(|delay| delay.as_i64()))
        .unwrap_or(0)
        .max(0);

    let embed = serenity::CreateEmbed::new()
        .title("Sticky Message Settings")
        .description("Configure when the sticky message is posted or repositioned.")
        .field("Channel", &format!("<#{}>", channel_id), true)
        .field("Delay", format!("{} seconds", delay), true)
        .color(colors::INFO);
    ctx.send(poise::CreateReply::default().embed(embed)).await?;

    Ok(())
}
