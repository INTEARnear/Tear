use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bigdecimal::BigDecimal;
use bigdecimal::ToPrimitive;
use near_api::RPCEndpoint;
use near_api::SecretKey;
use near_api::Tokens;
use near_api::Transaction;
use near_api::signer::DEFAULT_HD_PATH;
use near_api::signer::Signer;
use near_api::signer::SignerTrait;
use near_api::signer::get_secret_key_from_seed;
use near_api::signer::secret_key::SecretKeySigner;
use near_api::types::AccessKeyPermission;
use near_api::types::Action;
use near_api::types::TxExecutionStatus;
use near_api::types::storage::StorageBalanceInternal;
use near_api::types::transaction::result::ExecutionSuccess;
use near_api::{Account, Contract, NetworkConfig};

use near_gas::NearGas;
use near_token::NearToken;
use serde::{Deserialize, Serialize};
use tearbot_common::bot_commands::ConnectedAccounts;
use tearbot_common::bot_commands::{MessageCommand, TgCommand};
use tearbot_common::mongodb::Database;
use tearbot_common::near_primitives::types::AccountId;
use tearbot_common::teloxide::payloads::EditMessageTextSetters;
use tearbot_common::teloxide::payloads::SendMessageSetters;
use tearbot_common::teloxide::prelude::{ChatId, Message, Requester, UserId};
use tearbot_common::teloxide::types::ParseMode;
use tearbot_common::teloxide::types::ReplyParameters;
use tearbot_common::teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
use tearbot_common::teloxide::utils::markdown;
use tearbot_common::tgbot::{
    BotData, BotType, MustAnswerCallbackQuery, NotificationDestination, TgCallbackContext,
};
use tearbot_common::utils::UserInChat;
use tearbot_common::utils::apis::search_token;
use tearbot_common::utils::chat::{
    DM_CHAT, check_admin_permission_in_chat, get_chat_title_cached_5m,
};
use tearbot_common::utils::rpc::account_exists;
use tearbot_common::utils::store::PersistentCachedStore;
use tearbot_common::utils::tokens::StringifiedBalance;
use tearbot_common::utils::tokens::format_near_amount;
use tearbot_common::utils::tokens::format_tokens;
use tearbot_common::utils::tokens::get_ft_metadata;
use tearbot_common::utils::tokens::parse_amount;
use tearbot_common::xeon::{TokenScore, XeonBotModule, XeonState};

pub struct TipBotModule {
    bot_configs: Arc<HashMap<UserId, TipBotConfig>>,
    parent_account_id: AccountId,
    secret_key: SecretKey,
    signer: Arc<Signer>,
    network: Arc<NetworkConfig>,
}

impl TipBotModule {
    pub async fn new(xeon: Arc<XeonState>) -> Result<Self, anyhow::Error> {
        let mut bot_configs = HashMap::new();
        for bot in xeon.bots() {
            let bot_id = bot.id();
            let config = TipBotConfig::new(xeon.db(), bot_id).await?;
            bot_configs.insert(bot_id, config);
            log::info!("TipBot config loaded for bot {bot_id}");
        }
        let parent_account_id: AccountId = std::env::var("TIPBOT_ACCOUNT_ID")
            .expect("TIPBOT_ACCOUNT_ID not set")
            .parse()
            .expect("Invalid TIPBOT_ACCOUNT_ID");
        let secret_key: SecretKey = std::env::var("TIPBOT_PRIVATE_KEY")
            .expect("TIPBOT_PRIVATE_KEY not set")
            .parse()
            .expect("Invalid TIPBOT_PRIVATE_KEY");
        let signer =
            Signer::new(SecretKeySigner::new(secret_key.clone())).expect("Failed to create signer");
        let mut rpc_endpoints = vec![
            RPCEndpoint::new("https://rpc.intea.rs".parse().unwrap()),
            RPCEndpoint::new("https://rpc.shitzuapes.xyz".parse().unwrap()),
            RPCEndpoint::new("https://rpc.near.org".parse().unwrap()),
        ];
        if let Ok(additional_rpc_endpoints) = std::env::var("RPC_URL") {
            rpc_endpoints = [
                additional_rpc_endpoints
                    .split(',')
                    .map(|s| RPCEndpoint::new(s.parse().unwrap()))
                    .collect(),
                rpc_endpoints,
            ]
            .concat();
        }
        Ok(Self {
            bot_configs: Arc::new(bot_configs),
            parent_account_id,
            secret_key,
            signer,
            network: Arc::new(NetworkConfig {
                rpc_endpoints,
                ..NetworkConfig::mainnet()
            }),
        })
    }

