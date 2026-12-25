use std::any::{Any, TypeId};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use std::{collections::HashMap, sync::Arc};

use crate::bot_commands::PoolId;
use crate::tgbot::NotificationDestination;
use crate::{
    bot_commands::{MessageCommand, PaymentReference},
    indexer_events::IndexerEventHandler,
    tgbot::{BotData, MustAnswerCallbackQuery, TgCallbackContext},
    utils::{
        intear_api::{ApiError, INTEAR_API_WEBSOCKET_URL, Table},
        tokens::{TokenDecimals, WRAP_NEAR},
    },
};

use crate::near_utils::{FtBalance, dec_format};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dashmap::{
    DashMap,
    mapref::{multiple::RefMulti, one::Ref},
};
use futures_util::{FutureExt, SinkExt, StreamExt};
use mongodb::Database;
use near_primitives::types::{AccountId, BlockHeight};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_with::DisplayFromStr;
use teloxide::prelude::{ChatId, Message, UserId};
use teloxide::types::{InlineQuery, InlineQueryResult};
use tokio::sync::{RwLock, RwLockReadGuard};
use tokio_tungstenite::tungstenite::Message as WebSocketMessage;

pub struct Xeon {
    state: Arc<XeonState>,
}

impl Xeon {
    pub async fn new(db: Database) -> Result<Self, anyhow::Error> {
        let state = Arc::new(XeonState::new(db).await);
        Ok(Self { state })
    }

    pub fn state(&self) -> &XeonState {
        &self.state
    }

    pub fn arc_clone_state(&self) -> Arc<XeonState> {
        Arc::clone(&self.state)
    }

    pub async fn start_tg_bots(&self) -> Result<(), anyhow::Error> {
        for module in self.state.bot_modules().await.iter() {
            module.start().await?;
        }

        for bot in self.state.bots() {
            bot.start_polling().await?;
        }

        Ok(())
    }
}

pub struct XeonState {
    bots: DashMap<UserId, BotData>,
    bot_modules: RwLock<Vec<Arc<dyn XeonBotModule>>>,
    indexer_event_handlers: RwLock<Vec<Arc<dyn IndexerEventHandler>>>,
    db: Database,
    prices: Arc<RwLock<HashMap<AccountId, TokenInfo>>>,
    resource_providers: RwLock<
        HashMap<
            TypeId,
            Box<
                dyn Fn(
                        Box<dyn Any>,
                    ) -> Pin<
                        Box<dyn Future<Output = Option<Box<dyn Any>>> + Send + Sync + 'static>,
                    > + Send
                    + Sync
                    + 'static,
            >,
        >,
    >,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum VoteOption {
    Intear,
    Tear,
}

fn float_as_string<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    s.parse().map_err(serde::de::Error::custom)
}

#[serde_with::serde_as]
#[derive(Debug, Deserialize, Clone)]
pub struct TokenInfo {
    pub account_id: AccountId,
    #[serde(deserialize_with = "float_as_string")]
    pub price_usd_raw: f64,
    #[serde(deserialize_with = "float_as_string")]
    pub price_usd_hardcoded: f64,
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub main_pool: Option<PoolId>,
    #[serde(flatten)]
    pub metadata: TokenPartialMetadata,
    #[serde(with = "dec_format")]
    pub total_supply: FtBalance,
    #[serde(with = "dec_format")]
    pub circulating_supply: FtBalance,
    pub reputation: TokenScore,
    pub volume_usd_24h: f64,
    pub liquidity_usd: f64,
}

impl TokenInfo {
    /// The Intear API token fields to ask for, `account_id` always comes along
    pub const FIELDS: [&str; 11] = [
        "price_usd_raw",
        "price_usd_hardcoded",
        "main_pool",
        "name",
        "symbol",
        "decimals",
        "total_supply",
        "circulating_supply",
        "reputation",
        "volume_usd_24h",
        "liquidity_usd",
    ];
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TokenScore {
    Spam,
    Unknown,
    NotFake,
    Reputable,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TokenPartialMetadata {
    pub name: String,
    pub symbol: String,
    pub decimals: TokenDecimals,
}

impl XeonState {
    pub async fn new(db: Database) -> Self {
        let prices = Arc::new(RwLock::new(HashMap::new()));
        tokio::spawn(follow_tokens(Arc::clone(&prices)));
        Self {
            bots: DashMap::new(),
            bot_modules: RwLock::new(Vec::new()),
            indexer_event_handlers: RwLock::new(Vec::new()),
            db,
            prices,
            resource_providers: RwLock::new(HashMap::new()),
        }
    }

    pub async fn add_bot(&self, bot: BotData) -> Result<(), anyhow::Error> {
        let user_id = bot.id();
        self.bots.insert(user_id, bot);
        Ok(())
    }

    pub fn bot<'a>(&'a self, user_id: &UserId) -> Option<Ref<'a, UserId, BotData>> {
        self.bots.get(user_id)
    }

