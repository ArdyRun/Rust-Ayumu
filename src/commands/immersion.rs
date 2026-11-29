// Immersion command - log immersion activities
// Ported from commands/immersion.js

use chrono::Datelike;
use poise::serenity_prelude as serenity;
use scraper::{Html, Selector};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use tracing::{debug, error};

use crate::api::{anilist, vndb, youtube};
use crate::utils::config::{colors, get_effective_date, get_media_label, get_unit};
use crate::utils::formatters::truncate;
use crate::utils::points::calculate_points;
use crate::utils::streak;
use crate::{Context, Error};
use chrono::{DateTime, NaiveDate};

/// Media type choices for the command
#[derive(Debug, Clone, Copy, poise::ChoiceParameter)]
pub enum MediaType {
    #[name = "Visual Novel (characters)"]
    VisualNovel,
    #[name = "Manga (pages)"]
    Manga,
    #[name = "Anime (episodes)"]
    Anime,
    #[name = "Book (pages)"]
    Book,
    #[name = "Reading Time (minutes)"]
    ReadingTime,
    #[name = "Listening (minutes)"]
    Listening,
    #[name = "Reading (characters)"]
    Reading,
}

impl MediaType {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaType::VisualNovel => "visual_novel",
            MediaType::Manga => "manga",
            MediaType::Anime => "anime",
            MediaType::Book => "book",
            MediaType::ReadingTime => "reading_time",
            MediaType::Listening => "listening",
            MediaType::Reading => "reading",
        }
    }
}

