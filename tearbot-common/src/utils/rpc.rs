use crate::near_utils::{FtBalance, dec_format};
use base64::{Engine, prelude::BASE64_STANDARD};
use cached::proc_macro::cached;
use near_primitives::account::id::{AccountIdRef, AccountType};
use near_primitives::types::BlockId;
use near_primitives::{
    hash::CryptoHash,
    types::{AccountId, BlockHeight},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::requests::get_reqwest_client;
use super::response_time::{Part, SendMeasured, rpc_step_name, step};

pub const RPC_URLS: &[&str] = &[
    "https://rpc.intea.rs",
    "https://rpc.shitzuapes.xyz",
    "https://free.rpc.fastnear.com",
];

macro_rules! try_rpc {
    (|$rpc_url: ident| $body: block) => {{
        let mut rpc_urls = RPC_URLS.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        if let Ok(additional_rpc_urls) = ::std::env::var("RPC_URL") {
            rpc_urls = [
                additional_rpc_urls
                    .split(',')
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
                rpc_urls,
            ]
            .concat();
        }
        let mut i = 0;
        loop {
            let result: ::std::result::Result<_, _> = async {
                let $rpc_url = &rpc_urls[i];
                let res = $body;
                res
            }
            .await;
            match result {
                ::std::result::Result::Ok(res) => break ::std::result::Result::Ok(res),
                ::std::result::Result::Err(err) => {
                    if i >= rpc_urls.len() - 1 {
                        break ::std::result::Result::Err(err);
                    }
                    i += 1;
                }
            }
        }
    }};
}

pub async fn rpc<I: Serialize, O: DeserializeOwned>(data: I) -> Result<O, anyhow::Error> {
    let name = rpc_step_name(&serde_json::to_value(&data)?);
    try_rpc!(|rpc_url| {
        let response = step(Part::Rpc, name.clone(), async {
            get_reqwest_client()
                .post(rpc_url)
                .json(&data)
                .send()
                .await?
                .json::<serde_json::Value>()
                .await
        })
        .await?;
        match serde_json::from_value::<RpcResponse<O>>(response.clone()) {
            Ok(v) => Ok(v.result),
            Err(_) => {
                return Err(anyhow::anyhow!("RPC error: {response:?}"));
            }
        }
    })
}

#[derive(Deserialize, Debug)]
pub struct RpcResponse<T> {
    #[allow(dead_code)]
    id: Option<String>,
    #[allow(dead_code)]
    jsonrpc: String,
    pub result: T,
}

#[derive(Deserialize, Debug)]
struct RpcResponseCallFunctionView {
    #[serde(deserialize_with = "from_bytes")]
    result: String,
    #[allow(dead_code)]
    logs: Vec<String>,
    #[allow(dead_code)]
    block_height: u128,
    #[allow(dead_code)]
    block_hash: CryptoHash,
}

fn from_bytes<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let bytes = Vec::<u8>::deserialize(deserializer)?;
    String::from_utf8(bytes).map_err(|_| serde::de::Error::custom("Invalid UTF-8 result array"))
}

async fn _internal_view(
    contract_id: &str,
    method_name: &str,
    args: &str,
) -> Result<serde_json::Value, anyhow::Error> {
    let response = rpc::<_, serde_json::Value>(serde_json::json!({
        "jsonrpc": "2.0",
        "id": "dontcare",
        "method": "query",
        "params": {
            "request_type": "call_function",
            "finality": "optimistic",
            "account_id": contract_id,
            "method_name": method_name,
            "args_base64": BASE64_STANDARD.encode(args.as_bytes()),
        }
    }))
    .await?;
    let response = match serde_json::from_value::<RpcResponseCallFunctionView>(response.clone()) {
        Ok(v) => v,
        Err(_) => {
            return Err(anyhow::anyhow!("RPC view error: {response:?}"));
        }
    };
    Ok(serde_json::from_str(&response.result)?)
}

pub async fn view_at<O: DeserializeOwned>(
    contract_id: &AccountIdRef,
    method_name: &str,
    args: impl Serialize,
    block_id: BlockId,
) -> Result<O, anyhow::Error> {
    let response = rpc::<_, serde_json::Value>(serde_json::json!({
        "jsonrpc": "2.0",
        "id": "dontcare",
        "method": "query",
        "params": {
            "request_type": "call_function",
            "block_id": block_id,
            "account_id": contract_id,
            "method_name": method_name,
            "args_base64": BASE64_STANDARD.encode(serde_json::to_vec(&args)?),
        }
    }))
    .await?;
    let response = match serde_json::from_value::<RpcResponseCallFunctionView>(response.clone()) {
        Ok(v) => v,
        Err(_) => {
            return Err(anyhow::anyhow!("RPC view error: {response:?}"));
        }
    };
    Ok(serde_json::from_str(&response.result)?)
}

#[cached(time = 30, result = true, size = 1000)]
async fn _internal_view_cached_30s(
    contract_id: String,
    method_name: String,
    args: String,
) -> Result<serde_json::Value, anyhow::Error> {
    _internal_view(&contract_id, &method_name, &args).await
}

#[cached(time = 300, result = true, size = 1000)]
async fn _internal_view_cached_5m(
    contract_id: String,
    method_name: String,
    args: String,
) -> Result<serde_json::Value, anyhow::Error> {
    _internal_view(&contract_id, &method_name, &args).await
}

