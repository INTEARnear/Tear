use std::collections::HashMap;

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde::Deserialize;
use teloxide::{
    prelude::{ChatId, Requester},
    utils::markdown,
};

use super::{chat::get_chat_cached_5m, requests::get_cached_5m};
use crate::tgbot::BotData;

#[derive(Deserialize, Debug)]
struct Cosmetics {
    referrers: HashMap<String, Referrer>,
    users: HashMap<String, Badge>,
    series: HashMap<String, Series>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Referrer {
    pub emoji: String,
    pub telegram_custom_emoji_id: String,
    pub name: String,
}

/// The badge of a cosmetic a trader shows
#[derive(Deserialize, Debug, Clone)]
pub struct Badge {
    pub name: String,
    pub description: String,
    pub emoji: String,
    pub telegram_custom_emoji_id: String,
    /// The kind of its series
    pub series: String,
}

/// A series of badges, which a trader picks to show the badge they have of it
#[derive(Deserialize, Debug, Clone)]
pub struct Series {
    pub name: String,
    /// How to get its badges
    pub description: String,
    /// The custom emoji of its badge of no tier
    pub neutral_telegram_custom_emoji_id: String,
    /// Its badges' cosmetics, worst to best
    pub badges: Vec<String>,
}

async fn get_cosmetics() -> Option<Cosmetics> {
    match get_cached_5m::<Cosmetics>("https://api.intea.rs/cosmetics").await {
        Ok(cosmetics) => Some(cosmetics),
        Err(err) => {
            tracing::warn!("Failed to get cosmetics: {err:?}");
            None
        }
    }
}

pub async fn get_referrer(referrer: &str) -> Option<Referrer> {
    get_cosmetics().await?.referrers.remove(referrer)
}

/// Every series, by its kind, and every badge, by its cosmetic
pub async fn get_series_and_badges() -> Option<(HashMap<String, Series>, HashMap<String, Badge>)> {
    let cosmetics = get_cosmetics().await?;
    Some((cosmetics.series, cosmetics.users))
}

/// The cosmetic of the badge the account shows, and its badge, or none for an account without one
async fn get_user_badge(account_id: &str) -> Option<(String, Badge)> {
    #[derive(Deserialize)]
    struct UserCosmetic {
        cosmetic: Option<String>,
    }

    let cosmetic = match get_cached_5m::<UserCosmetic>(&format!(
        "https://api.intea.rs/cosmetics/{account_id}"
    ))
    .await
    {
        Ok(user) => user.cosmetic?,
        Err(err) => {
            tracing::warn!("Failed to get the cosmetic of {account_id}: {err:?}");
            return None;
        }
    };
    let badge = get_cosmetics().await?.users.remove(&cosmetic)?;
    Some((cosmetic, badge))
}

/// `emoji` as the custom emoji `telegram_custom_emoji_id`, as MarkdownV2
pub fn custom_emoji(emoji: &str, telegram_custom_emoji_id: &str) -> String {
    format!(
        "![{}](tg://emoji?id={telegram_custom_emoji_id})",
        markdown::escape(emoji),
    )
}

/// The start parameter of the bot's explanation of a referrer: its account in URL-safe base64, as
/// start parameters can't have dots
fn referrer_start_parameter(referrer: &str) -> String {
    format!("referrer-{}", BASE64_URL_SAFE_NO_PAD.encode(referrer))
}

/// The referrer a start parameter explains, none for one that doesn't explain a referrer
pub fn referrer_of_start_parameter(start_parameter: &str) -> Option<String> {
    let encoded = start_parameter.strip_prefix("referrer-")?;
    String::from_utf8(BASE64_URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()
}

/// The start parameter of the bot's explanation of a badge
fn badge_start_parameter(cosmetic: &str) -> String {
    format!("badge-{cosmetic}")
}

/// The cosmetic of the badge a start parameter explains, none for one that doesn't explain a badge
pub fn badge_of_start_parameter(start_parameter: &str) -> Option<&str> {
    start_parameter.strip_prefix("badge-")
}

/// Where cosmetics are shown, which decides how
#[derive(Clone, Copy)]
pub enum CosmeticsPlace<'a> {
    /// A chat the bot sends a message to
    Chat(&'a BotData, ChatId),
    /// An inline query's result, which can be sent to any chat, so it's shown as in chats other
    /// than public channels
    InlineResult,
}

/// `emoji` and a space as `place` shows a cosmetic, as MarkdownV2. Public channels show it plain,
/// linking to the bot's explanation of it at `start_parameter` for readers who don't know it, and
/// other chats show it as its custom emoji.
async fn cosmetic_emoji(
    place: CosmeticsPlace<'_>,
    emoji: &str,
    telegram_custom_emoji_id: &str,
    start_parameter: &str,
) -> Result<String, anyhow::Error> {
    if let CosmeticsPlace::Chat(bot, chat_id) = place
        && chat_id.is_channel_or_supergroup()
    {
        let chat = get_chat_cached_5m(bot.bot(), chat_id).await?;
        if chat.is_channel() && chat.username().is_some() {
            let bot_username = bot
                .bot()
                .get_me()
                .await?
                .username
                .clone()
                .expect("Bot username not found");
            return Ok(format!(
                "[{}](https://t.me/{bot_username}?start={start_parameter}) ",
                markdown::escape(emoji),
            ));
        }
    }
    Ok(format!(
        "{} ",
        custom_emoji(emoji, telegram_custom_emoji_id)
    ))
}

/// The referrer's emoji and a space, as MarkdownV2, as `place` shows it, or nothing for a referrer
/// without one, or when it can't be shown, as it's only decoration
pub async fn get_referrer_emoji(referrer: &str, place: CosmeticsPlace<'_>) -> String {
    let Some(cosmetics) = get_referrer(referrer).await else {
        return String::new();
    };
    cosmetic_emoji(
        place,
        &cosmetics.emoji,
        &cosmetics.telegram_custom_emoji_id,
        &referrer_start_parameter(referrer),
    )
    .await
    .unwrap_or_else(|err| {
        tracing::warn!("Failed to show the emoji of referrer {referrer}: {err:?}");
        String::new()
    })
}

/// The account's badge and a space, as MarkdownV2, as `place` shows it, or nothing for an account
/// without one, or when it can't be shown, as it's only decoration
pub async fn get_user_emoji(account_id: &str, place: CosmeticsPlace<'_>) -> String {
    let Some((cosmetic, badge)) = get_user_badge(account_id).await else {
        return String::new();
    };
    cosmetic_emoji(
        place,
        &badge.emoji,
        &badge.telegram_custom_emoji_id,
        &badge_start_parameter(&cosmetic),
    )
    .await
    .unwrap_or_else(|err| {
        tracing::warn!("Failed to show the badge of {account_id}: {err:?}");
        String::new()
    })
}
