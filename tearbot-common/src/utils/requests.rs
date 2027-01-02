use std::time::Duration;

use cached::proc_macro::cached;
use lazy_static::lazy_static;
use serde::de::DeserializeOwned;

use super::response_time::SendMeasured;

lazy_static! {
    static ref CLIENT: reqwest::Client = reqwest::Client::builder()
        .user_agent("Tear Bot")
        .timeout(Duration::from_secs(60))
        .build()
        .expect("Failed to create reqwest client");
}

pub fn get_reqwest_client() -> &'static reqwest::Client {
    &CLIENT
}

async fn _get_internal(uri: &str) -> Result<serde_json::Value, anyhow::Error> {
    Ok(get_reqwest_client()
        .get(uri)
        .send_measured()
        .await?
        .json()
        .await?)
}

#[cached(time = 30, result = true, size = 50)]
async fn _get_cached_30s(uri: String) -> Result<serde_json::Value, anyhow::Error> {
    _get_internal(&uri).await
}

#[cached(time = 300, result = true, size = 50)]
async fn _get_cached_5m(uri: String) -> Result<serde_json::Value, anyhow::Error> {
    _get_internal(&uri).await
}

#[cached(time = 3600, result = true, size = 50)]
async fn _get_cached_1h(uri: String) -> Result<serde_json::Value, anyhow::Error> {
    _get_internal(&uri).await
}

#[cached(time = 86400, result = true, size = 50)]
async fn _get_cached_1d(uri: String) -> Result<serde_json::Value, anyhow::Error> {
    _get_internal(&uri).await
}

pub async fn get_cached_30s<O: DeserializeOwned>(uri: &str) -> Result<O, anyhow::Error> {
    let res = _get_cached_30s(uri.to_string()).await?;
    Ok(serde_json::from_value(res)?)
}

pub async fn get_cached_5m<O: DeserializeOwned>(uri: &str) -> Result<O, anyhow::Error> {
    let res = _get_cached_5m(uri.to_string()).await?;
    Ok(serde_json::from_value(res)?)
}

pub async fn get_cached_1h<O: DeserializeOwned>(uri: &str) -> Result<O, anyhow::Error> {
    let res = _get_cached_1h(uri.to_string()).await?;
    Ok(serde_json::from_value(res)?)
}

pub async fn get_cached_1d<O: DeserializeOwned>(uri: &str) -> Result<O, anyhow::Error> {
    let res = _get_cached_1d(uri.to_string()).await?;
    Ok(serde_json::from_value(res)?)
}

pub async fn get_not_cached<O: DeserializeOwned>(uri: &str) -> Result<O, anyhow::Error> {
    let res = _get_internal(uri).await?;
    Ok(serde_json::from_value(res)?)
}
