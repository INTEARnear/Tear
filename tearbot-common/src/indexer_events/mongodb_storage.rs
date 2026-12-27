use std::error::Error;

use async_trait::async_trait;
use futures_util::future::try_join_all;
use inindexer::storage::{BlockCommit, IndexerStorage, SavedState};
use inindexer::transaction_trees::TransactionTree;
use mongodb::{Collection, Database};
use near_primitives::hash::CryptoHash;
use near_primitives::types::{AccountId, BlockHeight};
use new_token_indexer::new_nep141::HandledNep141TokensStorage;
use new_token_indexer::new_nep171::HandledNep171TokensStorage;
use serde::Deserialize;

use crate::utils::store::PersistentCachedStore;

/// Transaction trees and the last processed block of the indexer of one network.
///
/// MongoDB only has multi-document transactions on replica sets, so the progress is what commits a
/// block: changed trees are saved before it, and finished ones are removed after it.
/// [`IndexerStorage::load`] takes out the receipts of a block that wasn't committed, and removes the
/// finished trees that a crash left.
#[derive(Debug)]
pub struct MongodbIndexerStorage {
    /// As JSON, since BSON has no u128
    trees: PersistentCachedStore<CryptoHash, String>,
    /// Has one document
    progress: Collection<Progress>,
}

#[derive(Debug, Default, Deserialize)]
struct Progress {
    last_block: Option<BlockHeight>,
    last_processed_block: Option<BlockHeight>,
    /// Trees that the last block finished
    finished: Vec<CryptoHash>,
}

impl MongodbIndexerStorage {
    pub async fn new(db: Database, network: &str) -> Result<Self, anyhow::Error> {
        Ok(Self {
            progress: db.collection(&format!("{network}_indexer_progress")),
            trees: PersistentCachedStore::new(db, &format!("{network}_transaction_trees")).await?,
        })
    }
}

#[async_trait]
impl IndexerStorage for MongodbIndexerStorage {
    async fn load(&mut self) -> Result<SavedState, Box<dyn Error + Send + Sync>> {
        let Progress {
            last_block,
            last_processed_block,
            finished,
        } = self
            .progress
            .find_one(bson::doc! {})
            .await?
            .unwrap_or_default();
        self.trees.delete_many(finished).await?;
        let mut trees = self
            .trees
            .values()
            .await?
            .map(|tree| serde_json::from_str(tree.value()))
            .collect::<Result<Vec<TransactionTree>, _>>()?;
        for tree in trees.iter_mut() {
            tree.receipts
                .retain(|receipt| Some(receipt.block_height) <= last_block);
        }
        Ok(SavedState {
            trees,
            last_block,
            last_processed_block,
        })
    }

    async fn commit(
        &mut self,
        commit: BlockCommit<'_>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        try_join_all(commit.changed.iter().map(async |tree| {
            self.trees
                .insert_or_update(
                    tree.transaction.outcome.execution_outcome.id,
                    serde_json::to_string(tree)?,
                )
                .await
        }))
        .await?;

        let block_height = i64::try_from(commit.block_height)?;
        let mut progress = bson::doc! {
            "last_block": block_height,
            "finished": bson::to_bson(commit.finished)?,
        };
        if commit.processed {
            progress.insert("last_processed_block", block_height);
        }
        self.progress
            .update_one(bson::doc! {}, bson::doc! { "$set": progress })
            .upsert(true)
            .await?;

        self.trees
            .delete_many(commit.finished.iter().copied())
            .await?;
        Ok(())
    }
}

#[async_trait]
impl HandledNep141TokensStorage for PersistentCachedStore<AccountId, ()> {
    async fn is_already_indexed(&self, account_id: &AccountId) -> bool {
        self.contains_key(account_id)
            .await
            .expect("Failed to check if the token is known")
    }

    async fn mark_handled(&self, account_id: AccountId) {
        self.insert_or_update(account_id, ())
            .await
            .expect("Failed to save the known token");
    }
}

#[async_trait]
impl HandledNep171TokensStorage for PersistentCachedStore<AccountId, ()> {
    async fn is_already_indexed(&self, account_id: &AccountId) -> bool {
        self.contains_key(account_id)
            .await
            .expect("Failed to check if the NFT is known")
    }

    async fn mark_handled(&self, account_id: AccountId) {
        self.insert_or_update(account_id, ())
            .await
            .expect("Failed to save the known NFT");
    }
}
