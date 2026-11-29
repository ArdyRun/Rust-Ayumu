use chrono::{DateTime, Utc};
use lru::LruCache;
use once_cell::sync::Lazy;
use poise::serenity_prelude as serenity;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, error};

use crate::api::llm::{completion_chat_with_fallback, ChatMessage};
use crate::features::custom_prompt::get_user_custom_prompt;
use crate::models::guild::GuildConfig;
use crate::utils::ayumi_prompt::AYUMI_SYSTEM_PROMPT;
use crate::Data;

// ============ User Context ============

/// User data with context for personalized responses
#[derive(Debug, Clone)]
pub struct UserData {
    #[allow(dead_code)]
    pub user_id: u64,
    #[allow(dead_code)]
    pub username: String,
    #[allow(dead_code)]
    pub display_name: String,
    pub nickname: Option<String>,
    pub best_name: String,
    pub interaction_count: u32,
    pub last_interaction: DateTime<Utc>,
    #[allow(dead_code)]
    pub conversation_history: Vec<ChatMessage>,
}

impl UserData {
    pub fn new(user_id: u64, username: &str, display_name: &str, nickname: Option<&str>) -> Self {
        let best_name = nickname.unwrap_or(display_name).to_string();
        Self {
            user_id,
            username: username.to_string(),
            display_name: display_name.to_string(),
            nickname: nickname.map(|s| s.to_string()),
            best_name,
            interaction_count: 1,
            last_interaction: Utc::now(),
            conversation_history: Vec::new(),
        }
    }
}
fn is_chat_rate_limited(last_interaction: &DateTime<Utc>, now: &DateTime<Utc>) -> bool {
    now.signed_duration_since(last_interaction.clone())
        .num_milliseconds()
        < CHAT_COOLDOWN_MILLISECONDS
}

// Global caches
type HistoryCache = LruCache<u64, Vec<ChatMessage>>;
type UserCache = LruCache<u64, UserData>;

const MAX_CACHED_USERS: usize = 1000;
const CHAT_COOLDOWN_MILLISECONDS: i64 = 10_000;

static CONVERSATION_HISTORY: Lazy<Arc<Mutex<HistoryCache>>> =
    Lazy::new(|| Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(100).unwrap()))));

static USER_DATA: Lazy<Arc<Mutex<UserCache>>> = Lazy::new(|| {
    Arc::new(Mutex::new(LruCache::new(
        NonZeroUsize::new(MAX_CACHED_USERS).unwrap(),
    )))
});

static AI_REQUESTS: Lazy<Semaphore> = Lazy::new(|| Semaphore::new(4));

// ============ Detection Functions ============

#[allow(dead_code)]
fn detect_image_generation(text: &str) -> bool {
    let keywords = [
        "buatkan gambar",
        "generate gambar",
        "buat gambar",
        "gambarkan",
        "draw",
        "create image",
        "bikin gambar",
        "lukis",
        "sketch",
        "ilustrasi",
        "visualisasi",
        "make an image",
        "buatkan ilustrasi",
        "create illustration",
        "gambar anime",
        "anime art",
        "pixel art",
        "artwork",
    ];
    let lower = text.to_lowercase();
    keywords.iter().any(|k| lower.contains(k))
}

/// Ayumi channel = free chat; elsewhere only direct mentions or replies to Ayumi.
fn should_handle_chat(
    in_ayumi_channel: bool,
    has_direct_mention: bool,
    is_reply_to_bot: bool,
    mention_everyone: bool,
) -> bool {
    if in_ayumi_channel {
        return true;
    }
    (has_direct_mention || is_reply_to_bot) && !mention_everyone
}

// ============ Smart Message Chunking ============

