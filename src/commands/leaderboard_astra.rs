// /leaderboard-astra: the top 10 of the astraJLPT leaderboard as an image.
//
// Drop this file into src/commands/ of the Ayumi bot (ayumi-rs). It needs no
// new crates and no new fields in `Data`. See contrib/ayumi/README.md in the
// astraJLPT repository for the three lines to add and the .env settings.

use crate::{Context, Error};
use poise::serenity_prelude as serenity;
use std::time::Duration;

/// Which board to show
#[derive(Debug, Clone, Copy, poise::ChoiceParameter)]
pub enum AstraBoard {
    #[name = "Ujian JLPT"]
    Jlpt,
    #[name = "Minggu ini"]
    Week,
    #[name = "Kartu hafal"]
    Cards,
}

impl AstraBoard {
    fn key(self) -> &'static str {
        match self {
            AstraBoard::Jlpt => "jlpt",
            AstraBoard::Week => "week",
            AstraBoard::Cards => "cards",
        }
    }
}

/// JLPT level (for the exam board)
#[derive(Debug, Clone, Copy, poise::ChoiceParameter)]
pub enum AstraLevel {
    N5,
    N4,
    N3,
    N2,
    N1,
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_owned())
}

/// Top 10 astraJLPT: ujian JLPT, minggu ini, atau kartu hafal
#[poise::command(slash_command, rename = "leaderboard-astra")]
pub async fn leaderboard_astra(
    ctx: Context<'_>,
    #[description = "Papan peringkat (bawaan: Ujian JLPT)"] papan: Option<AstraBoard>,
    #[description = "Level untuk papan Ujian JLPT (bawaan: level yang paling ramai)"] level: Option<AstraLevel>,
) -> Result<(), Error> {
    ctx.defer().await?;

    let Some(token) = std::env::var("ASTRA_BOT_TOKEN").ok().filter(|t| !t.trim().is_empty()) else {
        ctx.say("Leaderboard astraJLPT belum diatur (ASTRA_BOT_TOKEN kosong).").await?;
        return Ok(());
    };
    let api = env_or("ASTRA_API_URL", "http://127.0.0.1:8787");
    let site = env_or("ASTRA_SITE_URL", "https://astra.philiaspace.my.id");

    let board = papan.unwrap_or(AstraBoard::Jlpt).key();
    let mut query = format!("board={board}");
    if let (Some(level), "jlpt") = (level, board) {
        query.push_str(&format!("&level={level:?}"));
    }

    let response = reqwest::Client::new()
        .get(format!("{}/api/bot/leaderboard.png?{query}&top=10", api.trim_end_matches('/')))
        .bearer_auth(token)
        .timeout(Duration::from_secs(20))
        .send()
        .await;
    let png = match response {
        Ok(r) if r.status().is_success() => r.bytes().await?,
        Ok(r) => {
            tracing::warn!("leaderboard-astra: astraJLPT answered {}", r.status());
            ctx.say("Gagal mengambil leaderboard astraJLPT. Coba lagi nanti.").await?;
            return Ok(());
        }
        Err(e) => {
            tracing::warn!("leaderboard-astra: {e}");
            ctx.say("astraJLPT sedang tidak bisa dihubungi. Coba lagi nanti.").await?;
            return Ok(());
        }
    };

    let link = format!("{}/leaderboard?{query}", site.trim_end_matches('/'));
    ctx.send(
        poise::CreateReply::default()
            .content(format!("Peringkat lengkap: <{link}>"))
            .attachment(serenity::CreateAttachment::bytes(png.to_vec(), "leaderboard-astra.png")),
    )
    .await?;
    Ok(())
}
