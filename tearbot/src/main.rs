mod modules;

#[allow(unused_imports)]
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "ai-moderator-module")]
use ai_moderator::AiModeratorModule;
#[cfg(feature = "explorer-module")]
use explorer::ExplorerModule;
#[cfg(feature = "ft-buybot-module")]
use ft_buybot::FtBuybotModule;
use log::info;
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
use tearbot_common::xeon::Xeon;
#[cfg(feature = "tip-bot-module")]
use tip_bot::TipBotModule;
#[cfg(feature = "trading-bot-module")]
use trading_bot::TradingBotModule;
#[cfg(feature = "utilities-module")]
use utilities::UtilitiesModule;
#[cfg(feature = "wallet-tracking")]
use wallet_tracking::WalletTrackingModule;

fn main() -> Result<(), anyhow::Error> {
    dotenvy::dotenv().ok();
    simple_logger::SimpleLogger::new()
        .with_level(log::LevelFilter::Info)
        .with_module_level("near_teach_me", log::LevelFilter::Off)
        .with_module_level(
            "tearbot_common",
            if std::env::var("DEBUG").is_ok() {
                log::LevelFilter::Debug
            } else {
                log::LevelFilter::Info
            },
        )
        .with_module_level(
            "ai_moderator",
            if std::env::var("DEBUG").is_ok() {
                log::LevelFilter::Debug
            } else {
                log::LevelFilter::Info
            },
        )
        .env()
        .init()?;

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
}

async fn get_db() -> Result<Database, anyhow::Error> {
    let client_uri = std::env::var("MONGODB_URI").expect("MONGODB_URI not set");
    let options = ClientOptions::parse(&client_uri).await?;
    let client = Client::with_options(options)?;
    client
        .default_database()
        .ok_or_else(|| anyhow::anyhow!("No default database specified in MONGODB_URI"))
}
