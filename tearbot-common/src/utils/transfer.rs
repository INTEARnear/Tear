use std::{fmt::Display, sync::Arc, time::Duration};

use near_api::{
    NetworkConfig, Transaction,
    advanced::{ExecuteSignedTransaction, TransactionableOrSigned},
    errors::{ExecuteTransactionError, RetryError, SendRequestError},
    types::{
        TxExecutionStatus,
        transaction::result::{TransactionResult, TransactionResultError},
    },
};
use near_openapi_types::RpcTransactionError;

use super::rpc::rpc;

#[derive(Debug)]
pub enum TransferError {
    /// The money is still in the account it was sent from
    NotSent(anyhow::Error),
    /// The transfer may have happened, or can still happen, so sending it again could pay twice
    Unknown(anyhow::Error),
}

impl Display for TransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(err) => write!(f, "Not sent: {err}"),
            Self::Unknown(err) => write!(f, "Not known if sent: {err}"),
        }
    }
}

impl std::error::Error for TransferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotSent(err) | Self::Unknown(err) => Some(err.as_ref()),
        }
    }
}

impl From<TransactionResultError> for TransferError {
    fn from(err: TransactionResultError) -> Self {
        let error = anyhow::anyhow!("{err}");
        match err {
            TransactionResultError::Failure(_) => Self::NotSent(error),
            TransactionResultError::Pending(_) => Self::Unknown(error),
        }
    }
}

/// Each RPC is tried separately, because an RPC that is behind can reject a transaction that another one
/// has already accepted, and near-api only returns the last error.
pub async fn send_transfer(
    transaction: ExecuteSignedTransaction,
    network: &NetworkConfig,
) -> Result<TransactionResult, TransferError> {
    let transaction = transaction
        .presign_with(network)
        .await
        .map_err(|err| TransferError::NotSent(err.into()))?;
    let TransactionableOrSigned::Signed((signed, _)) = transaction.transaction else {
        unreachable!("Presigned transaction must be signed");
    };
    let hash = signed.get_hash();
    let sender = signed.transaction.signer_id().clone();
    let receiver = signed.transaction.receiver_id().clone();

    let mut errors = Vec::new();
    for endpoint in &network.rpc_endpoints {
        let single_try = NetworkConfig {
            rpc_endpoints: vec![endpoint.clone().with_retries(1)],
            ..network.clone()
        };
        let result = ExecuteSignedTransaction {
            transaction: TransactionableOrSigned::Signed((
                signed.clone(),
                Box::new(Transaction::construct(sender.clone(), receiver.clone())),
            )),
            signer: Arc::clone(&transaction.signer),
            wait_until: TxExecutionStatus::ExecutedOptimistic,
        }
        .send_to(&single_try)
        .await;
        match result {
            Ok(result) => return Ok(result),
            Err(err) => {
                let was_rejected = matches!(
                    err,
                    ExecuteTransactionError::TransactionError(RetryError::Critical(
                        SendRequestError::ServerError(RpcTransactionError::InvalidTransaction(_))
                    ))
                );
                if was_rejected && errors.is_empty() {
                    return Err(TransferError::NotSent(err.into()));
                }
                errors.push(err);
            }
        }
    }

    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let is_in_block = rpc::<_, serde_json::Value>(serde_json::json!({
            "jsonrpc": "2.0",
            "id": "dontcare",
            "method": "tx",
            "params": {
                "sender_account_id": sender,
                "tx_hash": hash.to_string(),
                "wait_until": "NONE",
            }
        }))
        .await
        .is_ok();
        if is_in_block {
            return Transaction::status(sender, hash)
                .fetch_from(network)
                .await
                .map(|result| TransactionResult::Full(Box::new(result)))
                .map_err(|err| TransferError::Unknown(err.into()));
        }
    }
    Err(TransferError::Unknown(anyhow::anyhow!(
        "Transaction {hash}: {errors:?}"
    )))
}