#[cached(time = 3600, result = true, size = 1000)]
async fn _internal_view_cached_1h(
    contract_id: String,
    method_name: String,
    args: String,
) -> Result<serde_json::Value, anyhow::Error> {
    _internal_view(&contract_id, &method_name, &args).await
}

#[cached(time = 604800, result = true, size = 100000)]
async fn _internal_view_cached_7d(
    contract_id: String,
    method_name: String,
    args: String,
) -> Result<serde_json::Value, anyhow::Error> {
    _internal_view(&contract_id, &method_name, &args).await
}

pub async fn view_cached_30s<I: Serialize, O: DeserializeOwned>(
    contract_id: impl AsRef<str>,
    method_name: impl AsRef<str>,
    args: I,
) -> Result<O, anyhow::Error> {
    let contract_id = contract_id.as_ref().to_string();
    let method_name = method_name.as_ref().to_string();
    let args = serde_json::to_string(&args)?;
    let res = _internal_view_cached_30s(contract_id, method_name, args).await;
    Ok(serde_json::from_value(res?)?)
}

pub async fn view_cached_5m<I: Serialize, O: DeserializeOwned>(
    contract_id: impl AsRef<str>,
    method_name: impl AsRef<str>,
    args: I,
) -> Result<O, anyhow::Error> {
    let contract_id = contract_id.as_ref().to_string();
    let method_name = method_name.as_ref().to_string();
    let args = serde_json::to_string(&args)?;
    let res = _internal_view_cached_5m(contract_id, method_name, args).await;
    Ok(serde_json::from_value(res?)?)
}

pub async fn view_cached_1h<I: Serialize, O: DeserializeOwned>(
    contract_id: impl AsRef<str>,
    method_name: impl AsRef<str>,
    args: I,
) -> Result<O, anyhow::Error> {
    let contract_id = contract_id.as_ref().to_string();
    let method_name = method_name.as_ref().to_string();
    let args = serde_json::to_string(&args)?;
    let res = _internal_view_cached_1h(contract_id, method_name, args).await;
    Ok(serde_json::from_value(res?)?)
}

pub async fn view_cached_7d<I: Serialize, O: DeserializeOwned>(
    contract_id: impl AsRef<str>,
    method_name: impl AsRef<str>,
    args: I,
) -> Result<O, anyhow::Error> {
    let contract_id = contract_id.as_ref().to_string();
    let method_name = method_name.as_ref().to_string();
    let args = serde_json::to_string(&args)?;
    let res = _internal_view_cached_7d(contract_id, method_name, args).await;
    Ok(serde_json::from_value(res?)?)
}

pub async fn view_not_cached<I: Serialize, O: DeserializeOwned>(
    contract_id: impl AsRef<str>,
    method_name: impl AsRef<str>,
    args: I,
) -> Result<O, anyhow::Error> {
    let contract_id = contract_id.as_ref().to_string();
    let method_name = method_name.as_ref().to_string();
    let args = serde_json::to_string(&args)?;
    let res = _internal_view(&contract_id, &method_name, &args).await;
    Ok(serde_json::from_value(res?)?)
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AccountInfo {
    #[serde(with = "dec_format")]
    pub amount: FtBalance,
    #[serde(with = "dec_format")]
    pub locked: FtBalance,
    pub code_hash: CryptoHash,
    pub storage_usage: u64,
    pub storage_paid_at: BlockHeight,
    pub block_height: BlockHeight,
    pub block_hash: CryptoHash,
}

pub async fn view_account_not_cached(account_id: &AccountId) -> Result<AccountInfo, anyhow::Error> {
    let response = rpc::<_, AccountInfo>(serde_json::json!({
        "jsonrpc": "2.0",
        "id": "dontcare",
        "method": "query",
        "params": {
            "request_type": "view_account",
            "finality": "optimistic",
            "account_id": account_id,
        }
    }))
    .await?;
    Ok(response)
}

// If I pass `&AccountId`, it won't compile, probably a bug in `cached` macro
#[cached(time = 30, result = true, size = 1000)]
pub async fn view_account_cached_30s(account_id: AccountId) -> Result<AccountInfo, anyhow::Error> {
    view_account_not_cached(&account_id).await
}

#[cached(time = 300, result = true, size = 1000)]
pub async fn view_account_cached_5m(account_id: AccountId) -> Result<AccountInfo, anyhow::Error> {
    view_account_not_cached(&account_id).await
}

#[cached(time = 3600, result = true, size = 1000)]
pub async fn view_account_cached_1h(account_id: AccountId) -> Result<AccountInfo, anyhow::Error> {
    view_account_not_cached(&account_id).await
}

#[cached(time = 99999999999, result = true, size = 1000)]
pub async fn get_tx_by_receipt(receipt_id: CryptoHash) -> Result<CryptoHash, anyhow::Error> {
    #[derive(Deserialize)]
    struct Response {
        receipt: Receipt,
    }

    #[derive(Deserialize)]
    struct Receipt {
        transaction_hash: CryptoHash,
    }

    let response = get_reqwest_client()
        .post("https://tx.main.fastnear.com/v0/receipt")
        .json(&serde_json::json!({ "receipt_id": receipt_id }))
        .send_measured()
        .await?
        .error_for_status()?
        .json::<Response>()
        .await?;
    Ok(response.receipt.transaction_hash)
}

pub async fn account_exists(account_id: &AccountId) -> bool {
    if account_id.get_account_type() == AccountType::NearImplicitAccount {
        return true;
    }
    let info = view_account_not_cached(account_id).await;
    info.is_ok()
}
