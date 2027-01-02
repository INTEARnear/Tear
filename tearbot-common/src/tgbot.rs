use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use std::{
    collections::{BTreeSet, HashMap},
    sync::atomic::AtomicUsize,
};

use bson::Bson;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use near_gas::NearGas;
use near_kit::protocol::Action;
use near_kit::standards::FungibleToken;
use near_primitives::hash::CryptoHash;
use near_primitives::types::AccountId;
use near_token::NearToken;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use teloxide::payloads::SendMessageSetters;
use teloxide::payloads::SendPhotoSetters;
use teloxide::payloads::{AnswerInlineQuerySetters, SendAudioSetters};
use teloxide::payloads::{EditMessageTextSetters, SendDocumentSetters};
use teloxide::prelude::CallbackQuery;
use teloxide::prelude::Dispatcher;
use teloxide::prelude::Message;
use teloxide::prelude::Requester;
use teloxide::prelude::Update;
use teloxide::prelude::UserId;
use teloxide::prelude::{LoggingErrorHandler, dptree};
use teloxide::types::{
    CallbackQueryId, FileId, InlineKeyboardMarkup, InlineQuery, InputFile, LinkPreviewOptions,
    MaybeInaccessibleMessage, MessageId, ParseMode, ReplyMarkup, ThreadId,
};
use teloxide::update_listeners::webhooks;
use teloxide::utils::markdown;
use teloxide::{ApiError, Bot, RequestError};
use teloxide::{adaptors::CacheMe, payloads::SendVideoSetters};
use teloxide::{adaptors::throttle::Throttle, prelude::ChatId};
use teloxide::{dispatching::UpdateFilterExt, types::ReplyParameters};
use teloxide::{payloads::SendAnimationSetters, prelude::PreCheckoutQuery};
use tokio::sync::RwLock;
use tracing::{Instrument, warn};

use crate::bot_commands::{
    ConnectedAccounts, ConnectedNearAccount, MessageCommand, PaymentReference, TgCommand,
    WRAP_SHARE_QUERY, WRAP_SHARE_WITHOUT_AMOUNTS_QUERY,
};
use crate::near_utils::FtBalance;
use crate::utils::chat::ChatPermissionLevel;
use crate::utils::markdownv2;
use crate::utils::response_time::{self, Kind, message_step, variant_name};
use crate::utils::rpc::view_cached_30s;
use crate::utils::store::PersistentCachedStore;
use crate::utils::tokens::{StringifiedBalance, WRAP_NEAR, format_tokens};
use crate::utils::{UserInChat, format_duration, signing_client};
use crate::xeon::{XeonState, module_span};

macro_rules! attach_thread_id {
    ($request: expr, $chat_id: expr) => {{
        let mut request = $request;
        if let Some(thread_id) = $chat_id.thread_id() {
            request = request.message_thread_id(thread_id);
        }
        request
    }};
}

pub type TgBot = CacheMe<Throttle<Bot>>;

/// Use this as callback data if you're 100% sure that the callback data will never be used.
pub const DONT_CARE: &str = "dontcare";
pub const BASE_REFERRAL_SHARE: f64 = 0.25;
pub const TEAR_STAKING_CONTRACT_ID: &str = "stakeyourtears.intear.near";
pub const TEAR_STAKE_REFERRAL_SHARES: [(FtBalance, f64); 6] = [
    (1_000_000, 0.99),
    (500_000, 0.9),
    (150_000, 0.8),
    (50_000, 0.6),
    (15_000, 0.5),
    (5_000, 0.4),
];
pub const STARS_PER_USD: u32 = 75;
pub const NOTIFICATION_LIMIT_5M: usize = 20;
pub const NOTIFICATION_LIMIT_1H: usize = 150;
pub const NOTIFICATION_LIMIT_1D: usize = 1000;

pub fn stars_to_usd(stars: u32) -> f64 {
    stars as f64 / STARS_PER_USD as f64
}

