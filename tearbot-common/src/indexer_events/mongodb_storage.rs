use std::collections::{HashMap, HashSet};
use std::error::Error;

use async_trait::async_trait;
use futures_util::TryStreamExt;
use inindexer::storage::{BlockCommit, IndexerStorage, SavedState};
use inindexer::transaction_trees::TransactionTree;
use mongodb::{Collection, Database};
use near_primitives::hash::CryptoHash;
use near_primitives::types::{AccountId, BlockHeight};
use new_token_indexer::new_nep141::HandledNep141TokensStorage;
use new_token_indexer::new_nep171::HandledNep171TokensStorage;
use serde::{Deserialize, Serialize};

use crate::utils::store::PersistentCachedStore;

/// Transaction trees and the last processed block of the indexer of one network.
///
/// MongoDB only has multi-document transactions on replica sets, so the progress is what commits a
/// block: what the block adds to trees is saved before it, and finished trees are removed after it.
/// [`IndexerStorage::load`] removes what a crash in between leaves.
#[derive(Debug)]
pub struct MongodbIndexerStorage {
    tree_parts: Collection<TreePart>,
    /// Has one document
    progress: Collection<Progress>,
    saved_transactions: HashSet<CryptoHash>,
}

/// A transaction, or a receipt of it that has executed. Not the whole tree, which can be larger
/// than the 16 MB that MongoDB allows for a document.
#[derive(Debug, Serialize, Deserialize)]
struct TreePart {
    transaction: CryptoHash,
    /// `None` for the transaction itself
    receipt_index: Option<u32>,
    /// The block that added it to the tree
    block_height: BlockHeight,
    /// Not BSON, since that has no u128
    json: String,
}

#[derive(Debug, Default, Deserialize)]
struct Progress {
    last_block: Option<BlockHeight>,
    last_processed_block: Option<BlockHeight>,
    /// Trees that the last block finished
    finished: Vec<CryptoHash>,
}

impl MongodbIndexerStorage {
    pub fn new(db: &Database, network: &str) -> Self {
        Self {
            tree_parts: db.collection(&format!("{network}_transaction_tree_parts")),
            progress: db.collection(&format!("{network}_progress")),
            saved_transactions: HashSet::new(),
        }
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
        self.tree_parts
            .delete_many(bson::doc! { "$or": [
                { "block_height": { "$gt": bson::to_bson(&last_block.unwrap_or_default())? } },
                { "transaction": { "$in": bson::to_bson(&finished)? } },
            ] })
            .await?;

        let mut parts = self
            .tree_parts
            .find(bson::doc! {})
            .sort(bson::doc! { "receipt_index": 1 })
            .await?;
        let mut trees = HashMap::<CryptoHash, TransactionTree>::new();
        while let Some(part) = parts.try_next().await? {
            if part.receipt_index.is_none() {
                let tree = TransactionTree {
                    transaction: serde_json::from_str(&part.json)?,
                    receipts: Vec::new(),
                };
                trees.insert(part.transaction, tree);
            } else {
                trees
                    .get_mut(&part.transaction)
                    .ok_or_else(|| format!("Transaction {} isn't saved", part.transaction))?
                    .receipts
                    .push(serde_json::from_str(&part.json)?);
            }
        }
        self.saved_transactions = trees.keys().copied().collect();
        Ok(SavedState {
            trees: trees.into_values().collect(),
            last_block,
            last_processed_block,
        })
    }

    async fn commit(
        &mut self,
        commit: BlockCommit<'_>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut new_parts = Vec::new();
        for tree in commit.changed {
            let transaction = tree.transaction.outcome.execution_outcome.id;
            if self.saved_transactions.insert(transaction) {
                new_parts.push(TreePart {
                    transaction,
                    receipt_index: None,
                    block_height: commit.block_height,
                    json: serde_json::to_string(&tree.transaction)?,
                });
            }
            for (receipt_index, receipt) in (0..).zip(tree.receipts.iter()) {
                if receipt.block_height == commit.block_height {
                    new_parts.push(TreePart {
                        transaction,
                        receipt_index: Some(receipt_index),
                        block_height: commit.block_height,
                        json: serde_json::to_string(receipt)?,
                    });
                }
            }
        }
        if !new_parts.is_empty() {
            self.tree_parts.insert_many(new_parts).await?;
        }

        let block_height = bson::to_bson(&commit.block_height)?;
        let finished = bson::to_bson(commit.finished)?;
        let mut progress = bson::doc! { "last_block": &block_height, "finished": &finished };
        if commit.processed {
            progress.insert("last_processed_block", block_height);
        }
        self.progress
            .update_one(bson::doc! {}, bson::doc! { "$set": progress })
            .upsert(true)
            .await?;

        self.tree_parts
            .delete_many(bson::doc! { "transaction": { "$in": finished } })
            .await?;
        for transaction in commit.finished {
            self.saved_transactions.remove(transaction);
        }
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
