use std::{fmt::Display, time::Duration};

use near_kit::{
    Near, SigningNear,
    protocol::Action,
    rpc::{FinalExecutionOutcome, OutcomeError, RetryConfig, RpcError},
    transaction::ExecutedOptimistic,
};
use near_primitives::types::AccountId;

use super::{NEAR_RPC_TRANSPORT, rpc::rpc};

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

impl From<OutcomeError> for TransferError {
    fn from(err: OutcomeError) -> Self {
        match err {
            OutcomeError::ActionFailed(_) | OutcomeError::InvalidTx(_) => Self::NotSent(err.into()),
            _ => Self::Unknown(err.into()),
        }
    }
}

/// Each RPC is tried separately, because an RPC that is behind can reject a transaction that another one
/// has already accepted, and near-kit only returns the last error.
pub async fn send_transfer(
    sender: &SigningNear<ExecutedOptimistic>,
    receiver_id: &AccountId,
    action: Action,
) -> Result<FinalExecutionOutcome, TransferError> {
    let signed = sender
        .sign(receiver_id, vec![action])
        .await
        .map_err(|err| TransferError::NotSent(err.into()))?;
    let hash = signed.get_hash();
    tracing::info!(tx = %hash, "Sending a transaction from {} to {receiver_id}", sender.account_id());

    let mut errors = Vec::new();
    for endpoint in sender.near().rpc().endpoints() {
        let single_try = Near::custom(endpoint.clone(), sender.near().chain_id())
            .transport(NEAR_RPC_TRANSPORT.clone())
            .retry_config(RetryConfig::none())
            .build();
        match single_try.send_signed::<ExecutedOptimistic>(&signed).await {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                let was_rejected = matches!(err, near_kit::Error::InvalidTx(_))
                    || matches!(err.as_rpc(), Some(RpcError::InvalidTxUnparsed { .. }));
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
                "sender_account_id": sender.account_id(),
                "tx_hash": hash.to_string(),
                "wait_until": "NONE",
            }
        }))
        .await
        .is_ok();
        if is_in_block {
            return sender
                .near()
                .tx_status(&hash, sender.account_id())
                .wait_until::<ExecutedOptimistic>()
                .await
                .map_err(|err| TransferError::Unknown(err.into()));
        }
    }
    Err(TransferError::Unknown(anyhow::anyhow!(
        "Transaction {hash}: {errors:?}"
    )))
}