/// Log your Japanese immersion activity
#[poise::command(slash_command, prefix_command)]
pub async fn immersion(
    ctx: Context<'_>,
    #[description = "Type of media"] media_type: MediaType,
    #[description = "Amount (episodes, pages, minutes, characters)"]
    #[min = 1]
    #[max = 100000]
    amount: f64,
    #[description = "Title of the media"]
    #[autocomplete = "autocomplete_title"]
    title: Option<String>,
    #[description = "Optional comment"] comment: Option<String>,
    #[description = "Custom date (YYYY-MM-DD)"] date: Option<String>,
    #[description = "YouTube URL (for listening)"] url: Option<String>,
) -> Result<(), Error> {
    ctx.defer().await?;

    // Check channel restriction
    if let Some(guild_id) = ctx.guild_id() {
        let data = ctx.data();
        let gid = guild_id.to_string();

        let config = if let Some(cached) = data.guild_configs.get(&gid) {
            Some(cached.clone())
        } else {
            // Try fetch if not in cache (though cache should be populated on startup or first activity)
            // For now, simple cache check or fetch
            match data.firebase.get_document("guilds", &gid).await {
                Ok(Some(doc)) => {
                    let cfg = serde_json::from_value::<crate::models::guild::GuildConfig>(doc)
                        .unwrap_or_default();
                    data.guild_configs.insert(gid.clone(), cfg.clone());
                    Some(cfg)
                }
                _ => None,
            }
        };

        if let Some(cfg) = config {
            if let Some(allowed_channel_id) = cfg.immersion_channel_id {
                let current_channel = ctx.channel_id().to_string();
                if current_channel != allowed_channel_id {
                    ctx.send(
                        poise::CreateReply::default()
                            .content(format!(
                                "Command ini hanya bisa digunakan di <#{}>.",
                                allowed_channel_id
                            ))
                            .ephemeral(true),
                    )
                    .await?;
                    return Ok(());
                }
            }
        }
    }

    let user = ctx.author();
    let data = ctx.data();
    let media_type_str = media_type.as_str();
    let label = get_media_label(media_type_str);
    let unit = get_unit(media_type_str);
    // Initialize variables
    let mut raw_title = title.unwrap_or_else(|| "-".to_string());
    let mut final_amount = amount;
    let mut thumbnail = None;
    let mut log_url = None;
    let mut anilist_url = None;
    let mut vndb_url = None;
    let mut source = "manual";
    let mut vndb_metadata = None;
    let mut warning_msg = None;

    // 1. Handle Listening (YouTube) - Interactive flow
    if let MediaType::Listening = media_type {
        let url_str = if let Some(ref u) = url {
            // URL provided directly via parameter
            Some(u.clone())
        } else {
            // No URL provided - prompt user to paste in chat
            let prompt_embed = serenity::CreateEmbed::new()
                .title("Input YouTube Link")
                .description("Paste your YouTube link below\n\n*Timeout in 60 seconds*")
                .color(colors::IMMERSION);

            let prompt_reply = ctx
                .send(poise::CreateReply::default().embed(prompt_embed))
                .await?;

            // Wait for user's next message in this channel
            let channel_id = ctx.channel_id();
            let author_id = ctx.author().id;
            let http = ctx.serenity_context().http.clone();

            // Use serenity's message collector
            use futures::StreamExt;
            let mut collector =
                serenity::collector::MessageCollector::new(ctx.serenity_context().shard.clone())
                    .channel_id(channel_id)
                    .author_id(author_id)
                    .timeout(std::time::Duration::from_secs(60))
                    .stream();

            let user_url_msg = collector.next().await;

            if let Some(msg) = user_url_msg {
                let url_content = msg.content.clone();

                // Delete user's message - requires Manage Messages permission
                if let Err(e) = msg.delete(&http).await {
                    error!("Failed to delete user YouTube link message: {:?}", e);
                    // If it's a permission error, we can't do much but log it.
                    warning_msg = Some("⚠️ Notice: Could not auto-delete link (Missing 'Manage Messages' permission)");
                }

                // Delete prompt embed using poise's handle
                let _ = prompt_reply.delete(ctx).await;

                Some(url_content)
            } else {
                // Timeout - update embed
                let timeout_embed = serenity::CreateEmbed::new()
                    .title("Timeout")
                    .description("No YouTube link received. Please try again.")
                    .color(0xFF0000);

                let _ = prompt_reply
                    .edit(ctx, poise::CreateReply::default().embed(timeout_embed))
                    .await;
                return Ok(());
            }
        };

        if let Some(url_str) = url_str {
            if let Some(video_id) = youtube::extract_video_id(&url_str) {
                let yt_key = std::env::var("YOUTUBE_API_KEY").unwrap_or_default();
                match youtube::get_video_info(&data.http_client, &yt_key, &video_id).await {
                    Ok(Some(info)) => {
                        raw_title = info.title;
                        final_amount = (info.duration_seconds as f64 / 60.0).ceil(); // Convert to minutes
                        thumbnail = info.thumbnail;
                        log_url = Some(youtube::normalize_url(&video_id));
                        source = "youtube";
                    }
                    Ok(None) => debug!("Video not found"),
                    Err(e) => error!("YouTube API error: {:?}", e),
                }
            }
        }
    }

    if matches!(media_type, MediaType::Reading | MediaType::ReadingTime) {
        if let Some(ref url_str) = url {
            match fetch_page_title(url_str).await {
                Ok(Some(page_title)) => {
                    raw_title = page_title;
                    log_url = Some(url_str.clone());
                    source = "web";
                }
                Ok(None) => {
                    debug!("Could not extract title from URL");
                    log_url = Some(url_str.clone());
                    source = "web";
                }
                Err(e) => {
                    error!("Failed to fetch page title: {:?}", e);
                    log_url = Some(url_str.clone());
                    source = "web";
                }
            }
        }
    }

    // 2. Handle Visual Novel (VNDB)
    if let MediaType::VisualNovel = media_type {
        if raw_title != "-" {
            // Check if title contains ID (from autocomplete: "Title|ID")
            if let Some((_, id_part)) = raw_title.rsplit_once('|') {
                if let Ok(Some(vn)) = vndb::get_vn_by_id(&data.http_client, id_part).await {
                    raw_title = vn.title;
                    thumbnail = vn.image;
                    vndb_url = Some(vn.url);
                    source = "vndb";
                    vndb_metadata = Some(json!({
                        "developer": vn.developer,
                        "released": vn.released,
                        "length": vn.length,
                        "description": vn.description
                    }));
                }
            } else {
                // Fallback search by title
                if let Ok(vns) = vndb::search_vns(&data.http_client, &raw_title, 1).await {
                    if let Some(vn) = vns.first() {
                        raw_title = vn.title.clone();
                        thumbnail = vn.image.clone();
                        vndb_url = Some(vn.url.clone());
                        source = "vndb";
                        vndb_metadata = Some(json!({
                            "developer": vn.developer,
                            "released": vn.released,
                            "length": vn.length,
                            "description": None::<String>
                        }));
                    }
                }
            }
        }
    }

    // 3. Handle Anime/Manga/Book/Reading (AniList)
    if matches!(
        media_type,
        MediaType::Anime | MediaType::Manga | MediaType::Book | MediaType::Reading
    ) {
        if raw_title != "-" {
            let al_type = if matches!(media_type, MediaType::Anime) {
                anilist::MediaType::Anime
            } else {
                anilist::MediaType::Manga
            };

            if let Some((_, id_part)) = raw_title.rsplit_once('|') {
                if let Ok(id) = id_part.parse::<i32>() {
                    match anilist::get_media_by_id(&data.http_client, id, al_type).await {
                        Ok(Some(media)) => {
                            raw_title = media.title;
                            thumbnail = media.image;
                            anilist_url = Some(media.url);
                            source = "anilist";
                        }
                        _ => {}
                    }
                }
            } else {
                // Fallback search
                if let Ok(medias) =
                    anilist::search_media(&data.http_client, &raw_title, al_type, 1).await
                {
                    if let Some(media) = medias.first() {
                        raw_title = media.title.clone();
                        thumbnail = media.image.clone();
                        anilist_url = Some(media.url.clone());
                        source = "anilist";
                    }
                }
            }
        }
    }

    // Validate custom date if provided
    let effective_date = get_effective_date();
    let (date_str, date_for_log) = if let Some(ref custom_date) = date {
        // Strict validation: YYYY-MM-DD
        match NaiveDate::parse_from_str(custom_date, "%Y-%m-%d") {
            Ok(parsed) => (parsed.format("%Y-%m-%d").to_string(), parsed),
            Err(_) => {
                ctx.say("Invalid date format. Please use YYYY-MM-DD (e.g. 2026-01-21)")
                    .await?;
                return Ok(());
            }
        }
    } else {
        (
            effective_date.format("%Y-%m-%d").to_string(),
            effective_date,
        )
    };

    // Calculate points
    let _points = calculate_points(media_type_str, final_amount);

    // Build immersion log data
    let user_id = user.id.to_string();
    let now = chrono::Utc::now();

    let log_data = json!({
        "user": {
            "id": user_id,
            "username": user.name,
            "displayName": user.global_name.as_ref().unwrap_or(&user.name),
            "avatar": user.avatar_url().unwrap_or_default()
        },
        "activity": {
            "type": media_type_str,
            "typeLabel": label,
            "amount": final_amount,
            "unit": unit,
            "title": raw_title,
            "comment": if raw_title != "-" { comment.as_ref() } else { None },
            "url": log_url,
            "anilistUrl": anilist_url,
            "vndbUrl": vndb_url
        },
        "metadata": {
            "thumbnail": thumbnail.clone(),
            "duration": if source == "youtube" { Some(final_amount) } else { None },
            "source": source,
            "vndbInfo": vndb_metadata
        },
        "timestamps": {
            "created": now.to_rfc3339(),
            "date": date_str,
            "month": format!("{}-{:02}", date_for_log.year(), date_for_log.month()),
            "year": date_for_log.year()
        }
    });

    // Save the log and its aggregate in one Firestore transaction.
    let firebase = &data.firebase;
    let transaction_id = firebase.begin_transaction().await?;
    let user_doc = firebase
        .get_document_in_transaction(&transaction_id, "users", &user_id)
        .await?;

    let (mut stats, existing_summary) = if let Some(doc) = user_doc.as_ref() {
        (
            doc.get("stats").cloned().unwrap_or(json!({})),
            doc.get("summary").cloned().unwrap_or(json!({})),
        )
    } else {
        (json!({}), json!({}))
    };
    let updated_total =
        update_media_stats(&mut stats, media_type_str, final_amount, unit, label, &now);

    let total_sessions: i64 = stats
        .as_object()
        .map(|obj| {
            obj.values()
                .filter_map(|value| value.get("sessions").and_then(|value| value.as_i64()))
                .sum()
        })
        .unwrap_or(0);
    let active_types: Vec<String> = stats
        .as_object()
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();
    let join_date = existing_summary
        .get("joinDate")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| now.to_rfc3339());
    let user_update = json!({
        "profile": {
            "id": user_id,
            "username": user.name,
            "displayName": user.global_name.as_ref().unwrap_or(&user.name),
            "avatar": user.avatar_url().unwrap_or_default(),
            "lastSeen": now.to_rfc3339()
        },
        "stats": stats,
        "summary": {
            "totalSessions": total_sessions,
            "lastActivity": now.to_rfc3339(),
            "joinDate": join_date,
            "activeTypes": active_types
        },
        "timestamps": {
            "updated": now.to_rfc3339(),
            "lastLog": now.to_rfc3339()
        }
    });

    let log_id = format!("{:032x}", rand::random::<u128>());
    let user_write = if user_doc.is_some() {
        crate::api::firebase::TransactionWrite::Update {
            document_path: format!("users/{user_id}"),
            fields: user_update,
        }
    } else {
        crate::api::firebase::TransactionWrite::Create {
            document_path: format!("users/{user_id}"),
            fields: user_update,
        }
    };
    let writes = vec![
        crate::api::firebase::TransactionWrite::Create {
            document_path: format!("users/{user_id}/immersion_logs/{log_id}"),
            fields: log_data,
        },
        user_write,
    ];
    if let Err(e) = firebase.commit_transaction(&transaction_id, writes).await {
        error!("Failed to save immersion log and stats: {:?}", e);
        ctx.say("Failed to save log. Please try again.").await?;
        return Ok(());
    }
    debug!("Created immersion log: {}", log_id);

    // Calculate streak from immersion_logs
    // We fetch logs, validte timestamps, and repair history to JST if needed
    let global_streak = match firebase
        .query_subcollection("users", &user_id, "immersion_logs")
        .await
    {
        Ok(logs) => {
            let mut dates: Vec<String> = logs
                .iter()
                .filter_map(|log| {
                    let timestamps = log.get("timestamps")?;

                    // Try to get explicit 'date' field first (YYYY-MM-DD)
                    if let Some(date_str) = timestamps.get("date").and_then(|v| v.as_str()) {
                        return Some(date_str.to_string());
                    }

                    // Fallback to 'created' timestamp for legacy logs
                    // Legacy bot (Node.js) used server local time (WIB/UTC+7) for raw dates
                    if let Some(created_str) = timestamps.get("created").and_then(|v| v.as_str()) {
                        if let Ok(created_utc) = DateTime::parse_from_rfc3339(created_str) {
                            // Convert to UTC+7 (WIB) to match legacy behavior
                            // Legacy toDateStringRaw just dumped local time
                            let wib_offset = chrono::FixedOffset::east_opt(7 * 3600).unwrap();
                            let wib_time = created_utc.with_timezone(&wib_offset);
                            return Some(wib_time.format("%Y-%m-%d").to_string());
                        }
                    }

                    None
                })
                .collect();

            // Inject current date to ensure it's counted even if DB read is stale
            dates.push(date_str.clone());

            streak::calculate_streak(&dates).current
        }
        Err(e) => {
            debug!("Failed to calculate streak: {:?}", e);
            // Even if fetch fails, we know we have at least 1 streak from today's activity
            1
        }
    };

    // Build response embed matching Node.js format
    let mut embed = serenity::CreateEmbed::new()
        .author(serenity::CreateEmbedAuthor::new(format!(
            "{} Logged",
            label
        )))
        .title(if raw_title != "-" {
            raw_title.clone()
        } else {
            String::new()
        })
        .field(
            "Progress",
            format!("+{} {}", format_amount(final_amount), unit),
            true,
        )
        .field(
            "Total",
            format!("{} {}", format_amount(updated_total), unit),
            true,
        )
        .field(
            "Streak",
            format!(
                "{} day{}",
                global_streak,
                if global_streak == 1 { "" } else { "s" }
            ),
            true,
        )
        .color(colors::IMMERSION)
        .footer(serenity::CreateEmbedFooter::new(
            if let Some(warn) = warning_msg {
                format!("{} | {}\n{}", user.name, label, warn)
            } else {
                format!("{} | {}", user.name, label)
            },
        ))
        .thumbnail(thumbnail.unwrap_or_else(|| user.face()));

    // Add clickable URL if available (YouTube, AniList, VNDB)
    if let Some(ref url) = log_url {
        embed = embed.url(url);
    } else if let Some(ref url) = anilist_url {
        embed = embed.url(url);
    } else if let Some(ref url) = vndb_url {
        embed = embed.url(url);
    }

    // Add comment if provided (Discord limit: 1024 characters for field value)
    let embed = if let Some(ref comment) = comment {
        const MAX_COMMENT_LENGTH: usize = 1000;
        const TRUNCATION_SUFFIX: &str = "... (dipotong, terlalu panjang)";
        let comment_text = if comment.chars().count() > MAX_COMMENT_LENGTH {
            let prefix_length = MAX_COMMENT_LENGTH - TRUNCATION_SUFFIX.chars().count();
            format!(
                "{}{}",
                comment.chars().take(prefix_length).collect::<String>(),
                TRUNCATION_SUFFIX
            )
        } else {
            comment.clone()
        };
        embed.field("Comment", comment_text, false)
    } else {
        embed
    };

    ctx.send(poise::CreateReply::default().embed(embed)).await?;

    Ok(())
}
fn update_media_stats(
    stats: &mut serde_json::Value,
    media_type: &str,
    amount: f64,
    unit: &str,
    label: &str,
    now: &chrono::DateTime<chrono::Utc>,
) -> f64 {
    let current_total = stats
        .get(media_type)
        .and_then(|value| value.get("total"))
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    let current_sessions = stats
        .get(media_type)
        .and_then(|value| value.get("sessions"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let best_streak = stats
        .get(media_type)
        .and_then(|value| value.get("bestStreak"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let current_streak = stats
        .get(media_type)
        .and_then(|value| value.get("currentStreak"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);

    stats[media_type] = json!({
        "total": current_total + amount,
        "sessions": current_sessions + 1,
        "lastActivity": now.to_rfc3339(),
        "bestStreak": best_streak,
        "currentStreak": current_streak,
        "unit": unit,
        "label": label
    });

    current_total + amount
}

/// Format amount for display (remove unnecessary decimal places)
fn format_amount(n: f64) -> String {
    if n == n.trunc() {
        (n as i64).to_string()
    } else {
        format!("{:.1}", n)
    }
}

// Local calculate_user_streak removed in favor of utils::streak::calculate_streak

async fn autocomplete_title(ctx: Context<'_>, partial: &str) -> impl Iterator<Item = String> {
    let mut results = Vec::new();

    // Attempt to find media_type in options
    let media_type_val = if let poise::Context::Application(app_ctx) = ctx {
        app_ctx
            .interaction
            .data
            .options
            .iter()
            .find(|o| o.name == "media_type")
            .and_then(|o| match &o.value {
                serenity::model::application::CommandDataOptionValue::String(s) => Some(s.clone()),
                serenity::model::application::CommandDataOptionValue::Integer(i) => match i {
                    0 => Some("visual_novel".to_string()),
                    1 => Some("manga".to_string()),
                    2 => Some("anime".to_string()),
                    _ => None,
                },
                _ => None,
            })
    } else {
        None
    };

    let http = &ctx.data().http_client;

    // Only search if length >= 2
    if let Some(mt) = media_type_val.as_deref() {
        match mt {
            "visual_novel" | "VisualNovel" => {
                if partial.len() >= 2 {
                    if let Ok(vns) = vndb::search_vns(http, partial, 10).await {
                        for vn in vns {
                            let released = vn.released.unwrap_or_default();
                            // Format: "Title (Year)|ID"
                            let mut entry = format!("{} ({})|{}", vn.title, released, vn.id);

                            // Truncate if too long (Discord limit 100 characters)
                            if entry.chars().count() > 100 {
                                let available = 100usize.saturating_sub(vn.id.chars().count() + 1);
                                entry = if available == 0 {
                                    truncate(&entry, 100)
                                } else {
                                    format!("{}|{}", truncate(&vn.title, available), vn.id)
                                };
                            }

                            results.push(entry);
                        }
                    }
                }
            }
            "anime" | "Anime" | "manga" | "Manga" => {
                if partial.len() >= 2 {
                    let al_type = if mt.eq_ignore_ascii_case("anime") {
                        anilist::MediaType::Anime
                    } else {
                        anilist::MediaType::Manga
                    };
                    if let Ok(medias) = anilist::search_media(http, partial, al_type, 10).await {
                        for media in medias {
                            let mut entry = format!("{}|{}", media.title, media.id);
                            if entry.chars().count() > 100 {
                                let id = media.id.to_string();
                                let available = 100usize.saturating_sub(id.chars().count() + 1);
                                entry = if available == 0 {
                                    truncate(&entry, 100)
                                } else {
                                    format!("{}|{}", truncate(&media.title, available), id)
                                };
                            }
                            results.push(entry);
                        }
                    }
                }
            }
            _ => {}
        }
    } else {
        results.push("⚠️ Select Media Type First".to_string());
    }

    // If no results, suggest the partial input itself
    if results.is_empty() && !partial.is_empty() {
        results.push(partial.to_string());
    }

    results.into_iter()
}

const MAX_WEB_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

fn parse_web_url(input: &str) -> anyhow::Result<(reqwest::Url, String, u16)> {
    let url = reqwest::Url::parse(input)?;
    let default_port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        _ => anyhow::bail!("Only HTTP and HTTPS URLs are supported"),
    };

    if !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|port| port != default_port)
    {
        anyhow::bail!("URL credentials and custom ports are not supported");
    }

    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("URL has no host"))?
        .to_string();
    Ok((url, host, default_port))
}

fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [first, second, third, _] = address.octets();
            !address.is_private()
                && !address.is_loopback()
                && !address.is_link_local()
                && !address.is_broadcast()
                && !address.is_multicast()
                && !address.is_unspecified()
                && first != 0
                && first < 224
                && !(first == 100 && (64..=127).contains(&second))
                && !(first == 192
                    && ((second == 0 && (third == 0 || third == 2))
                        || (second == 88 && third == 99)))
                && !(first == 198
                    && ((18..=19).contains(&second) || (second == 51 && third == 100)))
                && !(first == 203 && second == 0 && third == 113)
        }
        IpAddr::V6(address) => {
            if let Some(ipv4) = address.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(ipv4));
            }

            let [first, second, ..] = address.segments();
            (first & 0xe000) == 0x2000
                && !address.is_loopback()
                && !address.is_unspecified()
                && !address.is_multicast()
                && !address.is_unique_local()
                && !address.is_unicast_link_local()
                && !(first == 0x2001 && second <= 0x01ff)
                && !(first == 0x2001 && second == 0x0db8)
                && first != 0x2002
                && !(first == 0x3fff && (second & 0xfff0) == 0)
        }
    }
}

