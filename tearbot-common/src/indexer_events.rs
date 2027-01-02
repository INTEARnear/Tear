#![allow(unused_imports)]
use async_trait::async_trait;

use intear_events::events::ft::ft_transfer::FtTransferEvent;
use intear_events::events::trade::liquidity_pool::LiquidityPoolEvent;
use intear_events::events::transactions::tx_transaction::TxTransactionEvent;
use intear_events::events::{
    log::{log_nep297::LogNep297Event, log_text::LogTextEvent},
    newcontract::nep141::NewContractNep141Event,
    nft::{nft_burn::NftBurnEvent, nft_mint::NftMintEvent, nft_transfer::NftTransferEvent},
    price::price_token::PriceTokenEvent,
    trade::{trade_pool_change::TradePoolChangeEvent, trade_swap::TradeSwapEvent},
};
use near_primitives::hash::CryptoHash;
use near_primitives::types::BlockHeight;
use tracing::Instrument;

use crate::utils::response_time::{self, Kind};
use crate::xeon::XeonBotModule;

mod inindexer_backend;
mod mongodb_storage;

/// Returns the task of the mainnet indexer, which only finishes if it fails
pub async fn start_stream(
    state: std::sync::Arc<crate::xeon::XeonState>,
) -> Result<tokio::task::JoinHandle<()>, anyhow::Error> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1000);
    let mainnet_indexer = inindexer_backend::start_indexers(tx, state.db()).await?;

    tokio::spawn(async move {
        let status_ping_url = std::env::var("STATUS_PING_URL").ok();
        if status_ping_url.is_none() && !cfg!(debug_assertions) {
            tracing::warn!(
                "STATUS_PING_URL not set in release mode, status pings will not be sent"
            );
        }
        let mut last_ping = std::time::Instant::now();
        let mut last_delay_warning = None;

        const STATS_FREQUENCY: std::time::Duration = std::time::Duration::from_secs(60);
        let mut stats_timer = tokio::time::interval_at(
            tokio::time::Instant::now() + STATS_FREQUENCY,
            STATS_FREQUENCY,
        );
        stats_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut events_handled = 0u64;
        let mut newest_block = None;
        let mut newest_price_timestamp = None;
        let mut slowest_handler = None;

        loop {
            let event = tokio::select! {
                event = rx.recv() => event,
                _ = stats_timer.tick() => {
                    let (block, block_timestamp) = newest_block.unzip();
                    let (slowest_module, slowest_elapsed) = slowest_handler.take().unzip();
                    let milliseconds_since = |timestamp: chrono::DateTime<chrono::Utc>| {
                        (chrono::Utc::now() - timestamp).num_milliseconds()
                    };
                    tracing::info!(
                        block,
                        events = events_handled,
                        behind_ms = block_timestamp.map(milliseconds_since),
                        price_age_ms = newest_price_timestamp.map(milliseconds_since),
                        slowest_module,
                        slowest_ms = slowest_elapsed
                            .map(|elapsed: std::time::Duration| elapsed.as_millis() as u64),
                        "Handled {events_handled} events in the last minute"
                    );
                    events_handled = 0;
                    continue;
                }
            };
            let Some(event) = event else {
                break;
            };
            events_handled += 1;
            match event.block_height() {
                Some(block) => newest_block = Some((block, event.get_timestamp())),
                None => newest_price_timestamp = Some(event.get_timestamp()),
            }

            const DELAY_WARNING_THRESHOLD: chrono::TimeDelta = chrono::TimeDelta::seconds(60);
            const DELAY_WARNING_FREQUENCY: std::time::Duration = std::time::Duration::from_secs(60);
            let delay = chrono::Utc::now() - event.get_timestamp();
            if delay > DELAY_WARNING_THRESHOLD
                && last_delay_warning.is_none_or(|warning: std::time::Instant| {
                    warning.elapsed() > DELAY_WARNING_FREQUENCY
                })
                && !cfg!(debug_assertions)
            {
                tracing::warn!("Events are {} seconds behind", delay.num_seconds());
                last_delay_warning = Some(std::time::Instant::now());
            }
            const PING_FREQUENCY: std::time::Duration = std::time::Duration::from_secs(30);
            if last_ping.elapsed() > PING_FREQUENCY {
                if let Some(url) = &status_ping_url {
                    if let Err(e) = crate::utils::requests::get_reqwest_client()
                        .post(url)
                        .send()
                        .await
                    {
                        tracing::error!("Failed to ping status url: {}", e.without_url());
                    }
                }
                last_ping = std::time::Instant::now();
            }

            let event_age = (chrono::Utc::now() - event.get_timestamp())
                .to_std()
                .unwrap_or_default();
            for handler in state.indexer_event_handlers().await.iter() {
                let now = std::time::Instant::now();
                tracing::debug!(target: "indexer_events", "Handling event {event:?}");
                let span = tracing::info_span!(
                    "event",
                    module = handler.name(),
                    event_tx = event.transaction_id().map(tracing::field::display),
                );
                let handle_event = response_time::measure(
                    Kind::Alert,
                    handler.name(),
                    now - event_age,
                    "Blockchain and indexer",
                    handler.handle_event(&event),
                );
                if let Err(err) = handle_event.instrument(span).await {
                    tracing::error!(
                        module = handler.name(),
                        "Failed to handle an event: {err:?}, {event:?}"
                    );
                }
                tracing::debug!(target: "indexer_events", "Event Handled");
                let elapsed = now.elapsed();
                if slowest_handler.is_none_or(|(_, slowest)| elapsed > slowest) {
                    slowest_handler = Some((handler.name(), elapsed));
                }
                const HANDLER_WARNING_THRESHOLD: std::time::Duration =
                    std::time::Duration::from_secs(1);
                if elapsed > HANDLER_WARNING_THRESHOLD {
                    tracing::warn!(
                        module = handler.name(),
                        "Took {elapsed:?} to handle {event:?}"
                    );
                }
            }
        }
    });
    Ok(mainnet_indexer)
}