    /// If a group owner deletes their exported wallet, its name can't be given to another chat,
    /// since the previous one could still use it here
    async fn was_wallet_used(&self, wallet: &AccountId) -> Result<bool, anyhow::Error> {
        for bot_config in self.bot_configs.values() {
            if bot_config
                .chat_configs
                .values()
                .await?
                .any(|chat_config| chat_config.wallet.as_ref() == Some(wallet))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn check_treasury_near_balance(&self, treasury_wallet: &AccountId) -> Result<(), String> {
        let treasury_balance = match Account(treasury_wallet.to_string().parse().unwrap())
            .view()
            .fetch_from(&self.network)
            .await
        {
            Ok(account_view) => account_view.data.amount,
            Err(e) => {
                log::error!("Failed to fetch treasury wallet balance: {:?}", e);
                return Err("Failed to check treasury wallet balance".to_string());
            }
        };

        if treasury_balance < "0.001 NEAR".parse().unwrap() {
            return Err(
                "Treasury wallet has insufficient NEAR balance \\(need more than 0\\.001 NEAR for gas\\)"
                    .to_string(),
            );
        }

        Ok(())
    }

    async fn check_treasury_token_balance(
        &self,
        treasury_wallet: &AccountId,
        token_contract: &AccountId,
        required_amount: u128,
    ) -> Result<(), String> {
        if token_contract == "near" {
            let treasury_balance = match Account(treasury_wallet.to_string().parse().unwrap())
                .view()
                .fetch_from(&self.network)
                .await
            {
                Ok(account_view) => account_view.data.amount,
                Err(e) => {
                    log::error!("Failed to fetch tip wallet balance: {:?}", e);
                    return Err("Failed to check tip wallet balance".to_string());
                }
            };

            if treasury_balance
                < "0.001 NEAR"
                    .parse::<NearToken>()
                    .unwrap()
                    .saturating_add(NearToken::from_yoctonear(required_amount))
            {
                return Err(
                    "Tip treasury wallet has insufficient NEAR balance \\(required amount and additional 0\\.001 NEAR for gas\\)"
                        .to_string(),
                );
            }

            return Ok(());
        }

        let treasury_token_balance: u128 =
            match Contract(token_contract.to_string().parse().unwrap())
                .call_function(
                    "ft_balance_of",
                    serde_json::json!({
                        "account_id": treasury_wallet,
                    }),
                )
                .read_only::<StringifiedBalance>()
                .fetch_from(&self.network)
                .await
            {
                Ok(result) => result.data.0,
                Err(e) => {
                    log::error!("Failed to fetch treasury token balance: {:?}", e);
                    return Err("Failed to check treasury token balance".to_string());
                }
            };

        if treasury_token_balance < required_amount {
            return Err("Insufficient token balance in treasury".to_string());
        }

        Ok(())
    }

    async fn ensure_storage_deposit(
        &self,
        token_contract: &AccountId,
        recipient_account: &AccountId,
        treasury_wallet: &AccountId,
    ) -> Result<bool, anyhow::Error> {
        if token_contract == "near" {
            return Ok(true);
        }

        if Contract(token_contract.to_string().parse().unwrap())
            .call_function(
                "storage_balance_of",
                serde_json::json!({
                    "account_id": recipient_account,
                }),
            )
            .read_only::<Option<StorageBalanceInternal>>()
            .fetch_from(&self.network)
            .await
            .is_ok_and(|r| r.data.is_none_or(|r| r.total.is_zero()))
        {
            let tx_result = Contract(token_contract.to_string().parse().unwrap())
                .call_function(
                    "storage_deposit",
                    serde_json::json!({
                        "account_id": recipient_account,
                        "registration_only": true,
                    }),
                )
                .transaction()
                .deposit("0.00125 NEAR".parse().unwrap())
                .with_signer(
                    treasury_wallet.to_string().parse().unwrap(),
                    Arc::clone(&self.signer),
                )
                .wait_until(TxExecutionStatus::ExecutedOptimistic)
                .send_to(&self.network)
                .await?;

            if tx_result.is_failure() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn transfer_tokens(
        &self,
        token_contract: &AccountId,
        recipient_account: &AccountId,
        amount: u128,
        treasury_wallet: &AccountId,
    ) -> Result<ExecutionSuccess, anyhow::Error> {
        let tx_result = if token_contract == "near" {
            Tokens::account(treasury_wallet.to_string().parse().unwrap())
                .send_to(recipient_account.to_string().parse().unwrap())
                .near(NearToken::from_yoctonear(amount))
                .with_signer(Arc::clone(&self.signer))
                .wait_until(TxExecutionStatus::ExecutedOptimistic)
                .send_to(&self.network)
                .await?
        } else {
            Contract(token_contract.to_string().parse().unwrap())
                .call_function(
                    "ft_transfer",
                    serde_json::json!({
                        "receiver_id": recipient_account,
                        "amount": amount.to_string(),
                    }),
                )
                .transaction()
                .deposit(NearToken::from_yoctonear(1))
                .gas(NearGas::from_tgas(9))
                .with_signer(
                    treasury_wallet.to_string().parse().unwrap(),
                    Arc::clone(&self.signer),
                )
                .wait_until(TxExecutionStatus::ExecutedOptimistic)
                .send_to(&self.network)
                .await?
        };

        tx_result.into_result().map_err(anyhow::Error::msg)
    }
}

#[async_trait]
impl XeonBotModule for TipBotModule {
    fn name(&self) -> &'static str {
        "TipBot"
    }

    async fn handle_message(
        &self,
        bot: &BotData,
        user_id: Option<UserId>,
        chat_id: ChatId,
        command: MessageCommand,
        text: &str,
        user_message: &Message,
    ) -> Result<(), anyhow::Error> {
        if bot.bot_type() != BotType::Main {
            return Ok(());
        }
        let Some(user_id) = user_id else {
            return Ok(());
        };

        match command {
            MessageCommand::None => {
                if chat_id.is_user() {
                    return Ok(());
                }

                // If command starts with /, try to parse it as a tip command
                if let Some(command_text) = text.strip_prefix('/') {
                    if command_text.to_lowercase() == "unlink" {
                        let Some(bot_config) = self.bot_configs.get(&bot.id()) else {
                            return Ok(());
                        };

                        let user_in_chat = UserInChat { chat_id, user_id };
                        bot_config.connected_accounts.remove(&user_in_chat).await?;

                        let message = "Account unlinked successfully".to_string();
                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(chat_id.into(), message, reply_markup)
                            .await?;
                        return Ok(());
                    }

                    if command_text.to_lowercase() == "tip" {
                        let message = "Usage: /tip \\<ticker\\> \\<amount\\>".to_string();
                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(chat_id.into(), message, reply_markup)
                            .await?;
                        return Ok(());
                    }

                    let parts: Vec<&str> = command_text.split_whitespace().collect();
                    let Ok([ticker, amount]) = <[&str; 2]>::try_from(parts) else {
                        return Ok(());
                    };

                    let Some(bot_config) = self.bot_configs.get(&bot.id()) else {
                        return Ok(());
                    };

                    let Some(chat_config) = bot_config.chat_configs.get(&chat_id).await else {
                        return Ok(());
                    };

                    let token_contract = if let Some(token_contract) =
                        chat_config.tokens.get(&ticker.to_lowercase())
                    {
                        token_contract.clone()
                    } else if let Some(token_contract) = chat_config
                        .tokens
                        .get(ticker.to_lowercase().trim_start_matches('$'))
                    {
                        token_contract.clone()
                    } else {
                        return Ok(());
                    };

                    if !check_admin_permission_in_chat(bot, chat_id, user_id).await {
                        let message = "Only admins can tip".to_string();
                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(chat_id.into(), message, reply_markup)
                            .await?;
                        return Ok(());
                    }

                    let Some(reply_to_message) = user_message.reply_to_message() else {
                        let message = "Please reply to a message".to_string();
                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(chat_id.into(), message, reply_markup)
                            .await?;
                        return Ok(());
                    };

                    let Some(reply_to_user) = reply_to_message.from.as_ref() else {
                        return Ok(());
                    };
                    // Telegram gives the same user ID to everyone who posts as a channel
                    if reply_to_message.sender_chat.is_some() {
                        let message = "Can't tip a channel or an anonymous admin".to_string();
                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(chat_id.into(), message, reply_markup)
                            .await?;
                        return Ok(());
                    }

                    let Ok(metadata) = get_ft_metadata(&token_contract).await else {
                        return Ok(());
                    };

                    let decimals = metadata.decimals;
                    let amount_balance = if let Some(dollar_amount) =
                        amount.strip_prefix('$').and_then(|s| s.parse::<f64>().ok())
                    {
                        let token_price_raw = bot.xeon().get_price_raw(&token_contract).await;

                        if token_price_raw == 0.0 {
                            let message = format!(
                                "Token {} has no price",
                                markdown::escape(&metadata.symbol)
                            );
                            let buttons = Vec::<Vec<_>>::new();
                            let reply_markup = InlineKeyboardMarkup::new(buttons);
                            bot.send_text_message(chat_id.into(), message, reply_markup)
                                .await?;
                            return Ok(());
                        }

                        (dollar_amount / token_price_raw) as u128
                    } else {
                        let amount_str = amount.replace(",", "");
                        let Some(amount_bd) = parse_amount(&amount_str) else {
                            return Ok(());
                        };

                        let Some(raw_amount) = ToPrimitive::to_u128(
                            &(amount_bd * BigDecimal::from(10u128.pow(decimals.get()))),
                        ) else {
                            return Ok(());
                        };
                        raw_amount
                    };

                    let user_in_chat = UserInChat {
                        chat_id,
                        user_id: reply_to_user.id,
                    };

                    let Some(tip_treasury_wallet) = &chat_config.wallet else {
                        let message = "Tip treasury wallet not configured".to_string();
                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(
                            NotificationDestination::Chat(chat_id),
                            message,
                            reply_markup,
                        )
                        .await?;
                        return Ok(());
                    };

                    let connected_account = bot
                        .xeon()
                        .get_resource::<ConnectedAccounts>(reply_to_user.id)
                        .await;
                    let connected_account =
                        if let Some(Some(connected_account)) = connected_account.map(|c| c.near) {
                            Some(connected_account.0)
                        } else {
                            bot_config.connected_accounts.get(&user_in_chat).await
                        };
                    if let Some(recipient_account_id) = connected_account {
                        if let Err(err_msg) =
                            self.check_treasury_near_balance(tip_treasury_wallet).await
                        {
                            let buttons = Vec::<Vec<_>>::new();
                            let reply_markup = InlineKeyboardMarkup::new(buttons);
                            bot.send_text_message(
                                NotificationDestination::Chat(chat_id),
                                err_msg,
                                reply_markup,
                            )
                            .await?;
                            return Ok(());
                        }

                        if let Err(err_msg) = self
                            .check_treasury_token_balance(
                                tip_treasury_wallet,
                                &token_contract,
                                amount_balance,
                            )
                            .await
                        {
                            let message =
                                format!("{} for {}", err_msg, markdown::escape(&metadata.symbol));
                            let buttons = Vec::<Vec<_>>::new();
                            let reply_markup = InlineKeyboardMarkup::new(buttons);
                            bot.send_text_message(
                                NotificationDestination::Chat(chat_id),
                                message,
                                reply_markup,
                            )
                            .await?;
                            return Ok(());
                        }

                        let message = format!(
                            "🔄 Sending {} to `{}`\\.\\.\\.",
                            markdown::escape(
                                &format_tokens(amount_balance, &token_contract, Some(bot.xeon()),)
                                    .await
                            ),
                            recipient_account_id
                        );
                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        let sent_message = bot
                            .send_text_message(chat_id.into(), message, reply_markup)
                            .await?;

                        if let Ok(false) = self
                            .ensure_storage_deposit(
                                &token_contract,
                                &recipient_account_id,
                                tip_treasury_wallet,
                            )
                            .await
                        {
                            let message = format!(
                                "Failed to send {} to `{}`",
                                markdown::escape(
                                    &format_tokens(
                                        amount_balance,
                                        &token_contract,
                                        Some(bot.xeon()),
                                    )
                                    .await
                                ),
                                recipient_account_id
                            );
                            bot.bot()
                                .edit_message_text(chat_id, sent_message.id, message)
                                .await?;
                            return Ok(());
                        }

                        let tx_result = self
                            .transfer_tokens(
                                &token_contract,
                                &recipient_account_id,
                                amount_balance,
                                tip_treasury_wallet,
                            )
                            .await;

                        match tx_result {
                            Ok(_) => {
                                let message = format!(
                                    "Sent {} to `{}`",
                                    markdown::escape(
                                        &format_tokens(
                                            amount_balance,
                                            &token_contract,
                                            Some(bot.xeon()),
                                        )
                                        .await
                                    ),
                                    recipient_account_id,
                                );
                                bot.bot()
                                    .edit_message_text(chat_id, sent_message.id, message)
                                    .parse_mode(ParseMode::MarkdownV2)
                                    .await?;
                            }
                            Err(e) => {
                                log::warn!("Token transfer failed: {e:?}");
                                let message = format!(
                                    "Failed to send {} to `{}`: {}",
                                    markdown::escape(
                                        &format_tokens(
                                            amount_balance,
                                            &token_contract,
                                            Some(bot.xeon()),
                                        )
                                        .await
                                    ),
                                    recipient_account_id,
                                    markdown::escape(&e.to_string())
                                );
                                bot.bot()
                                    .edit_message_text(chat_id, sent_message.id, message)
                                    .parse_mode(ParseMode::MarkdownV2)
                                    .await?;
                            }
                        }
                    } else {
                        let mut unclaimed_tips = bot_config
                            .unclaimed_tips
                            .get(&user_in_chat)
                            .await
                            .unwrap_or_default();

                        unclaimed_tips
                            .entry(token_contract.clone())
                            .or_insert(StringifiedBalance(0))
                            .0 += amount_balance;

                        bot_config
                            .unclaimed_tips
                            .insert_or_update(user_in_chat, unclaimed_tips)
                            .await?;

                        let message = format!(
                            "[{}](tg://user?id={}), you received {}, reply to this message with your \\.near or \\.tg address to connect and claim",
                            markdown::escape(&reply_to_user.full_name()),
                            reply_to_user.id.0,
                            markdown::escape(
                                &format_tokens(amount_balance, &token_contract, Some(bot.xeon()))
                                    .await
                            ),
                        );

                        let buttons = Vec::<Vec<_>>::new();
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(chat_id.into(), message, reply_markup)
                            .await?;
                    }

                    return Ok(());
                }

                // If not a command, try to parse as a connection reply
                let Some(reply_to_message) = user_message.reply_to_message() else {
                    return Ok(());
                };

                let Some(bot_user) = reply_to_message.from.as_ref() else {
                    return Ok(());
                };

                if bot_user.id != bot.id() {
                    return Ok(());
                }

                let Some(reply_to_text) = reply_to_message.text() else {
                    return Ok(());
                };

                if !reply_to_text.ends_with(
                    "reply to this message with your .near or .tg address to connect and claim",
                ) {
                    return Ok(());
                }

                if user_message.sender_chat.is_some() {
                    let message = "Can't claim tips as a channel or an anonymous admin".to_string();
                    let buttons = Vec::<Vec<_>>::new();
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    bot.send_text_message(chat_id.into(), message, reply_markup)
                        .await?;
                    return Ok(());
                }

                let Ok(account_id) = text.to_lowercase().parse::<AccountId>() else {
                    let message =
                        "Invalid address format\\. Please enter a valid \\.near or \\.tg address"
                            .to_string();
                    let buttons = Vec::<Vec<_>>::new();
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    bot.send_text_message(chat_id.into(), message, reply_markup)
                        .await?;
                    return Ok(());
                };

                if !account_exists(&account_id).await {
                    let message = format!("Account `{}` does not exist", account_id);
                    let buttons = Vec::<Vec<_>>::new();
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    bot.send_text_message(chat_id.into(), message, reply_markup)
                        .await?;
                    return Ok(());
                }

                let Some(bot_config) = self.bot_configs.get(&bot.id()) else {
                    return Ok(());
                };

                let user_in_chat = UserInChat { chat_id, user_id };

                bot_config
                    .connected_accounts
                    .insert_or_update(user_in_chat.clone(), account_id.clone())
                    .await?;

                let mut success_message = format!("✅ Connected account: `{account_id}`");
                let mut failed_tokens = Vec::new();

                let msg = bot
                    .bot()
                    .send_message(chat_id, success_message.clone())
                    .reply_parameters(ReplyParameters {
                        message_id: user_message.id,
                        ..Default::default()
                    })
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;

                if let Ok(Some(unclaimed_tips)) =
                    bot_config.unclaimed_tips.remove(&user_in_chat).await
                {
                    if !unclaimed_tips.is_empty() {
                        success_message.push_str("\n\n🎁 Claiming pending tips\\.\\.\\.");
                        bot.bot()
                            .edit_message_text(chat_id, msg.id, success_message.clone())
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                    }

                    if let Some(chat_config) = bot_config.chat_configs.get(&chat_id).await
                        && let Some(tip_treasury_wallet) = &chat_config.wallet
                    {
                        if let Err(err_msg) =
                            self.check_treasury_near_balance(tip_treasury_wallet).await
                        {
                            success_message.push_str(&format!("\n\n⚠️ {}", err_msg));
                            bot.bot()
                                .edit_message_text(chat_id, msg.id, success_message)
                                .await?;
                            return Ok(());
                        }

                        for (token_contract, amount_balance) in unclaimed_tips.iter() {
                            if let Err(_) = self
                                .check_treasury_token_balance(
                                    tip_treasury_wallet,
                                    token_contract,
                                    amount_balance.0,
                                )
                                .await
                            {
                                failed_tokens.push(
                                    format_tokens(
                                        amount_balance.0,
                                        token_contract,
                                        Some(bot.xeon()),
                                    )
                                    .await,
                                );
                                continue;
                            }

                            if let Ok(false) = self
                                .ensure_storage_deposit(
                                    token_contract,
                                    &account_id,
                                    tip_treasury_wallet,
                                )
                                .await
                            {
                                failed_tokens.push(
                                    format_tokens(
                                        amount_balance.0,
                                        token_contract,
                                        Some(bot.xeon()),
                                    )
                                    .await,
                                );
                                continue;
                            }

                            let tx_result = self
                                .transfer_tokens(
                                    token_contract,
                                    &account_id,
                                    amount_balance.0,
                                    tip_treasury_wallet,
                                )
                                .await;

                            match tx_result {
                                Ok(_) => {
                                    success_message.push_str(&format!(
                                        "\n✅ {}",
                                        markdown::escape(
                                            &format_tokens(
                                                amount_balance.0,
                                                token_contract,
                                                Some(bot.xeon())
                                            )
                                            .await
                                        )
                                    ));
                                }
                                _ => {
                                    failed_tokens.push(
                                        format_tokens(
                                            amount_balance.0,
                                            token_contract,
                                            Some(bot.xeon()),
                                        )
                                        .await,
                                    );
                                }
                            }
                        }
                    }

                    if !failed_tokens.is_empty() {
                        success_message.push_str(&format!(
                            "\n\n⚠️ Failed to claim: {}",
                            markdown::escape(&failed_tokens.join(", "))
                        ));
                    } else if !unclaimed_tips.is_empty() {
                        success_message.push_str("\n\n🎁 All claimed\\!");
                    }
                }

                bot.bot()
                    .edit_message_text(chat_id, msg.id, success_message)
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            MessageCommand::TipBotSetWallet { target_chat_id } => {
                if !chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(bot, target_chat_id, user_id).await {
                    return Ok(());
                }

                let wallet: AccountId = match text.to_lowercase().parse() {
                    Ok(w) => w,
                    Err(_) => {
                        let message =
                            "Invalid address format\\. Please enter a valid account ID".to_string();
                        let buttons = vec![vec![InlineKeyboardButton::callback(
                            "⬅️ Back",
                            bot.to_callback_data(
                                &TgCommand::TipBotChatSettings { target_chat_id },
                                user_id,
                            )
                            .await,
                        )]];
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        bot.send_text_message(chat_id.into(), message, reply_markup)
                            .await?;
                        bot.remove_message_command(&user_id).await?;
                        return Ok(());
                    }
                };

                if !wallet
                    .as_str()
                    .ends_with(&format!(".{}", self.parent_account_id))
                {
                    let message = format!(
                        "❌ Tip treasury wallet must end with `.{}`",
                        self.parent_account_id
                    );
                    let buttons = vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Back",
                        bot.to_callback_data(
                            &TgCommand::TipBotChatSettings { target_chat_id },
                            user_id,
                        )
                        .await,
                    )]];
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    bot.send_text_message(chat_id.into(), message, reply_markup)
                        .await?;
                    bot.remove_message_command(&user_id).await?;
                    return Ok(());
                }

                bot.remove_message_command(&user_id).await?;

                let message = format!("Confirm wallet: `{wallet}`");
                let buttons = vec![
                    vec![InlineKeyboardButton::callback(
                        "✅ Confirm",
                        bot.to_callback_data(
                            &TgCommand::TipBotSetWalletConfirm {
                                target_chat_id,
                                wallet: wallet.clone(),
                            },
                            user_id,
                        )
                        .await,
                    )],
                    vec![InlineKeyboardButton::callback(
                        "❌ Cancel",
                        bot.to_callback_data(
                            &TgCommand::TipBotChatSettings { target_chat_id },
                            user_id,
                        )
                        .await,
                    )],
                ];
                let reply_markup = InlineKeyboardMarkup::new(buttons);
                bot.send_text_message(chat_id.into(), message, reply_markup)
                    .await?;
            }
            MessageCommand::TipBotAddToken { target_chat_id } => {
                if !chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(bot, target_chat_id, user_id).await {
                    return Ok(());
                }

                if text.to_lowercase() == "near" {
                    return self
                        .handle_callback(
                            TgCallbackContext::new(
                                bot,
                                user_id,
                                chat_id,
                                None,
                                &bot.to_callback_data(
                                    &TgCommand::TipBotAddTokenConfirm {
                                        target_chat_id,
                                        contract: "near".parse().unwrap(),
                                    },
                                    user_id,
                                )
                                .await,
                            ),
                            &mut None,
                        )
                        .await;
                }

                let search_results =
                    search_token(text, 3, false, user_message.photo(), bot, false).await?;
                if search_results.is_empty() {
                    let message =
                        "No tokens found\\. Try entering the token name, ticker, or contract address again".to_string();
                    let buttons = vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Cancel",
                        bot.to_callback_data(
                            &TgCommand::TipBotManageTokens { target_chat_id },
                            user_id,
                        )
                        .await,
                    )]];
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    bot.send_text_message(chat_id.into(), message, reply_markup)
                        .await?;
                    return Ok(());
                }
                let mut buttons = Vec::new();
                for token in search_results {
                    buttons.push(vec![InlineKeyboardButton::callback(
                        format!(
                            "{}{} ({})",
                            match token.reputation {
                                TokenScore::NotFake | TokenScore::Reputable => "✅ ",
                                _ => "",
                            },
                            token.metadata.symbol,
                            if token.account_id.len() > 25 {
                                token.account_id.as_str()[..(25 - 3)]
                                    .trim_end_matches('.')
                                    .to_string()
                                    + "…"
                            } else {
                                token.account_id.to_string()
                            }
                        ),
                        bot.to_callback_data(
                            &TgCommand::TipBotAddTokenConfirm {
                                target_chat_id,
                                contract: token.account_id,
                            },
                            user_id,
                        )
                        .await,
                    )]);
                }
                buttons.push(vec![InlineKeyboardButton::callback(
                    "⬅️ Cancel",
                    bot.to_callback_data(
                        &TgCommand::TipBotManageTokens { target_chat_id },
                        user_id,
                    )
                    .await,
                )]);
                let reply_markup = InlineKeyboardMarkup::new(buttons);
                let message =
                    "Choose the token you want to add, or enter the token again".to_string();
                bot.send_text_message(chat_id.into(), message, reply_markup)
                    .await?;
                bot.remove_message_command(&user_id).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_callback<'a>(
        &'a self,
        mut context: TgCallbackContext<'a>,
        _query: &mut Option<MustAnswerCallbackQuery>,
    ) -> Result<(), anyhow::Error> {
        if context.bot().bot_type() != BotType::Main {
            return Ok(());
        }
        if !context.chat_id().is_user() {
            return Ok(());
        }
        match context.parse_command().await? {
            TgCommand::TipBotChatSettings { target_chat_id } => {
                if target_chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(context.bot(), target_chat_id, context.user_id())
                    .await
                {
                    return Ok(());
                }
                context
                    .bot()
                    .remove_message_command(&context.user_id())
                    .await?;

                let for_chat_name = markdown::escape(
                    &get_chat_title_cached_5m(
                        context.bot().bot(),
                        NotificationDestination::Chat(target_chat_id),
                    )
                    .await?
                    .unwrap_or(DM_CHAT.to_string()),
                );

                let chat_config =
                    if let Some(bot_config) = self.bot_configs.get(&context.bot().id()) {
                        (bot_config.chat_configs.get(&target_chat_id).await).unwrap_or_default()
                    } else {
                        return Ok(());
                    };

                let message = format!(
                    "Tip Bot configuration for {for_chat_name}{}

Reply to someone's message with `/<ticker> <amount>` to send a tip in the chat\\. Users can unlink their account with `/unlink`",
                    if let Some(wallet) = &chat_config.wallet {
                        format!("\n\n💰 Tip treasury wallet: `{wallet}`")
                    } else {
                        "".to_string()
                    }
                );
                let mut buttons = Vec::new();

                buttons.push(vec![InlineKeyboardButton::callback(
                    (if let Some(wallet) = &chat_config.wallet {
                        format!("💰 Wallet: {}", wallet)
                    } else {
                        "⚠️ Set Wallet".to_string()
                    })
                    .to_string(),
                    context
                        .to_callback_data(&TgCommand::TipBotSetWallet { target_chat_id })
                        .await,
                )]);

                if chat_config.wallet.is_some() {
                    buttons.push(vec![InlineKeyboardButton::callback(
                        format!("🔗 Tokens ({})", chat_config.tokens.len()),
                        context
                            .to_callback_data(&TgCommand::TipBotManageTokens { target_chat_id })
                            .await,
                    )]);
                    buttons.push(vec![InlineKeyboardButton::callback(
                        "👝 Export Wallet",
                        context
                            .to_callback_data(&TgCommand::TipBotExportWallet { target_chat_id })
                            .await,
                    )]);
                }

                buttons.push(vec![InlineKeyboardButton::callback(
                    "⬅️ Back",
                    context
                        .to_callback_data(&TgCommand::ChatSettings(NotificationDestination::Chat(
                            target_chat_id,
                        )))
                        .await,
                )]);

                let reply_markup = InlineKeyboardMarkup::new(buttons);
                context.edit_or_send(message, reply_markup).await?;
            }
            TgCommand::TipBotSetWallet { target_chat_id } => {
                if target_chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(context.bot(), target_chat_id, context.user_id())
                    .await
                {
                    return Ok(());
                }

                let chat_config =
                    if let Some(bot_config) = self.bot_configs.get(&context.bot().id()) {
                        (bot_config.chat_configs.get(&target_chat_id).await).unwrap_or_default()
                    } else {
                        return Ok(());
                    };

                if chat_config.wallet.is_some() {
                    let message = "Wallet has already been set and cannot be changed\\. If you want to change it for security reasons, you can ask @EightEnthusiast in DM, but might take a while, as it's done manually".to_string();
                    let buttons = vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Back",
                        context
                            .to_callback_data(&TgCommand::TipBotChatSettings { target_chat_id })
                            .await,
                    )]];
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    context.edit_or_send(message, reply_markup).await?;
                } else {
                    let message = format!(
                        "Enter the new tipbot wallet address \\(must end with `.{}`\\)",
                        self.parent_account_id
                    );
                    let buttons = vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Cancel",
                        context
                            .to_callback_data(&TgCommand::TipBotChatSettings { target_chat_id })
                            .await,
                    )]];
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    context
                        .bot()
                        .set_message_command(
                            context.user_id(),
                            MessageCommand::TipBotSetWallet { target_chat_id },
                        )
                        .await?;
                    context
                        .bot()
                        .send_text_message(context.chat_id(), message, reply_markup)
                        .await?;
                }
            }
            TgCommand::TipBotSetWalletConfirm {
                target_chat_id,
                wallet,
            } => {
                if target_chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(context.bot(), target_chat_id, context.user_id())
                    .await
                {
                    return Ok(());
                }

                let chat_config =
                    if let Some(bot_config) = self.bot_configs.get(&context.bot().id()) {
                        (bot_config.chat_configs.get(&target_chat_id).await).unwrap_or_default()
                    } else {
                        return Ok(());
                    };

                if chat_config.wallet.is_some() {
                    let message = "Wallet has already been set and cannot be changed\\. If you want to change it for security reasons, you can ask @EightEnthusiast in DM, but might take a while, as it's done manually".to_string();
                    let buttons = vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Back",
                        context
                            .to_callback_data(&TgCommand::TipBotChatSettings { target_chat_id })
                            .await,
                    )]];
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    context.edit_or_send(message, reply_markup).await?;
                    return Ok(());
                }

                if account_exists(&wallet).await || self.was_wallet_used(&wallet).await? {
                    let message = "A wallet with this name already exists".to_string();
                    let buttons = vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Back",
                        context
                            .to_callback_data(&TgCommand::TipBotChatSettings { target_chat_id })
                            .await,
                    )]];
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    context.edit_or_send(message, reply_markup).await?;
                    return Ok(());
                }

                let message = format!(
                    "🔄 Creating wallet `{}`\\.\\.\\.",
                    markdown::escape(wallet.as_ref())
                );
                let buttons = Vec::<Vec<_>>::new();
                let reply_markup = InlineKeyboardMarkup::new(buttons);
                context.edit_or_send(message, reply_markup).await?;

                match Account::create_account(wallet.to_string().parse().unwrap())
                    .fund_myself(
                        self.parent_account_id.to_string().parse().unwrap(),
                        Default::default(),
                    )
                    .with_public_key(self.secret_key.public_key())
                    .with_signer(Arc::clone(&self.signer))
                    .wait_until(TxExecutionStatus::ExecutedOptimistic)
                    .send_to(&self.network)
                    .await
                {
                    Ok(tx) => {
                        if tx.is_success() {
                            let Some(bot_config) = self.bot_configs.get(&context.bot().id()) else {
                                return Ok(());
                            };
                            let saved_wallet = bot_config
                                .chat_configs
                                .edit(
                                    target_chat_id,
                                    |chat_config| {
                                        chat_config.wallet.get_or_insert(wallet.clone()).clone()
                                    },
                                    Some(TipBotChatConfig::default()),
                                )
                                .await?;

                            let message = if saved_wallet == wallet {
                                "Tip treasury wallet created successfully".to_string()
                            } else {
                                format!(
                                    "Another admin has already set the wallet to `{saved_wallet}`"
                                )
                            };
                            let buttons = vec![vec![InlineKeyboardButton::callback(
                                "⬅️ Back",
                                context
                                    .to_callback_data(&TgCommand::TipBotChatSettings {
                                        target_chat_id,
                                    })
                                    .await,
                            )]];
                            let reply_markup = InlineKeyboardMarkup::new(buttons);
                            context.edit_or_send(message, reply_markup).await?;
                        } else {
                            let message = "Failed to create tip treasury wallet, please try with a different name".to_string();
                            let buttons = vec![vec![InlineKeyboardButton::callback(
                                "🔄 Try again",
                                context
                                    .to_callback_data(&TgCommand::TipBotSetWallet {
                                        target_chat_id,
                                    })
                                    .await,
                            )]];
                            let reply_markup = InlineKeyboardMarkup::new(buttons);
                            context.edit_or_send(message, reply_markup).await?;
                        }
                    }
                    Err(err) => {
                        log::error!("Failed to create wallet: {err:?}");
                        let message =
                            "Failed to create wallet, please try with a different name".to_string();
                        let buttons = vec![vec![InlineKeyboardButton::callback(
                            "🔄 Try again",
                            context
                                .to_callback_data(&TgCommand::TipBotSetWallet { target_chat_id })
                                .await,
                        )]];
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        context.edit_or_send(message, reply_markup).await?;
                    }
                }
            }
            TgCommand::TipBotManageTokens { target_chat_id } => {
                if target_chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(context.bot(), target_chat_id, context.user_id())
                    .await
                {
                    return Ok(());
                }

                let chat_config =
                    if let Some(bot_config) = self.bot_configs.get(&context.bot().id()) {
                        (bot_config.chat_configs.get(&target_chat_id).await).unwrap_or_default()
                    } else {
                        return Ok(());
                    };

                let mut message = "Manage Tokens".to_string();

                if let Some(treasury_wallet) = &chat_config.wallet
                    && !chat_config.tokens.is_empty()
                {
                    message.push_str("\n\n💰 *Balances:*");

                    for (ticker, token_contract) in &chat_config.tokens {
                        let balance = if token_contract == "near" {
                            match Account(treasury_wallet.to_string().parse().unwrap())
                                .view()
                                .fetch_from(&self.network)
                                .await
                            {
                                Ok(account_view) => Some(
                                    format_near_amount(
                                        account_view.data.amount.as_yoctonear(),
                                        context.bot().xeon(),
                                    )
                                    .await,
                                ),
                                Err(_) => None,
                            }
                        } else {
                            match Contract(token_contract.to_string().parse().unwrap())
                                .call_function(
                                    "ft_balance_of",
                                    serde_json::json!({
                                        "account_id": treasury_wallet,
                                    }),
                                )
                                .read_only::<StringifiedBalance>()
                                .fetch_from(&self.network)
                                .await
                            {
                                Ok(result) => Some(
                                    format_tokens(
                                        result.data.0,
                                        token_contract,
                                        Some(context.bot().xeon()),
                                    )
                                    .await,
                                ),
                                Err(_) => None,
                            }
                        };

                        if let Some(formatted_balance) = balance {
                            message.push_str(&format!(
                                "\n• {}: {}",
                                markdown::escape(&ticker.to_uppercase()),
                                markdown::escape(&formatted_balance)
                            ));
                        } else {
                            message.push_str(&format!(
                                "\n• {}: ⚠️ Error fetching balance",
                                markdown::escape(&ticker.to_uppercase())
                            ));
                        }
                    }
                }

                let mut buttons = Vec::new();

                buttons.push(vec![InlineKeyboardButton::callback(
                    "➕ Add Token",
                    context
                        .to_callback_data(&TgCommand::TipBotAddToken { target_chat_id })
                        .await,
                )]);

                for ticker in chat_config.tokens.keys() {
                    buttons.push(vec![InlineKeyboardButton::callback(
                        format!("🗑️ {}", ticker.to_uppercase()),
                        context
                            .to_callback_data(&TgCommand::TipBotRemoveToken {
                                target_chat_id,
                                ticker: ticker.clone(),
                            })
                            .await,
                    )]);
                }

                buttons.push(vec![InlineKeyboardButton::callback(
                    "⬅️ Back",
                    context
                        .to_callback_data(&TgCommand::TipBotChatSettings { target_chat_id })
                        .await,
                )]);

                let reply_markup = InlineKeyboardMarkup::new(buttons);
                context.edit_or_send(message, reply_markup).await?;
            }
            TgCommand::TipBotAddToken { target_chat_id } => {
                if target_chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(context.bot(), target_chat_id, context.user_id())
                    .await
                {
                    return Ok(());
                }

                let message = "Enter a token name, ticker, or contract address".to_string();
                let buttons = vec![vec![InlineKeyboardButton::callback(
                    "⬅️ Cancel",
                    context
                        .to_callback_data(&TgCommand::TipBotManageTokens { target_chat_id })
                        .await,
                )]];
                let reply_markup = InlineKeyboardMarkup::new(buttons);
                context
                    .bot()
                    .set_message_command(
                        context.user_id(),
                        MessageCommand::TipBotAddToken { target_chat_id },
                    )
                    .await?;
                context
                    .bot()
                    .send_text_message(context.chat_id(), message, reply_markup)
                    .await?;
            }
            TgCommand::TipBotAddTokenConfirm {
                target_chat_id,
                contract,
            } => {
                if target_chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(context.bot(), target_chat_id, context.user_id())
                    .await
                {
                    return Ok(());
                }

                context
                    .bot()
                    .remove_message_command(&context.user_id())
                    .await?;

                if let Some(bot_config) = self.bot_configs.get(&context.bot().id())
                    && let Some(mut chat_config) =
                        bot_config.chat_configs.get(&target_chat_id).await
                {
                    if let Ok(metadata) = get_ft_metadata(&contract).await {
                        chat_config
                            .tokens
                            .insert(metadata.symbol.to_lowercase(), contract.clone());
                        bot_config
                            .chat_configs
                            .insert_or_update(target_chat_id, chat_config)
                            .await?;

                        let message =
                            format!("Token **{}** added", markdown::escape(&metadata.symbol));
                        let buttons = vec![vec![InlineKeyboardButton::callback(
                            "⬅️ Back",
                            context
                                .to_callback_data(&TgCommand::TipBotManageTokens { target_chat_id })
                                .await,
                        )]];
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        context.edit_or_send(message, reply_markup).await?;
                    } else {
                        let message = format!("Could not fetch token metadata for `{contract}`\\.");
                        let buttons = vec![vec![InlineKeyboardButton::callback(
                            "⬅️ Back",
                            context
                                .to_callback_data(&TgCommand::TipBotManageTokens { target_chat_id })
                                .await,
                        )]];
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        context.edit_or_send(message, reply_markup).await?;
                    }
                }
            }
            TgCommand::TipBotRemoveToken {
                target_chat_id,
                ticker,
            } => {
                if target_chat_id.is_user() {
                    return Ok(());
                }
                if !check_admin_permission_in_chat(context.bot(), target_chat_id, context.user_id())
                    .await
                {
                    return Ok(());
                }

                if let Some(bot_config) = self.bot_configs.get(&context.bot().id())
                    && let Some(mut chat_config) =
                        bot_config.chat_configs.get(&target_chat_id).await
                {
                    chat_config.tokens.remove(&ticker);
                    bot_config
                        .chat_configs
                        .insert_or_update(target_chat_id, chat_config)
                        .await?;
                }

                self.handle_callback(
                    TgCallbackContext::new(
                        context.bot(),
                        context.user_id(),
                        context.chat_id(),
                        context.message_id(),
                        &context
                            .to_callback_data(&TgCommand::TipBotManageTokens { target_chat_id })
                            .await,
                    ),
                    &mut None,
                )
                .await?;
            }
            TgCommand::TipBotExportWallet { target_chat_id } => {
                if !context
                    .bot()
                    .bot()
                    .get_chat_member(target_chat_id, context.user_id())
                    .await
                    .is_ok_and(|member| member.is_owner())
                {
                    let message =
                        "❌ You must be the owner of the group to export the wallet".to_string();
                    let buttons = vec![vec![InlineKeyboardButton::callback(
                        "⬅️ Back",
                        context
                            .to_callback_data(&TgCommand::TipBotChatSettings { target_chat_id })
                            .await,
                    )]];
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    context.edit_or_send(message, reply_markup).await?;
                    return Ok(());
                }

                let chat_config =
                    if let Some(bot_config) = self.bot_configs.get(&context.bot().id()) {
                        (bot_config.chat_configs.get(&target_chat_id).await).unwrap_or_default()
                    } else {
                        return Ok(());
                    };

                if let Some(wallet) = chat_config.wallet {
                    let message = "🔄 Exporting wallet\\.\\.\\.".to_string();
                    let buttons = Vec::<Vec<_>>::new();
                    let reply_markup = InlineKeyboardMarkup::new(buttons);
                    context.edit_or_send(message, reply_markup).await?;

                    let mnemonic = bip39::Mnemonic::generate(12).unwrap();
                    let phrase = mnemonic.words().collect::<Vec<&str>>().join(" ");

                    let signer = SecretKeySigner::new(
                        get_secret_key_from_seed(DEFAULT_HD_PATH.parse().unwrap(), &phrase, None)
                            .unwrap(),
                    );
                    if let Ok(signed) = Account(wallet.to_string().parse().unwrap())
                        .add_key(
                            AccessKeyPermission::FullAccess,
                            signer.get_public_key().unwrap(),
                        )
                        .with_signer(Arc::clone(&self.signer))
                        .meta()
                        .presign_with(&self.network)
                        .await
                    {
                        if let Ok(tx) = Transaction::construct(
                            self.parent_account_id.to_string().parse().unwrap(),
                            wallet.to_string().parse().unwrap(),
                        )
                        .add_action(Action::Delegate(Box::new(
                            signed
                                .transaction
                                .signed()
                                .expect("Expect to have it signed"),
                        )))
                        .with_signer(Arc::clone(&self.signer))
                        .wait_until(TxExecutionStatus::ExecutedOptimistic)
                        .send_to(&self.network)
                        .await
                        {
                            if tx.is_success() {
                                let message = format!(
                                    "Here's your NEAR seed phrase for the tip treasury wallet\\. Please write it down somewhere and delete this message\\.\n\n||{phrase}||\n\n",
                                );
                                let buttons = vec![vec![
                                    InlineKeyboardButton::url(
                                        "👝 Export directly",
                                        format!(
                                            "https://wallet.intear.tech/auto-import-secret-key#{}/{}",
                                            wallet,
                                            signer.get_secret_key(&wallet.to_string().parse().unwrap(), signer.get_public_key().unwrap()).await.unwrap()
                                        )
                                        .parse()
                                        .unwrap(),
                                    )
                                ],
                                vec![InlineKeyboardButton::callback(
                                    "⬅️ Back",
                                    context
                                        .to_callback_data(&TgCommand::TipBotChatSettings {
                                            target_chat_id,
                                        })
                                        .await,
                                )]];
                                let reply_markup = InlineKeyboardMarkup::new(buttons);
                                context.edit_or_send(message, reply_markup).await?;
                            } else {
                                let message = "Failed to export wallet".to_string();
                                let buttons = vec![vec![InlineKeyboardButton::callback(
                                    "⬅️ Back",
                                    context
                                        .to_callback_data(&TgCommand::TipBotChatSettings {
                                            target_chat_id,
                                        })
                                        .await,
                                )]];
                                let reply_markup = InlineKeyboardMarkup::new(buttons);
                                context.edit_or_send(message, reply_markup).await?;
                            }
                        } else {
                            let message = "Failed to export wallet".to_string();
                            let buttons = vec![vec![InlineKeyboardButton::callback(
                                "⬅️ Back",
                                context
                                    .to_callback_data(&TgCommand::TipBotChatSettings {
                                        target_chat_id,
                                    })
                                    .await,
                            )]];
                            let reply_markup = InlineKeyboardMarkup::new(buttons);
                            context.edit_or_send(message, reply_markup).await?;
                        }
                    } else {
                        let message = "Failed to export wallet".to_string();
                        let buttons = vec![vec![InlineKeyboardButton::callback(
                            "⬅️ Back",
                            context
                                .to_callback_data(&TgCommand::TipBotChatSettings { target_chat_id })
                                .await,
                        )]];
                        let reply_markup = InlineKeyboardMarkup::new(buttons);
                        context.edit_or_send(message, reply_markup).await?;
                    }
                } else {
                    log::error!("No wallet configured for this group");
                    return Err(anyhow::anyhow!("No wallet configured for this group"));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

struct TipBotConfig {
    pub chat_configs: PersistentCachedStore<ChatId, TipBotChatConfig>,
    pub connected_accounts: PersistentCachedStore<UserInChat, AccountId>,
    pub unclaimed_tips: PersistentCachedStore<UserInChat, HashMap<AccountId, StringifiedBalance>>,
}

impl TipBotConfig {
    pub async fn new(db: Database, bot_id: UserId) -> Result<Self, anyhow::Error> {
        Ok(Self {
            chat_configs: PersistentCachedStore::new(db.clone(), &format!("bot{bot_id}_tipbot"))
                .await?,
            connected_accounts: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_tipbot_connected_accounts"),
            )
            .await?,
            unclaimed_tips: PersistentCachedStore::new(
                db.clone(),
                &format!("bot{bot_id}_tipbot_unclaimed_tips"),
            )
            .await?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TipBotChatConfig {
    pub wallet: Option<AccountId>,
    /// Ticker -> contract
    pub tokens: HashMap<String, AccountId>,
}