async fn fetch_page_title(url: &str) -> anyhow::Result<Option<String>> {
    let (url, host, port) = parse_web_url(url)?;
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await?
        .collect();

    if addresses.is_empty() || addresses.iter().any(|address| !is_public_ip(address.ip())) {
        anyhow::bail!("URL host must resolve only to public IP addresses");
    }

    let mut client_builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if host.parse::<IpAddr>().is_err() {
        client_builder = client_builder.resolve(&host, addresses[0]);
    }
    let client = client_builder.build()?;
    let mut response = client.get(url).send().await?;

    if !response.status().is_success() {
        return Ok(None);
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_WEB_RESPONSE_BYTES as u64)
    {
        anyhow::bail!("Web page is too large");
    }

    let mut html = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if html.len().saturating_add(chunk.len()) > MAX_WEB_RESPONSE_BYTES {
            anyhow::bail!("Web page is too large");
        }
        html.extend_from_slice(&chunk);
    }

    let html = String::from_utf8_lossy(&html);
    let document = Html::parse_document(&html);
    let title_selector = Selector::parse("title").expect("static title selector");
    let title = document
        .select(&title_selector)
        .next()
        .map(|element| element.text().collect::<String>().trim().to_string())
        .filter(|title| !title.is_empty());
    if title.is_some() {
        return Ok(title);
    }

    let meta_selector =
        Selector::parse(r#"meta[property="og:title"]"#).expect("static Open Graph selector");
    Ok(document
        .select(&meta_selector)
        .next()
        .and_then(|element| element.value().attr("content"))
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string))
}

