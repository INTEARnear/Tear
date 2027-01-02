mod modules;

use std::backtrace::Backtrace;
use std::io::IsTerminal;
#[allow(unused_imports)]
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "ai-moderator-module")]
use ai_moderator::AiModeratorModule;
#[cfg(feature = "explorer-module")]
use explorer::ExplorerModule;
#[cfg(feature = "ft-buybot-module")]
use ft_buybot::FtBuybotModule;
#[cfg(any(feature = "xeon", feature = "tear", feature = "int"))]
use modules::hub::HubModule;
#[cfg(feature = "new-liquidity-pools-module")]
use new_liquidity_pools::NewLiquidityPoolsModule;
#[cfg(feature = "new-tokens-module")]
use new_tokens::NewTokensModule;
#[cfg(feature = "nft-buybot-module")]
use nft_buybot::NftBuybotModule;
#[cfg(feature = "price-alerts-module")]
use price_alerts::PriceAlertsModule;
#[cfg(feature = "price-commands-module")]
use price_commands::PriceCommandsModule;
use reqwest::Url;
use tearbot_common::mongodb::options::ClientOptions;
use tearbot_common::mongodb::{Client, Database};
use tearbot_common::teloxide::adaptors::CacheMe;
use tearbot_common::teloxide::adaptors::throttle::Limits;
use tearbot_common::teloxide::prelude::{Bot, RequesterExt};
use tearbot_common::tgbot::{BotData, BotType};
use tearbot_common::utils::telegram_stats;
use tearbot_common::xeon::Xeon;
#[cfg(feature = "tip-bot-module")]
use tip_bot::TipBotModule;
use tracing::info;
use tracing_journald::{Priority, PriorityMappings};
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
#[cfg(feature = "trading-bot-module")]
use trading_bot::TradingBotModule;
#[cfg(feature = "utilities-module")]
use utilities::UtilitiesModule;
#[cfg(feature = "wallet-tracking")]
use wallet_tracking::WalletTrackingModule;

