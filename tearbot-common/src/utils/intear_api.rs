use std::collections::HashMap;
use std::time::Duration;

use near_primitives::types::AccountId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::requests::get_reqwest_client;
use super::response_time::SendMeasured;
use super::tokens::WRAP_NEAR;
use crate::near_utils::{FtBalance, dec_format};
use crate::xeon::{TokenInfo, parse_token_info};

pub const INTEAR_API_URL: &str = "https://api.intea.rs";
pub const INTEAR_API_WEBSOCKET_URL: &str = "wss://api.intea.rs/ws";

/// How tokens, trades, balances and the rest come: the column names once, then a row per item
#[derive(Debug, Deserialize)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl Table {
    /// Every row as an object with its columns as keys
    pub fn into_objects<T: DeserializeOwned>(self) -> Result<Vec<T>, serde_json::Error> {
        let Table { columns, rows } = self;
        rows.into_iter()
            .map(|row| {
                serde_json::from_value(Value::Object(columns.iter().cloned().zip(row).collect()))
            })
            .collect()
    }
}

#[derive(Debug, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

/// Where a balance is held
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalanceSource {
    /// Plain NEP-141 balance on the account
    Direct,
    /// Rhea (v2.ref-finance.near) inner balance
    Rhea,
    /// Native NEAR, raw `amount` (storage usage is NOT subtracted)
    Native,
}

#[derive(Debug)]
pub struct UserTokenBalance {
    /// For native NEAR, wrap.near's info with `account_id` `near`
    pub token: TokenInfo,
    pub balance: FtBalance,
    pub source: BalanceSource,
}

/// An account's balances from `sources`, failing if any of them couldn't be read. Cached by the
/// API for about a second, so use RPC for anything that becomes a transaction amount or checks a
/// transaction result. Tokens that [`parse_token_info`] can't parse are left out.
pub async fn get_user_balances(
    account_id: &AccountId,
    sources: &[BalanceSource],
) -> Result<Vec<UserTokenBalance>, anyhow::Error> {
    #[derive(Deserialize)]
    struct Balances {
        balances: Table,
        tokens: Table,
        errors: HashMap<BalanceSource, ApiError>,
    }

    #[derive(Deserialize)]
    struct BalanceRow {
        token: AccountId,
        source: BalanceSource,
        #[serde(with = "dec_format")]
        balance: FtBalance,
    }

    let response: Balances = get_reqwest_client()
        .post(format!("{INTEAR_API_URL}/balances"))
        .json(&serde_json::json!({
            "account": account_id,
            "sources": sources,
            "token_fields": TokenInfo::FIELDS,
        }))
        .timeout(Duration::from_secs(10))
        .send_measured()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if !response.errors.is_empty() {
        anyhow::bail!(
            "Failed to read balances of {account_id}: {:?}",
            response.errors
        );
    }
    let tokens = response
        .tokens
        .into_objects::<serde_json::Map<String, Value>>()?
        .iter()
        .map(|fields| {
            let account_id = AccountId::deserialize(&fields["account_id"])?;
            Ok((account_id, parse_token_info(fields)))
        })
        .collect::<Result<HashMap<_, _>, serde_json::Error>>()?;
    response
        .balances
        .into_objects::<BalanceRow>()?
        .into_iter()
        .filter_map(|row| {
            let token_with_info = if row.source == BalanceSource::Native {
                WRAP_NEAR.parse().unwrap()
            } else {
                row.token.clone()
            };
            let mut token = match tokens.get(&token_with_info) {
                Some(Some(token)) => token.clone(),
                Some(None) => return None,
                None => return Some(Err(anyhow::anyhow!("No token info for {token_with_info}"))),
            };
            token.account_id = row.token;
            Some(Ok(UserTokenBalance {
                token,
                balance: row.balance,
                source: row.source,
            }))
        })
        .collect()
}