/// Split message by lines to avoid cutting words
fn smart_chunk_message(text: &str, max_len: usize) -> Vec<String> {
    if text.len() <= max_len {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current_chunk = String::new();

    for line in text.lines() {
        // If single line is too long, split it
        if line.len() > max_len {
            // First, push current chunk if not empty
            if !current_chunk.is_empty() {
                chunks.push(current_chunk);
                current_chunk = String::new();
            }

            // Split long line by words
            let mut word_chunk = String::new();
            for word in line.split_whitespace() {
                if word_chunk.len() + word.len() + 1 > max_len {
                    if !word_chunk.is_empty() {
                        chunks.push(word_chunk);
                    }
                    word_chunk = word.to_string();
                } else {
                    if !word_chunk.is_empty() {
                        word_chunk.push(' ');
                    }
                    word_chunk.push_str(word);
                }
            }
            if !word_chunk.is_empty() {
                current_chunk = word_chunk;
            }
        } else if current_chunk.len() + line.len() + 1 > max_len {
            // Push current chunk and start new one
            if !current_chunk.is_empty() {
                chunks.push(current_chunk);
            }
            current_chunk = line.to_string();
        } else {
            // Add line to current chunk
            if !current_chunk.is_empty() {
                current_chunk.push('\n');
            }
            current_chunk.push_str(line);
        }
    }

    // Don't forget last chunk
    if !current_chunk.is_empty() {
        chunks.push(current_chunk);
    }

    chunks
}

// ============ Main Handler ============

pub async fn handle_message(
    ctx: &serenity::Context,
    msg: &serenity::Message,
    data: &Data,
) -> Result<(), anyhow::Error> {
    if msg.author.bot {
        return Ok(());
    }

    let guild_id = match msg.guild_id {
        Some(gid) => gid.to_string(),
        None => return Ok(()),
    };

    // Determine trigger mode: ayumi channel (free chat) vs other channels (direct @mention only)
    let bot_id = ctx.cache.current_user().id;

    // Get guild config for ayumi_channel_id
    let ayumi_channel_id = {
        let config = if let Some(cached) = data.guild_configs.get(&guild_id) {
            cached.clone()
        } else {
            match data.firebase.get_document("guilds", &guild_id).await {
                Ok(Some(doc)) => {
                    let cfg = serde_json::from_value::<GuildConfig>(doc).unwrap_or_default();
                    data.guild_configs.insert(guild_id.clone(), cfg.clone());
                    cfg
                }
                _ => GuildConfig::default(),
            }
        };
        config.ayumi_channel_id
    };

    let in_ayumi_channel = ayumi_channel_id
        .as_ref()
        .map_or(false, |id| msg.channel_id.to_string() == *id);

    let has_direct_mention = msg.mentions.iter().any(|u| u.id == bot_id);
    let is_reply_to_bot = msg
        .referenced_message
        .as_ref()
        .map_or(false, |r| r.author.id == bot_id);

    if !should_handle_chat(
        in_ayumi_channel,
        has_direct_mention,
        is_reply_to_bot,
        msg.mention_everyone,
    ) {
        return Ok(());
    }

    let clean_content = if in_ayumi_channel {
        // Ayumi channel: free chat, use message as-is
        msg.content.clone()
    } else {
        // Strip mention tags (reply-only triggers have none)
        msg.content
            .replace(&format!("<@{}>", bot_id), "")
            .replace(&format!("<@!{}>", bot_id), "")
            .trim()
            .to_string()
    };

    if clean_content.is_empty() {
        return Ok(());
    }
    let _permit = match AI_REQUESTS.try_acquire() {
        Ok(permit) => permit,
        Err(_) => return Ok(()),
    };

    let _typing = msg.channel_id.start_typing(&ctx.http);

    // Get or create user data
    let user_id = msg.author.id.get();
    let nickname = msg.member.as_ref().and_then(|m| m.nick.as_deref());
    let display_name = msg
        .author
        .global_name
        .as_deref()
        .unwrap_or(&msg.author.name);

    let now = Utc::now();
    let (user_name, interaction_count) = {
        let mut users = USER_DATA.lock().await;
        if let Some(user_data) = users.get_mut(&user_id) {
            if is_chat_rate_limited(&user_data.last_interaction, &now) {
                return Ok(());
            }
            user_data.interaction_count += 1;
            user_data.last_interaction = now.clone();
            if let Some(nickname) = nickname {
                user_data.nickname = Some(nickname.to_string());
                user_data.best_name = nickname.to_string();
            }
            (user_data.best_name.clone(), user_data.interaction_count)
        } else {
            let mut user_data = UserData::new(user_id, &msg.author.name, display_name, nickname);
            user_data.last_interaction = now;
            let result = (user_data.best_name.clone(), user_data.interaction_count);
            users.put(user_id, user_data);
            result
        }
    };

    // Get conversation history
    let history_clone = {
        let mut cache = CONVERSATION_HISTORY.lock().await;
        cache.get(&user_id).cloned().unwrap_or_default()
    };

    let mut messages = history_clone;
    messages.push(ChatMessage {
        role: "user".to_string(),
        content: clean_content.clone(),
    });

    debug!(
        "Processing text chat for user {} (interaction #{})",
        user_name, interaction_count
    );

    // Build context with user info
    let user_context = format!(
        "User ini namanya {}. Sudah {} kali berinteraksi dengan Ayumi.",
        user_name, interaction_count
    );

    let system_prompt =
        get_user_custom_prompt(user_id).unwrap_or_else(|| AYUMI_SYSTEM_PROMPT.to_string());

    let full_prompt = format!("{}\n\n{}", system_prompt, user_context);

    let response = match completion_chat_with_fallback(data, &full_prompt, messages.clone()).await {
        Ok(res) => res,
        Err(e) => {
            error!("Ayumi chat error: {:?}", e);
            "Maaf, Ayumi lagi pusing... Coba lagi nanti ya.".to_string()
        }
    };

    // Send reply with smart chunking
    let chunks = smart_chunk_message(&response, 1950);
    for (i, chunk) in chunks.iter().enumerate() {
        if i == 0 {
            let content = if chunks.len() > 1 {
                format!("{}\n\n*Lanjut di pesan berikutnya...*", chunk)
            } else {
                chunk.to_string()
            };
            msg.reply(ctx, &content).await?;
        } else if i == chunks.len() - 1 {
            msg.channel_id.say(&ctx.http, chunk).await?;
        } else {
            msg.channel_id
                .say(&ctx.http, format!("{}\n\n*Lanjut...*", chunk))
                .await?;
        }
    }

    // Update history
    {
        let mut cache = CONVERSATION_HISTORY.lock().await;
        messages.push(ChatMessage {
            role: "assistant".to_string(),
            content: response,
        });

        if messages.len() > 20 {
            messages = messages.iter().rev().take(20).rev().cloned().collect();
        }

        cache.put(user_id, messages);
    }

    Ok(())
}
#[cfg(test)]
mod tests {
    use super::{is_chat_rate_limited, should_handle_chat, CHAT_COOLDOWN_MILLISECONDS};
    use chrono::{DateTime, Duration, Utc};

    #[test]
    fn chat_cooldown_blocks_requests_before_ten_seconds_only() {
        let last = DateTime::<Utc>::from_timestamp(100, 0).unwrap();
        let just_before = last + Duration::milliseconds(CHAT_COOLDOWN_MILLISECONDS - 1);
        let at_boundary = last + Duration::milliseconds(CHAT_COOLDOWN_MILLISECONDS);

        assert!(is_chat_rate_limited(&last, &just_before));
        assert!(!is_chat_rate_limited(&last, &at_boundary));
    }

    #[test]
    fn replies_to_bot_trigger_chat_without_mention() {
        // Reply to Ayumi's message, no @mention.
        assert!(should_handle_chat(false, false, true, false));
        // Plain message with neither mention nor reply.
        assert!(!should_handle_chat(false, false, false, false));
        // Reply with @everyone stays blocked.
        assert!(!should_handle_chat(false, false, true, true));
        // Ayumi channel is free chat.
        assert!(should_handle_chat(true, false, false, false));
    }
}