fn main() -> Result<(), anyhow::Error> {
    dotenvy::dotenv().ok();
    init_logger()?;

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Failed to install AWS LC provider");

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(10 * 1024 * 1024) // 🤡
        .build()
        .unwrap()
        .block_on(async {
            let db = get_db().await?;
            let xeon = Xeon::new(db.clone()).await?;

            let base: Url = if let Ok(url) = std::env::var("TELEGRAM_API_URL") {
                url.parse().unwrap()
            } else if cfg!(not(debug_assertions))
                || reqwest::get("http://localhost:5555").await.is_err()
            {
                "https://api.telegram.org".parse().unwrap()
            } else {
                "http://localhost:5555".parse().unwrap()
            };

            telegram_stats::start();
            if let Ok(main_bot_token) = std::env::var("MAIN_TOKEN") {
                let main_bot = BotData::new(
                    CacheMe::new(
                        Bot::with_client(
                            main_bot_token,
                            tearbot_common::teloxide::net::default_reqwest_settings()
                                .timeout(Duration::from_secs(30))
                                .build()
                                .unwrap(),
                        )
                        .set_api_url(base.clone())
                        .throttle(Limits {
                            messages_per_sec_overall: 1000, // just to increase queue size
                            ..Limits::default()
                        }),
                    ),
                    BotType::Main,
                    xeon.arc_clone_state(),
                )
                .await?;
                xeon.state().add_bot(main_bot).await?;

                #[cfg(any(feature = "xeon", feature = "tear", feature = "int"))]
                xeon.state()
                    .add_bot_module(HubModule::new(xeon.arc_clone_state()).await)
                    .await;
                #[cfg(feature = "explorer-module")]
                xeon.state().add_bot_module(ExplorerModule).await;
                #[cfg(feature = "utilities-module")]
                xeon.state()
                    .add_bot_module(UtilitiesModule::new(xeon.arc_clone_state()))
                    .await;

                #[cfg(feature = "nft-buybot-module")]
                {
                    let nft_buybot_module =
                        Arc::new(NftBuybotModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<NftBuybotModule>(Arc::clone(&nft_buybot_module))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<NftBuybotModule>(Arc::clone(
                            &nft_buybot_module,
                        ))
                        .await;
                }
                #[cfg(feature = "ft-buybot-module")]
                {
                    let ft_buybot_module =
                        Arc::new(FtBuybotModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<FtBuybotModule>(Arc::clone(&ft_buybot_module))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<FtBuybotModule>(Arc::clone(&ft_buybot_module))
                        .await;
                }
                #[cfg(feature = "price-alerts-module")]
                {
                    let price_alerts_module =
                        Arc::new(PriceAlertsModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<PriceAlertsModule>(Arc::clone(&price_alerts_module))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<PriceAlertsModule>(Arc::clone(
                            &price_alerts_module,
                        ))
                        .await;
                }
                #[cfg(feature = "new-tokens-module")]
                {
                    let new_tokens_module =
                        Arc::new(NewTokensModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<NewTokensModule>(Arc::clone(&new_tokens_module))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<NewTokensModule>(Arc::clone(
                            &new_tokens_module,
                        ))
                        .await;
                }
                #[cfg(feature = "new-liquidity-pools-module")]
                {
                    let new_liquidity_pools_module =
                        Arc::new(NewLiquidityPoolsModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<NewLiquidityPoolsModule>(Arc::clone(
                            &new_liquidity_pools_module,
                        ))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<NewLiquidityPoolsModule>(Arc::clone(
                            &new_liquidity_pools_module,
                        ))
                        .await;
                }
                #[cfg(feature = "ai-moderator-module")]
                {
                    let ai_moderator_module =
                        Arc::new(AiModeratorModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<AiModeratorModule>(Arc::clone(&ai_moderator_module))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<AiModeratorModule>(Arc::clone(
                            &ai_moderator_module,
                        ))
                        .await;
                }
                #[cfg(feature = "price-commands-module")]
                {
                    xeon.state()
                        .add_bot_module(PriceCommandsModule::new(xeon.arc_clone_state()).await?)
                        .await;
                }
                #[cfg(feature = "trading-bot-module")]
                {
                    let trading_bot_module =
                        Arc::new(TradingBotModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<TradingBotModule>(Arc::clone(&trading_bot_module))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<TradingBotModule>(Arc::clone(
                            &trading_bot_module,
                        ))
                        .await;
                }
                #[cfg(feature = "wallet-tracking")]
                {
                    let wallet_tracking_module =
                        Arc::new(WalletTrackingModule::new(xeon.arc_clone_state()).await?);
                    xeon.state()
                        .add_bot_module::<WalletTrackingModule>(Arc::clone(&wallet_tracking_module))
                        .await;
                    xeon.state()
                        .add_indexer_event_handler::<WalletTrackingModule>(Arc::clone(
                            &wallet_tracking_module,
                        ))
                        .await;
                }
                #[cfg(feature = "tip-bot-module")]
                {
                    xeon.state()
                        .add_bot_module(TipBotModule::new(xeon.arc_clone_state()).await?)
                        .await;
                }
            }

            xeon.start_tg_bots().await?;

            info!("Starting XEON");

            let mainnet_indexer =
                tearbot_common::indexer_events::start_stream(xeon.arc_clone_state()).await?;
            mainnet_indexer.await?;

            Ok(())
        })
        .inspect_err(|err: &anyhow::Error| tracing::error!("Stopped: {err:?}"))
}

/// Logs to the journal when started by systemd, as that keeps the fields, and to stdout otherwise
fn init_logger() -> Result<(), anyhow::Error> {
    let common_level = if std::env::var("DEBUG").is_ok() {
        "debug"
    } else {
        "info"
    };
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env()?
        .add_directive("near_teach_me=off".parse()?)
        // Logs every trade on NEAR
        .add_directive("trade_indexer=warn".parse()?)
        .add_directive(format!("tearbot_common={common_level}").parse()?)
        .add_directive(format!("ai_moderator={common_level}").parse()?);
    let subscriber = tracing_subscriber::registry().with(filter);
    // A terminal can inherit the variable from the desktop
    if std::env::var("JOURNAL_STREAM").is_ok() && !std::io::stdout().is_terminal() {
        let journal = tracing_journald::layer()?
            .with_field_prefix(None)
            .with_priority_mappings(PriorityMappings {
                info: Priority::Informational,
                debug: Priority::Debug,
                ..PriorityMappings::new()
            });
        subscriber.with(journal).init();
    } else {
        subscriber.with(tracing_subscriber::fmt::layer()).init();
    }
    std::panic::set_hook(Box::new(
        |panic| tracing::error!(backtrace = %Backtrace::force_capture(), "{panic}"),
    ));
    Ok(())
}

async fn get_db() -> Result<Database, anyhow::Error> {
    let client_uri = std::env::var("MONGODB_URI").expect("MONGODB_URI not set");
    let options = ClientOptions::parse(&client_uri).await?;
    let client = Client::with_options(options)?;
    client
        .default_database()
        .ok_or_else(|| anyhow::anyhow!("No default database specified in MONGODB_URI"))
}