pub fn usd_to_stars(usd: f64) -> u32 {
    (usd * STARS_PER_USD as f64).round() as u32
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
struct MessageToDeleteKey {
    chat_id: ChatId,
    message_id: MessageId,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageToDelete {
    pub chat_id: ChatId,
    pub message_id: MessageId,
    pub datetime: DateTime<Utc>,
}

impl PartialOrd for MessageToDelete {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MessageToDelete {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match self.datetime.cmp(&other.datetime) {
            std::cmp::Ordering::Equal => self
                .chat_id
                .cmp(&other.chat_id)
                .then_with(|| self.message_id.0.cmp(&other.message_id.0)),
            other => other,
        }
    }
}

pub struct BotData {
    bot: TgBot,
    bot_type: BotType,
    bot_id: UserId,
    xeon: Arc<XeonState>,
    photo_file_id_cache: PersistentCachedStore<String, FileId>,
    animation_file_id_cache: PersistentCachedStore<String, FileId>,
    audio_file_id_cache: PersistentCachedStore<String, FileId>,
    callback_data_cache: PersistentCachedStore<String, String>,
    /// Not `MessageCommand`, since a saved command can be from a module that doesn't exist anymore
    message_commands: PersistentCachedStore<UserInChat, Bson>,
    messages_sent_in_5m: Arc<DashMap<ChatId, AtomicUsize>>,
    messages_sent_in_1h: Arc<DashMap<ChatId, AtomicUsize>>,
    messages_sent_in_1d: Arc<DashMap<ChatId, AtomicUsize>>,
    last_message_limit_notification: DashMap<ChatId, Instant>,
    chat_permission_levels: PersistentCachedStore<ChatId, ChatPermissionLevel>,
    referred_by: PersistentCachedStore<UserId, UserId>,
    referral_balance: PersistentCachedStore<UserId, HashMap<AccountId, StringifiedBalance>>,
    message_autodeletion_scheduled: PersistentCachedStore<MessageToDeleteKey, DateTime<Utc>>,
    message_autodeletion_queue: RwLock<BTreeSet<MessageToDelete>>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum BotType {
    Main,
    // Custom,
}

impl BotData {
    pub async fn new(
        bot: TgBot,
        bot_type: BotType,
        xeon: Arc<XeonState>,
    ) -> Result<Self, anyhow::Error> {
        let bot_id = bot.get_me().await?.id;
        let db = xeon.db();

        let messages_sent_in_5m = Arc::new(DashMap::new());
        let messages_sent_in_1h = Arc::new(DashMap::new());
        let messages_sent_in_1d = Arc::new(DashMap::new());

        let messages_sent_in_5m_clone = Arc::clone(&messages_sent_in_5m);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5 * 60));
            loop {
                interval.tick().await;
                messages_sent_in_5m_clone.clear();
            }
        });
        let messages_sent_in_1h_clone = Arc::clone(&messages_sent_in_1h);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
            loop {
                interval.tick().await;
                messages_sent_in_1h_clone.clear();
            }
        });
        let messages_sent_in_1d_clone = Arc::clone(&messages_sent_in_1d);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(24 * 60 * 60));
            loop {
                interval.tick().await;
                messages_sent_in_1d_clone.clear();
            }
        });

        let message_autodeletion_scheduled: PersistentCachedStore<
            MessageToDeleteKey,
            DateTime<Utc>,
        > = PersistentCachedStore::new(
            db.clone(),
            &format!("bot{bot_id}_message_autodeletion_scheduled"),
        )
        .await?;
        let mut message_autodeletion_queue = BTreeSet::new();
        for val in message_autodeletion_scheduled.values().await? {
            let key = *val.key();
            let datetime = *val.value();
            message_autodeletion_queue.insert(MessageToDelete {
                chat_id: key.chat_id,
                message_id: key.message_id,
                datetime,
            });
        }

        let xeon_clone = Arc::clone(&xeon);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Some(bot) = xeon_clone.bot(&bot_id) {
                    for MessageToDelete {
                        chat_id,
                        message_id,
                        datetime: _,
                    } in bot.get_pending_autodelete_messages().await
                    {
                        if let Err(err) = bot.bot().delete_message(chat_id, message_id).await {
                            tracing::warn!(
                                "Failed to delete message {message_id} in {chat_id}: {err:?}"
                            );
                        }
                    }
                }
            }
        });

        Ok(Self {
            bot,
            bot_type,
            bot_id,
            xeon,
            photo_file_id_cache: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_photo_file_id_cache"),
            )
            .await?,
            animation_file_id_cache: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_animation_file_id_cache"),
            )
            .await?,
            audio_file_id_cache: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_audio_file_id_cache"),
            )
            .await?,
            callback_data_cache: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_callback_data_cache"),
            )
            .await?,
            message_commands: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_message_commands_dm"),
            )
            .await?,
            messages_sent_in_5m,
            messages_sent_in_1h,
            messages_sent_in_1d,
            last_message_limit_notification: DashMap::new(),
            chat_permission_levels: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_chat_permission_levels"),
            )
            .await?,
            referred_by: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_referred_by"),
            )
            .await
            .expect("Failed to create referred_by store"),
            referral_balance: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_referral_balance"),
            )
            .await
            .expect("Failed to create referral_balance store"),
            message_autodeletion_scheduled,
            message_autodeletion_queue: RwLock::new(message_autodeletion_queue),
        })
    }

    pub fn bot_type(&self) -> BotType {
        self.bot_type
    }

    pub async fn schedule_message_autodeletion(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        datetime: DateTime<Utc>,
    ) -> Result<(), anyhow::Error> {
        let message = MessageToDelete {
            chat_id,
            message_id,
            datetime,
        };
        self.message_autodeletion_queue
            .write()
            .await
            .insert(message);
        self.message_autodeletion_scheduled
            .insert_or_update(
                MessageToDeleteKey {
                    chat_id,
                    message_id,
                },
                datetime,
            )
            .await?;
        Ok(())
    }

    async fn get_pending_autodelete_messages(&self) -> Vec<MessageToDelete> {
        let now = Utc::now();
        let mut to_delete = Vec::new();
        {
            let mut queue = self.message_autodeletion_queue.write().await;
            // Get all entries with datetime <= now
            let entries_to_remove: Vec<_> = queue
                .iter()
                .take_while(|entry| entry.datetime <= now)
                .copied()
                .collect();
            for entry in &entries_to_remove {
                to_delete.push(*entry);
                queue.remove(entry);
            }
        }
        let keys_to_delete: Vec<_> = to_delete
            .iter()
            .map(|msg| MessageToDeleteKey {
                chat_id: msg.chat_id,
                message_id: msg.message_id,
            })
            .collect();
        if let Err(err) = self
            .message_autodeletion_scheduled
            .delete_many(keys_to_delete)
            .await
        {
            tracing::error!("Failed to delete autodelete messages: {err}");
        }
        to_delete
    }

    pub async fn set_referrer(
        &self,
        user_id: UserId,
        referrer: UserId,
    ) -> Result<bool, anyhow::Error> {
        if user_id == referrer {
            return Ok(false);
        }
        self.referred_by
            .insert_if_not_exists(user_id, referrer)
            .await
    }

    pub async fn get_referrer(&self, user_id: UserId) -> Option<UserId> {
        self.referred_by
            .get(&user_id)
            .await
            // Used to be possible
            .filter(|referrer| *referrer != user_id)
    }

    pub async fn user_spent(&self, user_id: UserId, token_id: AccountId, amount: FtBalance) {
        self.give_referrer_share(user_id, token_id, amount).await;
    }

    pub async fn get_referral_share(&self, user_id: UserId) -> f64 {
        // Meme.cooking (Mario)
        let base_share = if user_id == UserId(28757995) {
            0.5
        } else {
            BASE_REFERRAL_SHARE
        };
        let staked_tear = self.get_staked_tear(user_id).await / 10u128.pow(24);
        TEAR_STAKE_REFERRAL_SHARES
            .into_iter()
            .find(|(min_tear, _)| staked_tear >= *min_tear)
            .map_or(base_share, |(_, share)| share.max(base_share))
    }

    async fn get_staked_tear(&self, user_id: UserId) -> FtBalance {
        #[derive(Deserialize)]
        struct StakingAccount {
            locked: StringifiedBalance,
        }

        let Some(ConnectedNearAccount(account_id)) = self
            .xeon
            .get_resource::<ConnectedAccounts>(user_id)
            .await
            .and_then(|accounts| accounts.near)
        else {
            return 0;
        };
        match view_cached_30s::<_, Option<StakingAccount>>(
            TEAR_STAKING_CONTRACT_ID,
            "get_account",
            serde_json::json!({ "account_id": account_id }),
        )
        .await
        {
            Ok(account) => account.map_or(0, |account| account.locked.0),
            Err(err) => {
                tracing::error!(
                    "Failed to get TEAR staked by {account_id}, using the base referral share: {err:?}"
                );
                0
            }
        }
    }

    pub async fn give_referrer_share(
        &self,
        referral_id: UserId,
        token_id: AccountId,
        amount: FtBalance,
    ) {
        if let Some(referrer_id) = self.get_referrer(referral_id).await {
            self.give_to(
                referrer_id,
                token_id,
                (amount as f64 * self.get_referral_share(referrer_id).await) as FtBalance,
            )
            .await;
        }
    }

    pub async fn give_to(&self, referrer_id: UserId, token_id: AccountId, amount: FtBalance) {
        let mut referal_balance = self
            .referral_balance
            .get(&referrer_id)
            .await
            .unwrap_or_default();
        referal_balance
            .entry(token_id)
            .and_modify(|balance| balance.0 += amount)
            .or_insert(StringifiedBalance(amount));
        self.referral_balance
            .insert_or_update(referrer_id, referal_balance)
            .await
            .expect("Failed to update referrer balance");
    }

    pub async fn get_referral_balance(&self, user_id: UserId) -> HashMap<AccountId, FtBalance> {
        self.referral_balance
            .get(&user_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, v.0))
            .collect()
    }

    pub async fn take_referral_balance(&self, user_id: UserId) -> HashMap<AccountId, FtBalance> {
        self.referral_balance
            .remove(&user_id)
            .await
            .unwrap_or_default()
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, v.0))
            .collect()
    }

    pub async fn withdraw_referral_balance(
        &self,
        user_id: UserId,
        account_id: &AccountId,
    ) -> Result<(), anyhow::Error> {
        let referral_balance = self
            .referral_balance
            .remove(&user_id)
            .await
            .unwrap_or_default()
            .unwrap_or_default();
        tracing::info!("Paying referral rewards: {referral_balance:?}");
        if referral_balance.is_empty() {
            return Err(anyhow::anyhow!("No referral rewards to pay"));
        }
        let referral_account = signing_client(
            &std::env::var("REFERRAL_ACCOUNT_ID")
                .expect("REFERRAL_ACCOUNT_ID not set")
                .parse()
                .expect("Invalid REFERRAL_ACCOUNT_ID"),
            &std::env::var("REFERRAL_PRIVATE_KEY")
                .expect("REFERRAL_PRIVATE_KEY not set")
                .parse()
                .expect("Invalid REFERRAL_PRIVATE_KEY"),
        );
        for (token_id, amount) in referral_balance {
            let formatted_amount = format_tokens(amount.0, &token_id, None).await;
            let tx = if token_id == WRAP_NEAR || token_id == "near" {
                referral_account
                    .transaction(account_id)
                    .add_action(Action::transfer(NearToken::from_yoctonear(amount.0)))
                    .await
            } else {
                referral_account
                    .contract::<FungibleToken>(&token_id)
                    .transfer(account_id, amount.0, None)
                    .gas(NearGas::from_tgas(300))
                    .await
            }
            .inspect_err(|err| {
                tracing::error!(
                    "Failed to pay referral rewards of {formatted_amount} to {account_id}: {err:?}"
                )
            })?;
            match tx.result() {
                Ok(_) => tracing::info!(
                    tx = %tx.transaction_hash(),
                    "Paid referral rewards of {formatted_amount} to {account_id}"
                ),
                Err(err) => tracing::error!(
                    tx = %tx.transaction_hash(),
                    "Failed to pay referral rewards of {formatted_amount} to {account_id}: {err}"
                ),
            }
        }
        Ok(())
    }

    pub async fn get_referrals(&self, user_id: UserId) -> Vec<UserId> {
        if let Ok(data) = self.referred_by.values().await {
            data.filter_map(|entry| {
                if *entry.value() == user_id && *entry.key() != user_id {
                    Some(*entry.key())
                } else {
                    None
                }
            })
            .collect()
        } else {
            Default::default()
        }
    }

    pub async fn start_polling(&self) -> Result<(), anyhow::Error> {
        let bot = self.bot.clone();
        let (msg_sender, mut msg_receiver) = tokio::sync::mpsc::channel(1000);
        let (edited_msg_sender, mut edited_msg_receiver) = tokio::sync::mpsc::channel(1000);
        let (callback_query_sender, mut callback_query_receiver) = tokio::sync::mpsc::channel(1000);
        let (inline_query_sender, mut inline_query_receiver) = tokio::sync::mpsc::channel(1000);

        let bot_clone = self.bot.clone();
        tokio::spawn(async move {
            let handler = dptree::entry()
                .branch(
                    Update::filter_message().endpoint(move |update: Update, msg: Message| {
                        let msg_sender = msg_sender.clone();
                        async move {
                            msg_sender.send((update.received_at, msg)).await.unwrap();
                            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
                        }
                    }),
                )
                .branch(
                    Update::filter_edited_message().endpoint(move |msg: Message| {
                        let edited_msg_sender = edited_msg_sender.clone();
                        async move {
                            edited_msg_sender.send(msg).await.unwrap();
                            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
                        }
                    }),
                )
                .branch(Update::filter_callback_query().endpoint(
                    move |update: Update, callback_query: CallbackQuery| {
                        let callback_query_sender = callback_query_sender.clone();
                        async move {
                            callback_query_sender
                                .send((update.received_at, callback_query))
                                .await
                                .unwrap();
                            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
                        }
                    },
                ))
                .branch(Update::filter_pre_checkout_query().endpoint(
                    move |pre_checkout_query: PreCheckoutQuery| {
                        let bot = bot_clone.clone();
                        async move {
                            tracing::info!(
                                user = pre_checkout_query.from.id.0,
                                request = %pre_checkout_query.id,
                                "Pre checkout query: {pre_checkout_query:?}"
                            );
                            bot.answer_pre_checkout_query(pre_checkout_query.id, true)
                                .await?;
                            Ok(())
                        }
                    },
                ))
                .branch(Update::filter_inline_query().endpoint(
                    move |update: Update, inline_query: InlineQuery| {
                        let inline_query_sender = inline_query_sender.clone();
                        async move {
                            inline_query_sender
                                .send((update.received_at, inline_query))
                                .await
                                .unwrap();
                            Ok(())
                        }
                    },
                ));
            if let Ok(address) = std::env::var("WEBHOOK_ADDRESS") {
                let listener = webhooks::axum(
                    bot.clone(),
                    webhooks::Options::new(
                        address.parse().unwrap(),
                        format!("http://{address}").parse().unwrap(),
                    ),
                )
                .await
                .expect("Couldn't setup webhook");
                let error_handler =
                    LoggingErrorHandler::with_custom_text("An error from the update listener");
                Dispatcher::builder(bot, handler)
                    .build()
                    .dispatch_with_listener(listener, error_handler)
                    .await;
            } else {
                Dispatcher::builder(bot, handler).build().dispatch().await;
            }
        });

        let me = self.id();
        let xeon = Arc::clone(&self.xeon);
        tokio::spawn(async move {
            while let Some((received_at, msg)) = msg_receiver.recv().await {
                let xeon = Arc::clone(&xeon);
                let span = message_span(&msg);
                let text = msg.text().or(msg.caption()).unwrap_or_default();
                let is_for_bot = msg.chat.is_private() || text.starts_with('/');
                let (kind, command) = if text.starts_with('/') {
                    (Kind::Command, command_name(text))
                } else if msg.chat.is_private() {
                    (Kind::Text, "Without a question".to_string())
                } else {
                    (Kind::GroupMessage, "Any".to_string())
                };
                let handle_message = async move {
                    let text = msg.text().or(msg.caption()).unwrap_or_default();
                    let mut paid_for = None;
                    if let Some(payment) = msg.successful_payment() {
                        tracing::info!("Received payment: {payment:?}");
                        let bot = xeon.bot(&me).unwrap();
                        match bot.parse_payment_payload(&payment.invoice_payload).await {
                            #[allow(unreachable_patterns)]
                            Ok(payload) => {
                                response_time::set_payment(&payload);
                                paid_for = Some((payment, payload));
                            }
                            Err(err) => {
                                tracing::error!(
                                    "Can't find what a payment of {} {} is for, charge {}: {err:#}",
                                    payment.total_amount,
                                    payment.currency,
                                    payment.telegram_payment_charge_id.0
                                );
                                return;
                            }
                        }
                    } else if is_for_bot {
                        tracing::info!("Message: {text}");
                    } else {
                        tracing::debug!("Message: {text}");
                    }
                    for module in xeon.bot_modules().await.iter() {
                        let bot = xeon.bot(&me).unwrap();
                        let result = if text.starts_with("/start") {
                            let data = if text.len() > "/start ".len() {
                                &text["/start ".len()..]
                            } else {
                                ""
                            }
                            .to_string();
                            module
                                .handle_message(
                                    &bot,
                                    msg.from.as_ref().map(|u| u.id),
                                    msg.chat.id,
                                    MessageCommand::Start(data),
                                    text,
                                    &msg,
                                )
                                .instrument(module_span(module.as_ref()))
                                .await
                        } else if let Some(ref from_id) =
                            msg.from.as_ref().map(|u| u.id.0).or_else(|| {
                                if msg.chat.id.is_user() {
                                    Some(msg.chat.id.0.try_into().unwrap())
                                } else {
                                    None
                                }
                            })
                        {
                            let from_id = UserId(*from_id);
                            if let Some((payment, payload)) = &paid_for {
                                module
                                    .handle_payment(
                                        &bot,
                                        from_id,
                                        msg.chat.id,
                                        payment.subscription_expiration_date,
                                        payment.telegram_payment_charge_id.0.clone(),
                                        payment.is_recurring,
                                        payment.is_first_recurring,
                                        payload.clone(),
                                    )
                                    .instrument(module_span(module.as_ref()))
                                    .await
                            } else if let Some(command) =
                                bot.get_message_command(&from_id, &msg.chat.id).await
                            {
                                response_time::set_reply_to(&command);
                                module
                                    .handle_message(
                                        &bot,
                                        Some(from_id),
                                        msg.chat.id,
                                        command,
                                        text,
                                        &msg,
                                    )
                                    .instrument(module_span(module.as_ref()))
                                    .await
                            } else {
                                module
                                    .handle_message(
                                        &bot,
                                        Some(from_id),
                                        msg.chat.id,
                                        MessageCommand::None,
                                        text,
                                        &msg,
                                    )
                                    .instrument(module_span(module.as_ref()))
                                    .await
                            }
                        } else {
                            Ok(())
                        };
                        if let Err(err) = result {
                            tracing::error!(
                                module = module.name(),
                                "Failed to handle message: {err:?}, text: {text}"
                            );
                        }
                    }
                };
                tokio::spawn(
                    response_time::measure(kind, command, received_at, HANDED_OVER, handle_message)
                        .instrument(span),
                );
            }
        });

        let xeon = Arc::clone(&self.xeon);
        tokio::spawn(async move {
            while let Some(msg) = edited_msg_receiver.recv().await {
                let xeon = Arc::clone(&xeon);
                let span = message_span(&msg);
                let handle_edited_message = async move {
                    let text = msg.text().or(msg.caption()).unwrap_or_default();
                    tracing::debug!("Edited message: {text}");
                    if let Some(ref from_id) = msg.from.as_ref().map(|u| u.id.0).or_else(|| {
                        if msg.chat.id.is_user() {
                            Some(msg.chat.id.0.try_into().unwrap())
                        } else {
                            None
                        }
                    }) {
                        let from_id = UserId(*from_id);
                        for module in xeon.bot_modules().await.iter() {
                            let bot = xeon.bot(&me).unwrap();
                            if let Err(err) = module
                                .handle_edit_message(&bot, Some(from_id), msg.chat.id, text, &msg)
                                .instrument(module_span(module.as_ref()))
                                .await
                            {
                                tracing::error!(
                                    module = module.name(),
                                    "Failed to handle edited message: {err:?}, text: {text}"
                                );
                            }
                        }
                    }
                };
                tokio::spawn(handle_edited_message.instrument(span));
            }
        });

        let xeon = Arc::clone(&self.xeon);
        tokio::spawn(async move {
            while let Some((received_at, callback_query)) = callback_query_receiver.recv().await {
                let xeon = Arc::clone(&xeon);
                let span = tracing::info_span!(
                    "button",
                    request = %callback_query.id,
                    user = callback_query.from.id.0,
                    username = callback_query.from.username,
                    chat = callback_query.message.as_ref().map(|m| m.chat().id.0),
                );
                let kind = match callback_query.inline_message_id {
                    Some(_) => Kind::InlineButton,
                    None => Kind::Button,
                };
                let handle_button = async move {
                    if let Some(data) = &callback_query.data
                        && data != DONT_CARE
                    {
                        let bot = xeon.bot(&me).unwrap();
                        let chat_id = callback_query.message.as_ref().map(|m| m.chat().id);
                        match bot
                            .parse_callback_data(data, callback_query.from.id, chat_id)
                            .await
                        {
                            // Cut, as a command can have a whole photo
                            Ok(command) => {
                                response_time::set_command(variant_name(&command));
                                tracing::info!("Pressed {:.1000}", format!("{command:?}"))
                            }
                            Err(err) => {
                                warn!("Rejected callback data {data}: {err:?}");
                                return;
                            }
                        }
                    }
                    match (
                        callback_query.data,
                        callback_query.message,
                        callback_query.inline_message_id,
                    ) {
                        (Some(data), Some(message), None) => {
                            for module in xeon.bot_modules().await.iter() {
                                let bot = xeon.bot(&me).unwrap();
                                let context = TgCallbackContext::new(
                                    bot.value(),
                                    callback_query.from.id,
                                    match &message {
                                        MaybeInaccessibleMessage::Regular(message) => match message
                                            .thread_id
                                        {
                                            Some(thread_id) => NotificationDestination::Topic {
                                                chat_id: message.chat.id,
                                                thread_id,
                                            },
                                            None => NotificationDestination::Chat(message.chat.id),
                                        },
                                        MaybeInaccessibleMessage::Inaccessible(message) => {
                                            NotificationDestination::Chat(message.chat.id)
                                        }
                                    },
                                    Some(message.id()),
                                    &data,
                                );
                                let mut query = Some(MustAnswerCallbackQuery {
                                    bot_id: me,
                                    callback_query: callback_query.id.clone(),
                                    callback_query_answered: false,
                                });
                                if let Err(err) = module
                                    .handle_callback(context, &mut query)
                                    .instrument(module_span(module.as_ref()))
                                    .await
                                {
                                    tracing::error!(
                                        module = module.name(),
                                        "Failed to handle callback data: {err:?}, data: {data}"
                                    );
                                }
                                if let Some(query) = query {
                                    query.answer_callback_query(&xeon).await;
                                }
                            }
                        }
                        (Some(data), None, Some(inline_message_id)) => {
                            for module in xeon.bot_modules().await.iter() {
                                let bot = xeon.bot(&me).unwrap();
                                let mut query = Some(MustAnswerCallbackQuery {
                                    bot_id: me,
                                    callback_query: callback_query.id.clone(),
                                    callback_query_answered: false,
                                });
                                if let Err(err) = module
                                    .handle_inline_callback(
                                        bot.value(),
                                        callback_query.from.id,
                                        inline_message_id.clone(),
                                        &data,
                                        &mut query,
                                    )
                                    .instrument(module_span(module.as_ref()))
                                    .await
                                {
                                    tracing::error!(
                                        module = module.name(),
                                        "Failed to handle inline callback data: {err:?}, data: {data}"
                                    );
                                }
                                if let Some(query) = query {
                                    query.answer_callback_query(&xeon).await;
                                }
                            }
                        }
                        _ => {}
                    }
                };
                tokio::spawn(
                    response_time::measure(
                        kind,
                        DONT_CARE,
                        received_at,
                        HANDED_OVER,
                        handle_button,
                    )
                    .instrument(span),
                );
            }
        });

        let xeon = Arc::clone(&self.xeon);
        tokio::spawn(async move {
            while let Some((received_at, inline_query)) = inline_query_receiver.recv().await {
                let xeon = Arc::clone(&xeon);
                let span = tracing::info_span!(
                    "inline_query",
                    request = %inline_query.id,
                    user = inline_query.from.id.0,
                    username = inline_query.from.username,
                );
                let command = inline_query_name(&inline_query.query);
                let handle_inline_query = async move {
                    tracing::info!("Inline query: {}", inline_query.query);
                    let bot = xeon.bot(&me).unwrap();
                    let mut results = Vec::new();
                    for module in xeon.bot_modules().await.iter() {
                        let bot = xeon.bot(&me).unwrap();
                        let module_results = module
                            .handle_inline_query(&bot, &inline_query)
                            .instrument(module_span(module.as_ref()))
                            .await;
                        results.extend(module_results);
                    }
                    if let Err(err) = bot
                        .bot()
                        .answer_inline_query(inline_query.id.clone(), results.clone())
                        .is_personal(true)
                        .cache_time(0)
                        .await
                    {
                        tracing::error!(
                            "Error answering inline query {inline_query:?}: {err:?}\n\nTried to answer: {results:?}"
                        );
                    }
                };
                tokio::spawn(
                    response_time::measure(
                        Kind::InlineQuery,
                        command,
                        received_at,
                        HANDED_OVER,
                        handle_inline_query,
                    )
                    .instrument(span),
                );
            }
        });
        Ok(())
    }

    pub fn bot(&self) -> &TgBot {
        &self.bot
    }

    pub async fn send_photo_by_url(
        &self,
        chat_id: NotificationDestination,
        url: Url,
        caption: String,
        reply_markup: InlineKeyboardMarkup,
    ) -> Result<(), anyhow::Error> {
        if let Some(file_id) = self.photo_file_id_cache.get(&url.to_string()).await {
            return self
                .send_photo_by_file_id(chat_id, file_id.clone(), caption, reply_markup)
                .await;
        }
        let input_file = if ["http", "https"].contains(&url.scheme()) {
            InputFile::url(url.clone())
        } else {
            self.send_text_message(chat_id, caption, reply_markup)
                .await?;
            return Ok(());
        };
        let message =
            attach_thread_id!(self.bot.send_photo(chat_id.chat_id(), input_file), chat_id)
                .caption(&caption)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
                .inspect(log_sent)
                .inspect_err(log_send_error(chat_id))?;
        if let Some(photo) = message.photo().and_then(|p| p.last()) {
            let file_id = photo.file.id.clone();
            self.photo_file_id_cache
                .insert_if_not_exists(url.to_string(), file_id)
                .await?;
        }
        Ok(())
    }

    pub async fn send_animation_by_url(
        &self,
        chat_id: NotificationDestination,
        url: Url,
        caption: String,
        reply_markup: InlineKeyboardMarkup,
    ) -> Result<(), anyhow::Error> {
        if let Some(file_id) = self.animation_file_id_cache.get(&url.to_string()).await {
            return self
                .send_animation_by_file_id(chat_id, file_id.clone(), caption, reply_markup)
                .await;
        }
        let input_file = if ["http", "https"].contains(&url.scheme()) {
            InputFile::url(url.clone())
        } else {
            self.send_text_message(chat_id, caption, reply_markup)
                .await?;
            return Ok(());
        };
        let result = attach_thread_id!(
            self.bot.send_animation(chat_id.chat_id(), input_file),
            chat_id
        )
        .caption(&caption)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(reply_markup.clone())
        .await;
        let message = match result {
            Ok(message) => {
                log_sent(&message);
                message
            }
            // Telegram only takes some file types by URL, and can't download from every server
            Err(RequestError::Api(err)) => {
                tracing::warn!("Failed to send animation {url} to {chat_id:?}: {err:?}");
                self.send_text_message(chat_id, caption, reply_markup)
                    .await?;
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        };
        if let Some(file_id) = message.animation().map(|a| a.file.id.clone()) {
            self.animation_file_id_cache
                .insert_if_not_exists(url.to_string(), file_id)
                .await?;
        }
        Ok(())
    }

    pub async fn send_audio_by_url(
        &self,
        chat_id: NotificationDestination,
        url: Url,
        caption: String,
        reply_markup: InlineKeyboardMarkup,
    ) -> Result<(), anyhow::Error> {
        if let Some(file_id) = self.audio_file_id_cache.get(&url.to_string()).await {
            return self
                .send_audio_by_file_id(chat_id, file_id.clone(), caption, reply_markup)
                .await;
        }
        let input_file = if ["http", "https"].contains(&url.scheme()) {
            InputFile::url(url.clone())
        } else {
            self.send_text_message(chat_id, caption, reply_markup)
                .await?;
            return Ok(());
        };
        let result = attach_thread_id!(self.bot.send_audio(chat_id.chat_id(), input_file), chat_id)
            .caption(&caption)
            .parse_mode(ParseMode::MarkdownV2)
            .reply_markup(reply_markup.clone())
            .await;
        let message = match result {
            Ok(message) => {
                log_sent(&message);
                message
            }
            // Telegram only takes some file types by URL, and can't download from every server
            Err(RequestError::Api(err)) => {
                tracing::warn!("Failed to send audio {url} to {chat_id:?}: {err:?}");
                self.send_text_message(chat_id, caption, reply_markup)
                    .await?;
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        };
        if let Some(file_id) = message.audio().map(|a| a.file.id.clone()) {
            self.audio_file_id_cache
                .insert_if_not_exists(url.to_string(), file_id)
                .await?;
        }
        Ok(())
    }

    pub async fn send_photo_by_file_id(
        &self,
        chat_id: NotificationDestination,
        file_id: FileId,
        caption: String,
        reply_markup: impl Into<ReplyMarkup>,
    ) -> Result<(), anyhow::Error> {
        attach_thread_id!(
            self.bot
                .send_photo(chat_id.chat_id(), InputFile::file_id(file_id)),
            chat_id
        )
        .caption(&caption)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(reply_markup)
        .await
        .inspect(log_sent)
        .inspect_err(log_send_error(chat_id))?;
        Ok(())
    }

    pub async fn send_animation_by_file_id(
        &self,
        chat_id: NotificationDestination,
        file_id: FileId,
        caption: String,
        reply_markup: impl Into<ReplyMarkup>,
    ) -> Result<(), anyhow::Error> {
        attach_thread_id!(
            self.bot
                .send_animation(chat_id.chat_id(), InputFile::file_id(file_id)),
            chat_id
        )
        .caption(&caption)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(reply_markup)
        .await
        .inspect(log_sent)
        .inspect_err(log_send_error(chat_id))?;
        Ok(())
    }

    pub async fn send_audio_by_file_id(
        &self,
        chat_id: NotificationDestination,
        file_id: FileId,
        caption: String,
        reply_markup: impl Into<ReplyMarkup>,
    ) -> Result<(), anyhow::Error> {
        attach_thread_id!(
            self.bot
                .send_audio(chat_id.chat_id(), InputFile::file_id(file_id)),
            chat_id
        )
        .caption(&caption)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(reply_markup)
        .await
        .inspect(log_sent)
        .inspect_err(log_send_error(chat_id))?;
        Ok(())
    }

    pub async fn send_text_document(
        &self,
        chat_id: NotificationDestination,
        content: String,
        caption: String,
        file_name: String,
        reply_markup: impl Into<ReplyMarkup>,
    ) -> Result<(), anyhow::Error> {
        attach_thread_id!(
            self.bot.send_document(
                chat_id.chat_id(),
                InputFile::memory(content).file_name(file_name)
            ),
            chat_id
        )
        .caption(&caption)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(reply_markup)
        .await
        .inspect(log_sent)
        .inspect_err(log_send_error(chat_id))?;
        Ok(())
    }

    pub async fn send_text_message(
        &self,
        chat_id: NotificationDestination,
        message: String,
        reply_markup: impl Into<ReplyMarkup>,
    ) -> Result<Message, anyhow::Error> {
        let request =
            attach_thread_id!(self.bot.send_message(chat_id.chat_id(), &message), chat_id)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .link_preview_options(LinkPreviewOptions {
                    is_disabled: true,
                    url: None,
                    prefer_small_media: false,
                    prefer_large_media: false,
                    show_above_text: false,
                });
        Ok(message_step(&message, request)
            .await
            .inspect(log_sent)
            .inspect_err(log_send_error(chat_id))?)
    }

    pub async fn send_text_message_without_reply_markup(
        &self,
        chat_id: ChatId,
        message: String,
    ) -> Result<(), anyhow::Error> {
        self.bot
            .send_message(chat_id, &message)
            .parse_mode(ParseMode::MarkdownV2)
            .link_preview_options(LinkPreviewOptions {
                is_disabled: true,
                url: None,
                prefer_small_media: false,
                prefer_large_media: false,
                show_above_text: false,
            })
            .await
            .inspect(log_sent)
            .inspect_err(log_send_error(chat_id))?;
        Ok(())
    }

    pub async fn create_hash_reference(&self, data: String) -> Result<String, anyhow::Error> {
        let hash = CryptoHash::hash_bytes(data.as_bytes());
        let b58 = format!("{hash}");
        self.callback_data_cache
            .insert_if_not_exists(hash.to_string(), data)
            .await?;
        Ok(b58)
    }

    pub async fn to_callback_data(
        &self,
        data: &TgCommand,
        presser: impl Into<ButtonPresser>,
    ) -> String {
        let data = serde_json::to_string(&(presser.into(), data)).unwrap();
        self.create_hash_reference(data)
            .await
            .expect("Error creating callback data")
    }

    pub async fn to_payment_payload(&self, data: &PaymentReference) -> String {
        let data = serde_json::to_string(data).unwrap();
        self.create_hash_reference(data)
            .await
            .expect("Error creating payment payload")
    }

    pub async fn get_hash_reference(&self, b58: &str) -> Option<String> {
        let hash: CryptoHash = b58.parse().ok()?;
        self.callback_data_cache.get(&hash.to_string()).await
    }

    /// `chat_id` is `None` for buttons of inline messages, Telegram doesn't say where those are.
    pub async fn parse_callback_data(
        &self,
        b58: &str,
        pressed_by: UserId,
        chat_id: Option<ChatId>,
    ) -> Result<TgCommand, anyhow::Error> {
        let data = self
            .get_hash_reference(b58)
            .await
            .ok_or_else(|| anyhow::anyhow!("Callback data cannot be restored"))?;
        let (presser, command) = serde_json::from_str::<(ButtonPresser, TgCommand)>(&data)?;
        let is_allowed = match presser {
            ButtonPresser::User(user_id) => {
                user_id == pressed_by && chat_id.is_none_or(|c| c.as_user() == Some(user_id))
            }
            ButtonPresser::UserIn(user_id, allowed_chat_id) => {
                user_id == pressed_by && chat_id == Some(allowed_chat_id)
            }
            ButtonPresser::AnyoneIn(allowed_chat_id) => chat_id == Some(allowed_chat_id),
        };
        anyhow::ensure!(
            is_allowed,
            "User {pressed_by} in {chat_id:?} pressed a button made for {presser:?}"
        );
        Ok(command)
    }

    pub async fn parse_payment_payload(
        &self,
        b58: &str,
    ) -> Result<PaymentReference, anyhow::Error> {
        let data = self
            .get_hash_reference(b58)
            .await
            .ok_or_else(|| anyhow::anyhow!("Payment callback cannot be restored"))?;
        Ok(serde_json::from_str(&data)?)
    }

    pub async fn get_message_command(
        &self,
        user_id: &UserId,
        in_chat_id: &ChatId,
    ) -> Option<MessageCommand> {
        let command = self
            .message_commands
            .get(&UserInChat {
                user_id: *user_id,
                chat_id: *in_chat_id,
            })
            .await?;
        match bson::from_bson(command) {
            Ok(command) => Some(command),
            Err(err) => {
                warn!("Removing message command of user {user_id} in {in_chat_id}: {err:?}");
                self.remove_message_command_in_chat(user_id, in_chat_id)
                    .await
                    .expect("Failed to remove from MongoDB");
                None
            }
        }
    }

    pub async fn set_message_command(
        &self,
        user_id: UserId,
        command: MessageCommand,
    ) -> Result<(), anyhow::Error> {
        self.message_commands
            .insert_or_update(
                UserInChat {
                    user_id,
                    chat_id: ChatId(user_id.0 as i64),
                },
                command.into(),
            )
            .await?;
        Ok(())
    }

    pub async fn set_message_command_in_chat(
        &self,
        user_id: UserId,
        chat_id: ChatId,
        command: MessageCommand,
    ) -> Result<(), anyhow::Error> {
        self.message_commands
            .insert_or_update(UserInChat { user_id, chat_id }, command.into())
            .await?;
        Ok(())
    }

    pub async fn remove_message_command(&self, user_id: &UserId) -> Result<(), anyhow::Error> {
        self.message_commands
            .remove(&UserInChat {
                user_id: *user_id,
                chat_id: ChatId(user_id.0 as i64),
            })
            .await?;
        Ok(())
    }

    pub async fn remove_message_command_in_chat(
        &self,
        user_id: &UserId,
        chat_id: &ChatId,
    ) -> Result<(), anyhow::Error> {
        self.message_commands
            .remove(&UserInChat {
                user_id: *user_id,
                chat_id: *chat_id,
            })
            .await?;
        Ok(())
    }

    async fn send_as_document(
        &self,
        chat_id: NotificationDestination,
        mut text: String,
        reply_markup: ReplyMarkup,
    ) -> Result<Message, anyhow::Error> {
        const CHARS: [char; 19] = [
            '\\', '_', '*', '[', ']', '(', ')', '~', '`', '>', '#', '+', '-', '=', '|', '{', '}',
            '.', '!',
        ];

        for c in CHARS {
            text = text.replace(&format!("\\{c}"), &c.to_string());
        }
        Ok(attach_thread_id!(
            self.bot.send_document(
                chat_id.chat_id(),
                InputFile::memory(text).file_name("message.txt"),
            ),
            chat_id
        )
        .caption("The response was too long, so it was sent as a file\\.")
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(reply_markup)
        .await
        .inspect(log_sent)
        .inspect_err(log_send_error(chat_id))?)
    }

    pub async fn send(
        &self,
        chat_id: impl Into<NotificationDestination>,
        text: impl Into<String>,
        reply_markup: impl Into<ReplyMarkup>,
        attachment: Attachment,
    ) -> Result<Message, anyhow::Error> {
        let text = text.into();
        let chat_id = chat_id.into();

        let result = match attachment {
            Attachment::None => {
                let reply_markup: ReplyMarkup = reply_markup.into();
                if !markdownv2::fits_in_message(&text) {
                    return self.send_as_document(chat_id, text, reply_markup).await;
                }
                let request = attach_thread_id!(
                    self.bot.send_message(chat_id.chat_id(), text.clone()),
                    chat_id
                )
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup.clone())
                .link_preview_options(LinkPreviewOptions {
                    is_disabled: true,
                    url: None,
                    prefer_small_media: false,
                    prefer_large_media: false,
                    show_above_text: false,
                });
                match message_step(&text, request).await {
                    Err(RequestError::Api(ApiError::Unknown(error_text)))
                        if error_text == ENTITIES_TOO_LONG =>
                    {
                        tracing::warn!("Message entities are too long, sending as a file");
                        return self.send_as_document(chat_id, text, reply_markup).await;
                    }
                    result => result,
                }
            }
            Attachment::PhotoUrl(url) => {
                attach_thread_id!(
                    self.bot.send_photo(chat_id.chat_id(), InputFile::url(url)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::PhotoFileId(file_id) => {
                attach_thread_id!(
                    self.bot
                        .send_photo(chat_id.chat_id(), InputFile::file_id(file_id)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::PhotoBytes(bytes) => {
                attach_thread_id!(
                    self.bot
                        .send_photo(chat_id.chat_id(), InputFile::memory(bytes)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::AnimationUrl(url) => {
                attach_thread_id!(
                    self.bot
                        .send_animation(chat_id.chat_id(), InputFile::url(url)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::AnimationFileId(file_id) => {
                attach_thread_id!(
                    self.bot
                        .send_animation(chat_id.chat_id(), InputFile::file_id(file_id)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::AudioUrl(url) => {
                attach_thread_id!(
                    self.bot.send_audio(chat_id.chat_id(), InputFile::url(url)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::AudioFileId(file_id) => {
                attach_thread_id!(
                    self.bot
                        .send_audio(chat_id.chat_id(), InputFile::file_id(file_id)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::VideoUrl(url) => {
                attach_thread_id!(
                    self.bot.send_video(chat_id.chat_id(), InputFile::url(url)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::VideoFileId(file_id) => {
                attach_thread_id!(
                    self.bot
                        .send_video(chat_id.chat_id(), InputFile::file_id(file_id)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::DocumentUrl(url, file_name) => {
                attach_thread_id!(
                    self.bot
                        .send_document(chat_id.chat_id(), InputFile::url(url).file_name(file_name)),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::DocumentText(content, file_name) => {
                attach_thread_id!(
                    self.bot.send_document(
                        chat_id.chat_id(),
                        InputFile::memory(content).file_name(file_name)
                    ),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
            Attachment::DocumentFileId(file_id, file_name) => {
                attach_thread_id!(
                    self.bot.send_document(
                        chat_id.chat_id(),
                        InputFile::file_id(file_id).file_name(file_name)
                    ),
                    chat_id
                )
                .caption(text)
                .parse_mode(ParseMode::MarkdownV2)
                .reply_markup(reply_markup)
                .await
            }
        };
        Ok(result
            .inspect(log_sent)
            .inspect_err(log_send_error(chat_id))?)
    }

    pub async fn reached_notification_limit(&self, chat_id: ChatId) -> bool {
        let windows = [
            (
                &self.messages_sent_in_5m,
                NOTIFICATION_LIMIT_5M,
                Duration::from_secs(5 * 60),
            ),
            (
                &self.messages_sent_in_1h,
                NOTIFICATION_LIMIT_1H,
                Duration::from_secs(60 * 60),
            ),
            (
                &self.messages_sent_in_1d,
                NOTIFICATION_LIMIT_1D,
                Duration::from_secs(24 * 60 * 60),
            ),
        ];
        // Blocked notifications must not be counted, otherwise hitting the 1h or 1d limit
        // keeps triggering 5m and 1h limit messages while nothing is being sent
        for (messages_sent, limit, duration) in windows {
            let messages = messages_sent
                .get(&chat_id)
                .map_or(0, |messages| messages.load(Ordering::Relaxed));
            if messages >= limit {
                self.send_message_limit_message(chat_id, limit, duration)
                    .await;
                return true;
            }
        }
        for (messages_sent, _, _) in windows {
            messages_sent
                .entry(chat_id)
                .or_default()
                .fetch_add(1, Ordering::Relaxed);
        }
        false
    }

    async fn send_message_limit_message(&self, chat_id: ChatId, limit: usize, duration: Duration) {
        if let Some(last_notification) = self.last_message_limit_notification.get(&chat_id)
            && last_notification.elapsed() < duration
        {
            return;
        }
        self.last_message_limit_notification
            .insert(chat_id, Instant::now());
        tracing::info!(
            chat = chat_id.0,
            "Reached the limit of {limit} notifications in {}, dropping the next ones",
            format_duration(duration)
        );
        let bot = self.bot.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await; // Make sure this is the last message after all notifications are sent
            if let Err(err) = bot
                .send_message(chat_id, format!(
                    "You have reached the notification limit of {limit} messages in {}\\.\nPlease fix your settings\\.",
                    markdown::escape(&format_duration(duration))
                ))
                .parse_mode(ParseMode::MarkdownV2)
                .link_preview_options(LinkPreviewOptions {
                    is_disabled: true,
                    url: None,
                    prefer_small_media: false,
                    prefer_large_media: false,
                    show_above_text: false,
                })
                .await {
                    warn!("Error sending message limit notification to {chat_id}: {err:?}");
                }
        });
    }

    pub async fn get_chat_permission_level(&self, chat_id: ChatId) -> ChatPermissionLevel {
        self.chat_permission_levels
            .get(&chat_id)
            .await
            .unwrap_or_default()
    }

    pub async fn set_chat_permission_level(
        &self,
        chat_id: ChatId,
        permission_level: ChatPermissionLevel,
    ) -> Result<(), anyhow::Error> {
        self.chat_permission_levels
            .insert_or_update(chat_id, permission_level)
            .await?;
        Ok(())
    }

    pub fn xeon(&self) -> &Arc<XeonState> {
        &self.xeon
    }

    pub fn id(&self) -> UserId {
        self.bot_id
    }
}

/// Who can press a button, and where. It's a part of what callback data is a hash of, so everyone
/// gets their own callback data for the same command.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub enum ButtonPresser {
    /// In the bot's DM or in an inline message
    User(UserId),
    UserIn(UserId, ChatId),
    AnyoneIn(ChatId),
}

impl From<UserId> for ButtonPresser {
    fn from(user_id: UserId) -> Self {
        Self::User(user_id)
    }
}

impl From<(UserId, ChatId)> for ButtonPresser {
    fn from((user_id, chat_id): (UserId, ChatId)) -> Self {
        if chat_id.is_user() {
            Self::User(user_id)
        } else {
            Self::UserIn(user_id, chat_id)
        }
    }
}

impl From<ChatId> for ButtonPresser {
    fn from(chat_id: ChatId) -> Self {
        match chat_id.as_user() {
            Some(user_id) => Self::User(user_id),
            None => Self::AnyoneIn(chat_id),
        }
    }
}

impl From<NotificationDestination> for ButtonPresser {
    fn from(destination: NotificationDestination) -> Self {
        destination.chat_id().into()
    }
}

pub struct TgCallbackContext<'a> {
    bot: &'a BotData,
    user_id: UserId,
    chat_id: NotificationDestination,
    last_message: Option<MessageId>,
    data: &'a str,
}

impl<'a> TgCallbackContext<'a> {
    pub fn new(
        bot: &'a BotData,
        user_id: UserId,
        chat_id: impl Into<NotificationDestination>,
        last_message: Option<MessageId>,
        data: &'a str,
    ) -> Self {
        Self {
            bot,
            user_id,
            chat_id: chat_id.into(),
            last_message,
            data,
        }
    }

    pub fn bot(&self) -> &BotData {
        self.bot
    }

    pub fn user_id(&self) -> UserId {
        self.user_id
    }

    pub fn chat_id(&self) -> NotificationDestination {
        self.chat_id
    }

    pub fn message_id(&self) -> Option<MessageId> {
        self.last_message
    }

    pub fn data(&self) -> &str {
        self.data
    }

    pub async fn parse_command(&self) -> Result<TgCommand, anyhow::Error> {
        if self.data == DONT_CARE {
            return Err(anyhow::anyhow!("Tried to parse DONT_CARE callback data"));
        }
        self.bot
            .parse_callback_data(self.data, self.user_id, Some(self.chat_id.chat_id()))
            .await
    }

    pub async fn to_callback_data(&self, data: &TgCommand) -> String {
        self.bot
            .to_callback_data(data, (self.user_id, self.chat_id.chat_id()))
            .await
    }

    pub async fn edit_or_send(
        &mut self,
        text: impl Into<String>,
        reply_markup: InlineKeyboardMarkup,
    ) -> Result<(), anyhow::Error> {
        let text = text.into();
        if !markdownv2::fits_in_message(&text) {
            // Will send as a .txt document
            let message = self.send(text, reply_markup, Attachment::None).await?;
            self.last_message = Some(message.id);
            return Ok(());
        }
        if let Some(message_id) = self.last_message {
            let request = self
                .bot
                .bot()
                .edit_message_text(self.chat_id.chat_id(), message_id, text.clone())
                .parse_mode(ParseMode::MarkdownV2)
                .link_preview_options(LinkPreviewOptions {
                    is_disabled: true,
                    url: None,
                    prefer_small_media: false,
                    prefer_large_media: false,
                    show_above_text: false,
                })
                .reply_markup(reply_markup.clone());
            match message_step(&text, request).await {
                Ok(_) => {}
                Err(RequestError::Api(ApiError::MessageNotModified)) => {}
                Err(RequestError::Api(ApiError::MessageToEditHasNoText)) => {
                    let message = self.send(text, reply_markup, Attachment::None).await?;
                    self.last_message = Some(message.id);
                }
                Err(RequestError::Api(ApiError::Unknown(error_text))) => {
                    if error_text == ENTITIES_TOO_LONG {
                        tracing::warn!("Message entities are too long, sending as a file");
                        let message = self
                            .bot
                            .send_as_document(self.chat_id, text, reply_markup.into())
                            .await?;
                        self.last_message = Some(message.id);
                    } else {
                        return Err(anyhow::anyhow!(
                            "Error editing message: Unknown error: {:?}",
                            error_text
                        ));
                    }
                }
                Err(err) => {
                    return Err(anyhow::anyhow!("Error editing message: {:?}", err));
                }
            }
        } else {
            let message = self.send(text, reply_markup, Attachment::None).await?;
            self.last_message = Some(message.id);
        }
        Ok(())
    }

    pub async fn send(
        &self,
        text: impl Into<String>,
        reply_markup: impl Into<ReplyMarkup>,
        attachment: Attachment,
    ) -> Result<Message, anyhow::Error> {
        self.bot
            .send(self.chat_id, text, reply_markup, attachment)
            .await
    }

    pub async fn send_and_set(
        &mut self,
        text: impl Into<String>,
        reply_markup: impl Into<ReplyMarkup>,
    ) -> Result<(), anyhow::Error> {
        let message = self.send(text, reply_markup, Attachment::None).await?;
        self.last_message = Some(message.id);
        Ok(())
    }

    pub async fn delete_last_message(&self) -> Result<(), anyhow::Error> {
        if let Some(message_id) = self.last_message {
            self.bot
                .bot()
                .delete_message(self.chat_id.chat_id(), message_id)
                .await?;
        }
        Ok(())
    }

    pub async fn reply(
        &self,
        text: impl Into<String>,
        reply_markup: impl Into<ReplyMarkup>,
    ) -> Result<Message, anyhow::Error> {
        let message = self
            .bot
            .bot()
            .send_message(self.chat_id.chat_id(), text.into())
            .reply_parameters(ReplyParameters {
                message_id: self
                    .message_id()
                    .ok_or_else(|| anyhow::anyhow!("No message to reply to"))?,
                allow_sending_without_reply: Some(true),
                ..Default::default()
            })
            .parse_mode(ParseMode::MarkdownV2)
            .reply_markup(reply_markup)
            .link_preview_options(LinkPreviewOptions {
                is_disabled: true,
                url: None,
                prefer_small_media: false,
                prefer_large_media: false,
                show_above_text: false,
            })
            .await
            .inspect(log_sent)
            .inspect_err(log_send_error(self.chat_id))?;
        Ok(message)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub enum Attachment {
    #[default]
    None,
    PhotoUrl(Url),
    PhotoFileId(FileId),
    PhotoBytes(Vec<u8>),
    AnimationUrl(Url),
    AnimationFileId(FileId),
    AudioUrl(Url),
    AudioFileId(FileId),
    VideoUrl(Url),
    VideoFileId(FileId),
    DocumentUrl(Url, String),
    DocumentText(String, String),
    DocumentFileId(FileId, String),
}

pub struct MustAnswerCallbackQuery {
    bot_id: UserId,
    callback_query: CallbackQueryId,
    callback_query_answered: bool,
}

impl MustAnswerCallbackQuery {
    pub async fn answer_callback_query(mut self, xeon: &XeonState) {
        let bot = xeon
            .bot(&self.bot_id)
            .expect("Bot not found while answering a callbakc query");
        if let Err(err) = bot
            .bot()
            .answer_callback_query(self.callback_query.clone())
            .await
        {
            warn!(
                "Error answering callback query {}: {:?}",
                self.callback_query, err
            );
        }
        self.callback_query_answered = true;
    }
}

impl Drop for MustAnswerCallbackQuery {
    fn drop(&mut self) {
        // If a handler panicked, a second panic here would abort the whole process
        if !self.callback_query_answered && !std::thread::panicking() {
            panic!("Callback query {} was not answered", self.callback_query);
        }
    }
}

/// Undocumented server limit on the total size of message entities, mostly link URLs
const ENTITIES_TOO_LONG: &str = "Bad Request: ENTITIES_TOO_LONG";

fn message_span(message: &Message) -> tracing::Span {
    tracing::info_span!(
        "message",
        request = format!("{}/{}", message.chat.id, message.id),
        user = message.from.as_ref().map(|user| user.id.0),
        username = message
            .from
            .as_ref()
            .and_then(|user| user.username.as_deref()),
        chat = message.chat.id.0,
    )
}

/// The first step of each update, until its handler starts
const HANDED_OVER: &str = "Receiving in teloxide";

/// "/buy" for "/buy@bettearbot 5", and "/start buy" for a link to buy a token
fn command_name(text: &str) -> String {
    const LINKS: &[&str] = &[
        "trade",
        "buy",
        "snipe",
        "acc",
        "holders",
        "drop",
        "wrap",
        "badge",
        "referrer",
        "connect-accounts",
        "meme-cooking-deposit",
        "setup",
        "buybot",
        "nftbuybot",
        "pricealerts",
        "newtokens",
        "lp",
        "aimod",
        "pricecommands",
    ];
    let mut words = text.split_whitespace();
    let command = words.next().unwrap_or_default();
    let command = command.split('@').next().unwrap_or_default().to_lowercase();
    let Some(link) = words.next().filter(|_| command == "/start") else {
        return command;
    };
    let link = match link.strip_prefix("ref-") {
        Some(referral) => match referral.split_once('-') {
            Some((_referrer, link)) => link,
            None => return "/start of a referral".to_string(),
        },
        None => link,
    };
    match LINKS.iter().find(|name| link.starts_with(**name)) {
        Some(name) => format!("/start {name}"),
        None => "/start with another link".to_string(),
    }
}

fn inline_query_name(query: &str) -> &'static str {
    if query == WRAP_SHARE_QUERY || query == WRAP_SHARE_WITHOUT_AMOUNTS_QUERY {
        return "2026 Wrapped";
    }
    let words = query.split_whitespace().collect::<Vec<_>>();
    match (words.first(), words.last()) {
        (None, _) => "Nothing typed",
        (Some(&("drop" | "teardrop" | "tip")), _) => "drop",
        (_, Some(&"swaps")) => "swaps",
        (_, Some(&"trades")) => "trades",
        (_, Some(&"tx")) => "tx",
        _ => "Search",
    }
}

fn log_sent(message: &Message) {
    let chat = message.chat.id.0;
    tracing::info!(chat, "Sent message {} to {chat}", message.id);
}

/// Without the text of the message, as it can have secrets
fn log_send_error(chat_id: impl Into<NotificationDestination>) -> impl FnOnce(&RequestError) {
    let chat = chat_id.into().chat_id().0;
    move |err| match err {
        RequestError::Api(
            ApiError::BotBlocked
            | ApiError::BotKicked
            | ApiError::BotKickedFromSupergroup
            | ApiError::BotKickedFromChannel
            | ApiError::CantInitiateConversation
            | ApiError::ChatNotFound
            | ApiError::GroupDeactivated
            | ApiError::UserDeactivated,
        ) => tracing::info!(chat, "Can't reach {chat}: {err}"),
        _ => tracing::warn!(chat, "Failed to send a message to {chat}: {err}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Copy, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NotificationDestination {
    Chat(ChatId),
    Topic {
        chat_id: ChatId,
        thread_id: ThreadId,
    },
}

impl From<ChatId> for NotificationDestination {
    fn from(chat_id: ChatId) -> Self {
        Self::Chat(chat_id)
    }
}

impl From<NotificationDestination> for ChatId {
    fn from(notification_destination: NotificationDestination) -> Self {
        notification_destination.chat_id()
    }
}

impl NotificationDestination {
    pub fn from_message(message: &Message) -> Self {
        if let Some(thread_id) = message.thread_id {
            Self::Topic {
                chat_id: message.chat.id,
                thread_id,
            }
        } else {
            Self::Chat(message.chat.id)
        }
    }

    pub fn chat_id(&self) -> ChatId {
        match self {
            Self::Chat(chat_id) => *chat_id,
            Self::Topic { chat_id, .. } => *chat_id,
        }
    }

    pub fn thread_id(&self) -> Option<ThreadId> {
        match self {
            Self::Chat(_) => None,
            Self::Topic { thread_id, .. } => Some(*thread_id),
        }
    }
}

impl Deref for NotificationDestination {
    type Target = ChatId;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Chat(chat_id) => chat_id,
            Self::Topic { chat_id, .. } => chat_id,
        }
    }
}