    pub fn bots<'a>(&'a self) -> Vec<RefMulti<'a, UserId, BotData>> {
        self.bots.iter().collect()
    }

    pub async fn add_bot_module<M: XeonBotModule>(&self, module: impl Into<Arc<M>>) {
        self.bot_modules.write().await.push(module.into());
    }

    pub async fn bot_modules<'a>(&'a self) -> RwLockReadGuard<'a, Vec<Arc<dyn XeonBotModule>>> {
        self.bot_modules.read().await
    }

    pub async fn indexer_event_handlers<'a>(
        &'a self,
    ) -> RwLockReadGuard<'a, Vec<Arc<dyn IndexerEventHandler>>> {
        self.indexer_event_handlers.read().await
    }

    pub async fn add_indexer_event_handler<H: IndexerEventHandler>(
        &self,
        handler: impl Into<Arc<H>>,
    ) {
        self.indexer_event_handlers
            .write()
            .await
            .push(handler.into());
    }

    pub fn db(&self) -> Database {
        self.db.clone()
    }

    pub async fn get_price(&self, account_id: &AccountId) -> f64 {
        self.get_price_if_known(account_id)
            .await
            .unwrap_or_default()
    }

    pub async fn get_price_if_known(&self, account_id: &AccountId) -> Option<f64> {
        self.prices
            .read()
            .await
            .get(account_id)
            .map(|info| info.price_usd_hardcoded)
    }

    pub async fn get_price_raw(&self, account_id: &AccountId) -> f64 {
        self.get_price_raw_if_known(account_id)
            .await
            .unwrap_or_default()
    }

    pub async fn get_price_raw_if_known(&self, account_id: &AccountId) -> Option<f64> {
        self.prices
            .read()
            .await
            .get(account_id)
            .map(|info| info.price_usd_hardcoded / 10f64.powi(info.metadata.decimals.get() as i32))
    }

    pub async fn get_token_info(&self, account_id: &AccountId) -> Option<TokenInfo> {
        self.prices.read().await.get(account_id).cloned()
    }

    pub async fn get_token_list(&self) -> Vec<TokenInfo> {
        self.prices.read().await.values().cloned().collect()
    }

    pub async fn get_spamlist(&self) -> HashSet<AccountId> {
        self.prices
            .read()
            .await
            .values()
            .filter(|info| info.reputation == TokenScore::Spam)
            .map(|info| info.account_id.clone())
            .collect()
    }

    pub async fn provide_resource<R: Resource>(
        &self,
        provider: impl Fn(
            R::Key,
        )
            -> Pin<Box<dyn Future<Output = Option<Box<R>>> + Send + Sync + 'static>>
        + Send
        + Sync
        + 'static + 'static,
    ) {
        self.resource_providers.write().await.insert(
            TypeId::of::<R>(),
            Box::new(move |key| {
                Box::pin(
                    provider(*key.downcast::<R::Key>().unwrap())
                        .map(|s| s.map(|s| s as Box<dyn Any>)),
                )
            }),
        );
    }

    pub async fn get_resource<R: Resource>(&self, key: R::Key) -> Option<R> {
        let mut result = None;
        if let Some(provider) = self.resource_providers.read().await.get(&TypeId::of::<R>())
            && let Some(resource) = provider(Box::new(key) as Box<dyn Any>).await
        {
            result = Some(*resource.downcast::<R>().unwrap());
        }
        result
    }
}

