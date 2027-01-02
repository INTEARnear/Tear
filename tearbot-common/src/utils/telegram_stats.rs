use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use teloxide::RequestError;
use teloxide::net::{FinishedRequest, ON_FINISHED_REQUEST};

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

struct ExpectedAnswer {
    update_received_at: Instant,
    telegram: Duration,
    teloxide: Duration,
}

tokio::task_local! {
    /// `None` when it's already answered
    static EXPECTED_ANSWER: Arc<Mutex<Option<ExpectedAnswer>>>;
}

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

/// Logs how long it took from receiving an update to the first message that `handler` sends or edits
pub async fn measure_answer(update_received_at: Instant, handler: impl Future<Output = ()>) {
    let expected_answer = ExpectedAnswer {
        update_received_at,
        telegram: Duration::ZERO,
        // Until now, it was passed from one task to another
        teloxide: update_received_at.elapsed(),
    };
    EXPECTED_ANSWER
        .scope(Arc::new(Mutex::new(Some(expected_answer))), handler)
        .await;
}

/// For a part of a handler that runs as another task
pub fn keep_expected_answer<F: Future>(task: F) -> impl Future<Output = F::Output> {
    let expected_answer = EXPECTED_ANSWER.try_with(Arc::clone).unwrap_or_default();
    EXPECTED_ANSWER.scope(expected_answer, task)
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

    // Most requests aren't sent because of a user
    let _ = EXPECTED_ANSWER.try_with(|expected_answer| {
        let mut expected_answer = expected_answer.lock().unwrap();
        let Some(answer) = &mut *expected_answer else {
            return;
        };
        answer.telegram += request.telegram;
        answer.teloxide += teloxide;
        if request.error.is_none() && is_answer(request.method) {
            let answer_ms = answer.update_received_at.elapsed().as_millis() as u64;
            tracing::info!(
                answer_ms,
                telegram_ms = answer.telegram.as_millis() as u64,
                teloxide_ms = answer.teloxide.as_millis() as u64,
                "Answered after {answer_ms} ms"
            );
            *expected_answer = None;
        }
    });
}

fn is_answer(method: &str) -> bool {
    method.starts_with("Edit")
        || method.starts_with("Send") && method != "SendChatAction"
        || method == "AnswerInlineQuery"
}