#[cfg(test)]
mod web_url_tests {
    use super::{is_public_ip, parse_web_url, update_media_stats};
    use serde_json::json;
    use std::net::IpAddr;

    #[test]
    fn rejects_non_public_ip_ranges() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "100.64.0.1",
            "169.254.1.1",
            "192.0.2.1",
            "198.18.0.1",
            "203.0.113.1",
            "::1",
            "fc00::1",
            "2001:db8::1",
        ] {
            let ip = address.parse::<IpAddr>().unwrap();
            assert!(!is_public_ip(ip), "unexpectedly accepted {address}");
        }
    }

    #[test]
    fn accepts_global_ip_ranges() {
        for address in ["8.8.8.8", "2606:4700:4700::1111"] {
            let ip = address.parse::<IpAddr>().unwrap();
            assert!(is_public_ip(ip), "unexpectedly rejected {address}");
        }
    }

    #[test]
    fn only_accepts_http_urls_without_credentials_or_custom_ports() {
        assert!(parse_web_url("https://example.com/article").is_ok());
        assert!(parse_web_url("file:///etc/passwd").is_err());
        assert!(parse_web_url("https://user@example.com/").is_err());
        assert!(parse_web_url("https://example.com:8443/").is_err());
    }
    #[test]
    fn updating_one_media_keeps_other_media_stats() {
        let mut stats = json!({
            "anime": { "total": 1.0, "sessions": 1 },
            "manga": { "total": 4.0, "sessions": 2 }
        });
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap();

        let total = update_media_stats(&mut stats, "anime", 2.0, "episodes", "Anime", &now);

        assert_eq!(total, 3.0);
        assert_eq!(stats["anime"]["total"].as_f64(), Some(3.0));
        assert_eq!(stats["anime"]["sessions"].as_i64(), Some(2));
        assert_eq!(stats["manga"]["total"].as_f64(), Some(4.0));
        assert_eq!(stats["manga"]["sessions"].as_i64(), Some(2));
    }
}