/// Keeps `prices` up to date with every token, from a `tokens.subscribe` of the Intear API
async fn follow_tokens(prices: Arc<RwLock<HashMap<AccountId, TokenInfo>>>) {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ServerMessage {
        Hello {
            #[allow(dead_code)]
            hello: IgnoredAny,
        },
        Idle {
            #[allow(dead_code)]
            idle: IgnoredAny,
        },
        Error {
            error: ApiError,
        },
        SubscriptionEnded {
            end: ApiError,
        },
        Subscribed {
            result: SubscriptionResult,
        },
        Push(TokenChanges),
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SubscriptionResult {
        /// Every token, as a fresh subscription, or when the server couldn't resume
        Snapshot {
            height: BlockHeight,
            #[serde(flatten)]
            tokens: Table,
        },
        Resumed(TokenChanges),
    }

    #[derive(Deserialize)]
    struct TokenChanges {
        height: BlockHeight,
        /// The fields that changed, every field for a token that wasn't there before
        #[serde(default)]
        set: HashMap<AccountId, serde_json::Map<String, serde_json::Value>>,
        #[serde(default)]
        left: Vec<AccountId>,
    }

    // The server sends `idle` after 15 seconds with nothing else, so a longer silence means that
    // the connection is dead
    const SILENCE_TIMEOUT: Duration = Duration::from_secs(45);
    const RECONNECT_DELAY: Duration = Duration::from_secs(5);

    let near: AccountId = "near".parse().unwrap();
    let wrap_near: AccountId = WRAP_NEAR.parse().unwrap();
    // What the server sent of each token, to apply the changed fields of a push to
    let mut fields: HashMap<AccountId, serde_json::Map<String, serde_json::Value>> = HashMap::new();
    let mut last_height: Option<BlockHeight> = None;
    loop {
        let mut stream = match tokio_tungstenite::connect_async(INTEAR_API_WEBSOCKET_URL).await {
            Ok((stream, _)) => stream,
            Err(err) => {
                log::warn!("Failed to connect to Intear API: {err}");
                tokio::time::sleep(RECONNECT_DELAY).await;
                continue;
            }
        };
        loop {
            let message = match tokio::time::timeout(SILENCE_TIMEOUT, stream.next()).await {
                Ok(Some(Ok(message))) => message,
                Ok(Some(Err(err))) => {
                    log::warn!("Intear API connection failed: {err}");
                    break;
                }
                Ok(None) => {
                    log::warn!("Intear API connection closed");
                    break;
                }
                Err(_) => {
                    log::warn!("Intear API sent nothing for {SILENCE_TIMEOUT:?}");
                    break;
                }
            };
            let text = match message {
                WebSocketMessage::Text(text) => text,
                WebSocketMessage::Close(frame) => {
                    log::warn!("Intear API is closing the connection: {frame:?}");
                    continue;
                }
                // Pings are answered by tungstenite, and the server doesn't send binary messages
                WebSocketMessage::Ping(_)
                | WebSocketMessage::Pong(_)
                | WebSocketMessage::Binary(_) => continue,
                WebSocketMessage::Frame(_) => unreachable!(),
            };
            let changes =
                match serde_json::from_str(&text).expect("Failed to parse Intear API message") {
                    ServerMessage::Hello { .. } => {
                        let mut params = serde_json::json!({
                            "fields": TokenInfo::FIELDS,
                            // Only used as filters, while they change with every swap and NEAR price
                            "min_change": { "volume_usd_24h": "1%", "liquidity_usd": "1%" },
                        });
                        if let Some(height) = last_height {
                            params["resume_from"] = height.into();
                        }
                        let request = serde_json::json!({
                            "id": 1,
                            "method": "tokens.subscribe",
                            "params": params,
                        });
                        if let Err(err) = stream
                            .send(WebSocketMessage::Text(request.to_string()))
                            .await
                        {
                            log::warn!("Failed to subscribe to Intear API tokens: {err}");
                            break;
                        }
                        continue;
                    }
                    ServerMessage::Idle { .. } => continue,
                    ServerMessage::Error { error } => panic!(
                        "Intear API refused token subscription: {}: {}",
                        error.code, error.message
                    ),
                    ServerMessage::SubscriptionEnded { end } => {
                        log::warn!(
                            "Intear API ended token subscription: {}: {}",
                            end.code,
                            end.message
                        );
                        break;
                    }
                    ServerMessage::Subscribed {
                        result: SubscriptionResult::Snapshot { height, tokens },
                    } => {
                        fields = tokens
                            .into_objects::<serde_json::Map<String, serde_json::Value>>()
                            .expect("Failed to parse Intear API tokens")
                            .into_iter()
                            .map(|token| {
                                let account_id = token["account_id"]
                                    .as_str()
                                    .and_then(|account_id| account_id.parse().ok())
                                    .expect("Intear API sent a token without an account_id");
                                (account_id, token)
                            })
                            .collect();
                        let mut new_prices = fields
                            .iter()
                            .filter_map(|(account_id, token)| {
                                Some((account_id.clone(), parse_token_info(token)?))
                            })
                            .collect::<HashMap<_, _>>();
                        let wrap_near_info = new_prices[&wrap_near].clone();
                        new_prices.insert(near.clone(), wrap_near_info);
                        *prices.write().await = new_prices;
                        last_height = Some(height);
                        continue;
                    }
                    ServerMessage::Subscribed {
                        result: SubscriptionResult::Resumed(changes),
                    } => changes,
                    ServerMessage::Push(changes) => changes,
                };
            let mut prices = prices.write().await;
            for (account_id, changed_fields) in changes.set {
                let token = fields.entry(account_id.clone()).or_insert_with(|| {
                    serde_json::Map::from_iter([(
                        "account_id".to_string(),
                        account_id.to_string().into(),
                    )])
                });
                token.extend(changed_fields);
                let Some(info) = parse_token_info(token) else {
                    prices.remove(&account_id);
                    continue;
                };
                if account_id == wrap_near {
                    prices.insert(near.clone(), info.clone());
                }
                prices.insert(account_id, info);
            }
            for account_id in changes.left {
                fields.remove(&account_id);
                prices.remove(&account_id);
            }
            last_height = Some(changes.height);
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

/// `None` for a token that can't be used here, so that it doesn't affect the other ones
pub(crate) fn parse_token_info(
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Option<TokenInfo> {
    serde_json::from_value(serde_json::Value::Object(fields.clone()))
        .inspect_err(|err| log::error!("Failed to parse Intear API token {fields:?}: {err:?}"))
        .ok()
}

pub trait Resource: 'static {
    type Key: Any;
}

#[async_trait]
pub trait XeonBotModule: Send + Sync + 'static {
    fn name(&self) -> &'static str;

    fn tos(&self) -> Option<&'static str> {
        None
    }

    async fn start(&self) -> Result<(), anyhow::Error> {
        Ok(())
    }

    async fn handle_message(
        &self,
        bot: &BotData,
        user_id: Option<UserId>,
        chat_id: ChatId,
        command: MessageCommand,
        text: &str,
        message: &Message,
    ) -> Result<(), anyhow::Error>;

    #[allow(unused_variables)]
    async fn handle_edit_message(
        &self,
        bot: &BotData,
        user_id: Option<UserId>,
        chat_id: ChatId,
        text: &str,
        message: &Message,
    ) -> Result<(), anyhow::Error> {
        Ok(())
    }

    async fn handle_callback<'a>(
        &'a self,
        mut ctx: TgCallbackContext<'a>,
        query: &mut Option<MustAnswerCallbackQuery>,
    ) -> Result<(), anyhow::Error>;

    #[allow(unused_variables)]
    async fn handle_inline_callback<'a>(
        &'a self,
        bot: &BotData,
        user_id: UserId,
        inline_message_id: String,
        data: &str,
        query: &mut Option<MustAnswerCallbackQuery>,
    ) -> Result<(), anyhow::Error> {
        Ok(())
    }

    #[allow(unused_variables, clippy::too_many_arguments)]
    async fn handle_payment(
        &self,
        bot: &BotData,
        user_id: UserId,
        chat_id: ChatId,
        subscription_expiration_time: Option<DateTime<Utc>>,
        telegram_payment_charge_id: String,
        is_recurring: bool,
        is_first_recurring: bool,
        payment: PaymentReference,
    ) -> Result<(), anyhow::Error> {
        Ok(())
    }

    /// If true, implement `export_settings` and `import_settings` methods
    fn supports_migration(&self) -> bool;

    #[allow(unused_variables)]
    async fn export_settings(
        &self,
        bot_id: UserId,
        chat_id: NotificationDestination,
    ) -> Result<serde_json::Value, anyhow::Error> {
        unimplemented!("supports_migration is true, but export_settings is not implemented")
    }

    #[allow(unused_variables)]
    async fn import_settings(
        &self,
        bot_id: UserId,
        chat_id: NotificationDestination,
        settings: serde_json::Value,
    ) -> Result<(), anyhow::Error> {
        unimplemented!("supports_migration is true, but import_settings is not implemented")
    }

    /// If true, implement `pause` and `resume` methods
    fn supports_pause(&self) -> bool;

    #[allow(unused_variables)]
    async fn pause(
        &self,
        bot_id: UserId,
        chat_id: NotificationDestination,
    ) -> Result<(), anyhow::Error> {
        unimplemented!("supports_pause is true, but pause is not implemented")
    }

    #[allow(unused_variables)]
    async fn resume(
        &self,
        bot_id: UserId,
        chat_id: NotificationDestination,
    ) -> Result<(), anyhow::Error> {
        unimplemented!("supports_pause is true, but resume is not implemented")
    }

    #[allow(unused_variables)]
    async fn handle_inline_query(
        &self,
        bot: &BotData,
        inline_query: &InlineQuery,
    ) -> Vec<InlineQueryResult> {
        Vec::new()
    }
}