#[derive(Debug)]
pub enum IndexerEvent {
    NftMint(NftMintEvent),
    NftTransfer(NftTransferEvent),
    NftBurn(NftBurnEvent),
    TradeSwap(TradeSwapEvent),
    PriceToken(PriceTokenEvent),
    NewContractNep141(NewContractNep141Event),
    TradePoolChange(TradePoolChangeEvent),
    LogText(LogTextEvent),
    LogNep297(LogNep297Event),
    LiquidityPool(LiquidityPoolEvent),
    FtTransfer(FtTransferEvent),
    TxTransaction(TxTransactionEvent),
}

impl IndexerEvent {
    pub fn get_timestamp(&self) -> chrono::DateTime<chrono::Utc> {
        let nanosec = match self {
            IndexerEvent::NftMint(event) => event.block_timestamp_nanosec,
            IndexerEvent::NftTransfer(event) => event.block_timestamp_nanosec,
            IndexerEvent::NftBurn(event) => event.block_timestamp_nanosec,
            IndexerEvent::TradeSwap(event) => event.block_timestamp_nanosec,
            IndexerEvent::PriceToken(event) => event.timestamp_nanosec,
            IndexerEvent::NewContractNep141(event) => event.block_timestamp_nanosec,
            IndexerEvent::TradePoolChange(event) => event.block_timestamp_nanosec,
            IndexerEvent::LogText(event) => event.block_timestamp_nanosec,
            IndexerEvent::LogNep297(event) => event.block_timestamp_nanosec,
            IndexerEvent::LiquidityPool(event) => event.block_timestamp_nanosec,
            IndexerEvent::FtTransfer(event) => event.block_timestamp_nanosec,
            IndexerEvent::TxTransaction(event) => event.block_timestamp_nanosec,
        };
        chrono::DateTime::from_timestamp_nanos(nanosec as i64)
    }

    /// `None` for prices, which aren't from a block
    pub fn block_height(&self) -> Option<BlockHeight> {
        match self {
            IndexerEvent::NftMint(event) => Some(event.block_height),
            IndexerEvent::NftTransfer(event) => Some(event.block_height),
            IndexerEvent::NftBurn(event) => Some(event.block_height),
            IndexerEvent::TradeSwap(event) => Some(event.block_height),
            IndexerEvent::PriceToken(_) => None,
            IndexerEvent::NewContractNep141(event) => Some(event.block_height),
            IndexerEvent::TradePoolChange(event) => Some(event.block_height),
            IndexerEvent::LogText(event) => Some(event.block_height),
            IndexerEvent::LogNep297(event) => Some(event.block_height),
            IndexerEvent::LiquidityPool(event) => Some(event.block_height),
            IndexerEvent::FtTransfer(event) => Some(event.block_height),
            IndexerEvent::TxTransaction(event) => Some(event.block_height),
        }
    }

    pub fn transaction_id(&self) -> Option<CryptoHash> {
        match self {
            IndexerEvent::NftMint(event) => Some(event.transaction_id),
            IndexerEvent::NftTransfer(event) => Some(event.transaction_id),
            IndexerEvent::NftBurn(event) => Some(event.transaction_id),
            IndexerEvent::TradeSwap(event) => Some(event.transaction_id),
            IndexerEvent::PriceToken(_) => None,
            IndexerEvent::NewContractNep141(event) => Some(event.transaction_id),
            IndexerEvent::TradePoolChange(_) => None,
            IndexerEvent::LogText(event) => Some(event.transaction_id),
            IndexerEvent::LogNep297(event) => Some(event.transaction_id),
            IndexerEvent::LiquidityPool(event) => Some(event.transaction_id),
            IndexerEvent::FtTransfer(event) => Some(event.transaction_id),
            IndexerEvent::TxTransaction(event) => Some(event.transaction_id),
        }
    }
}

#[async_trait]
pub trait IndexerEventHandler: XeonBotModule {
    async fn handle_event(&self, event: &IndexerEvent) -> Result<(), anyhow::Error>;
}
