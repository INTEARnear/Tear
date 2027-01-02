use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use teloxide::RequestError;
use teloxide::net::{FinishedRequest, ON_FINISHED_REQUEST};

use crate::utils::response_time;

#[derive(Default)]
struct MethodStats {
    requests: u64,
    failed: u64,
    rate_limited: u64,
    telegram: Duration,
    teloxide: Duration,
}

static REQUESTS_BY_METHOD: LazyLock<Mutex<HashMap<&'static str, MethodStats>>> =
    LazyLock::new(Default::default);

pub fn start() {
    ON_FINISHED_REQUEST
        .set(record_request)
        .expect("Telegram requests are already measured");
    tokio::spawn(async {
        const STATS_FREQUENCY: Duration = Duration::from_secs(60);
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + STATS_FREQUENCY,
            STATS_FREQUENCY,
        );
        loop {
            interval.tick().await;
            let requests_by_method = std::mem::take(&mut *REQUESTS_BY_METHOD.lock().unwrap());
            for (method, stats) in requests_by_method {
                tracing::info!(
                    method,
                    requests = stats.requests,
                    failed = stats.failed,
                    rate_limited = stats.rate_limited,
                    telegram_ms = stats.telegram.as_millis() as u64,
                    teloxide_ms = stats.teloxide.as_millis() as u64,
                    "Sent {} {method} requests in the last minute",
                    stats.requests
                );
            }
        }
    });
}

fn record_request(request: FinishedRequest<'_>) {
    // Waits until there's an update
    if request.method == "GetUpdates" {
        return;
    }
    let teloxide = request.total.saturating_sub(request.telegram);

    {
        let mut requests_by_method = REQUESTS_BY_METHOD.lock().unwrap();
        let stats = requests_by_method.entry(request.method).or_default();
        stats.requests += 1;
        stats.telegram += request.telegram;
        stats.teloxide += teloxide;
        match request.error {
            // Sent again later
            Some(RequestError::RetryAfter(_)) => stats.rate_limited += 1,
            Some(_) => stats.failed += 1,
            None => {}
        }
    }

    response_time::record_telegram_request(&request);
}
