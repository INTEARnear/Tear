#[cfg(feature = "ai-moderator-module")]
pub mod ai;
pub mod apis;
pub mod chat;
pub mod cosmetics;
pub mod explorers;
pub mod intear_api;
pub mod markdownv2;
pub mod nep297_events;
pub mod requests;
pub mod response_time;
pub mod rpc;
pub mod store;
pub mod telegram_stats;
pub mod tokens;
pub mod transfer;

use std::time::Duration;

use chrono::{DateTime, Utc};
use near_kit::{
    Near, NearBuilder, SigningNear,
    rpc::{BoxFuture, ReqwestTransport, RpcError, RpcTransport, TransportResponse},
    signer::{InMemorySigner, SecretKey},
    transaction::ExecutedOptimistic,
};
use near_primitives::{hash::CryptoHash, types::AccountId};
use serde::{Deserialize, Serialize};
use teloxide::{prelude::UserId, types::ChatId, utils::markdown};
use tracing::Instrument;

use response_time::Part;

pub const SLIME_USER_ID: UserId = if cfg!(debug_assertions) {
    UserId(5000853605)
} else {
    UserId(7091308405)
};

pub fn format_duration(duration: Duration) -> String {
    let mut duration = duration;
    let mut result = String::new();
    let mut components = 0;
    const MAX_COMPONENTS: usize = 2;
    if duration.as_secs() >= 86400 && components < MAX_COMPONENTS {
        result.push_str(&format!("{}d ", duration.as_secs() / 86400));
        duration = Duration::from_secs(duration.as_secs() % 86400);
        components += 1;
    }
    if duration.as_secs() >= 3600 && components < MAX_COMPONENTS {
        result.push_str(&format!("{}h ", duration.as_secs() / 3600));
        duration = Duration::from_secs(duration.as_secs() % 3600);
        components += 1;
    }
    if duration.as_secs() >= 60 && components < MAX_COMPONENTS {
        result.push_str(&format!("{}m ", duration.as_secs() / 60));
        duration = Duration::from_secs(duration.as_secs() % 60);
        components += 1;
    }
    if duration.as_secs() > 0 && components < MAX_COMPONENTS {
        result.push_str(&format!("{}s", duration.as_secs()));
        components += 1;
    }
    if components == 0 {
        result.push_str("in less than a second");
    }
    result.trim_end().to_string()
}

/// In the time zone and language of whoever reads it. Telegram apps that don't support it show UTC.
pub fn format_date_time(date_time: DateTime<Utc>) -> String {
    let utc = markdown::escape(&date_time.format("%Y-%m-%d %H:%M UTC").to_string());
    let timestamp = date_time.timestamp();
    // Telegram doesn't support dates after 2038
    if timestamp > i32::MAX.into() {
        return utc;
    }
    format!("![{utc}](tg://time?unix={timestamp}&format=Dt)")
}

pub fn parse_duration(input: &str) -> Option<Duration> {
    let mut total = Duration::default();
    let mut number = String::new();

    let chars = input.chars().peekable();
    for ch in chars {
        if ch.is_ascii_digit() {
            number.push(ch);
        } else {
            let value: u64 = number.parse().ok()?;
            number.clear();
            let unit_seconds = match ch {
                'd' => 24 * 60 * 60,
                'h' => 60 * 60,
                'm' => 60,
                's' => 1,
                _ => return None,
            };
            total = total.checked_add(Duration::from_secs(value.checked_mul(unit_seconds)?))?;
        }
    }

    if !number.is_empty() {
        return None;
    }

    Some(total)
}

#[derive(Deserialize, Debug)]
pub struct NftToken {
    pub token_id: String,
    pub owner_id: AccountId,
    pub metadata: Option<NftTokenMetadata>, // only NEP-177
}

#[derive(Deserialize, Debug)]
pub struct NftTokenMetadata {
    pub title: Option<String>,
    // pub description: Option<String>,
    #[serde(flatten)]
    pub media: Option<Media>,
    // pub copies: Option<u64>,
    // pub issued_at: Option<u64>,  // unix epoch in milliseconds timestamp
    // pub expires_at: Option<u64>, // unix epoch in milliseconds timestamp
    // pub starts_at: Option<u64>,  // unix epoch in milliseconds timestamp
    // pub updated_at: Option<u64>, // unix epoch in milliseconds timestamp
    // pub extra: Option<String>,
    // #[serde(flatten)]
    // pub reference: Option<Reference>,
}

// #[derive(Deserialize, Debug)]
// pub struct Reference {
//     reference: String,
//     reference_hash: Option<CryptoHash>, // Most tokens don't follow the NEP
// }

#[derive(Deserialize, Debug)]
pub struct Media {
    pub media: String,
    pub media_hash: Option<CryptoHash>, // Most tokens don't follow the NEP
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct UserInChat {
    pub chat_id: ChatId,
    pub user_id: UserId,
}

#[derive(Clone)]
pub struct MeasuredTransport(ReqwestTransport);

impl RpcTransport for MeasuredTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> BoxFuture<'_, Result<TransportResponse, RpcError>> {
        let name = response_time::rpc_step_name(&serde_json::from_slice(&body).unwrap_or_default());
        let request = self.0.post_json(url, headers, body);
        Box::pin(response_time::step(Part::Rpc, name, request))
    }
}

lazy_static::lazy_static! {
    pub static ref NEAR_RPC_TRANSPORT: MeasuredTransport = MeasuredTransport(ReqwestTransport::with_client(
        near_kit::reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap(),
    ));
    pub static ref NEAR_CLIENT: Near = {
        let mut rpc_urls = vec![
            "https://rpc.intea.rs".to_string(),
            "https://rpc.shitzuapes.xyz".to_string(),
            "https://rpc.near.org".to_string(),
        ];
        if let Ok(additional_rpc_urls) = std::env::var("RPC_URL") {
            rpc_urls = [
                additional_rpc_urls
                    .split(',')
                    .map(|s| s.to_string())
                    .collect(),
                rpc_urls,
            ]
            .concat();
        }
        let primary_rpc_url = rpc_urls.remove(0);
        rpc_urls
            .into_iter()
            .fold(
                Near::custom(primary_rpc_url, "mainnet"),
                NearBuilder::fallback,
            )
            .transport(NEAR_RPC_TRANSPORT.clone())
            .build()
    };
}

/// `tokio::spawn`, but what the task logs keeps the user, module and request of the current span, and
/// it's a part of the measured response time
pub fn spawn_in_span<F>(task: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future<Output: Send> + Send + 'static,
{
    tokio::spawn(response_time::keep_measuring(task.in_current_span()))
}

/// Transactions sent with it wait until they're executed, not until that's final
pub fn signing_client(
    account_id: &AccountId,
    secret_key: &SecretKey,
) -> SigningNear<ExecutedOptimistic> {
    NEAR_CLIENT
        .with_signer(InMemorySigner::new(account_id, secret_key.clone()))
        .wait_until()
}
