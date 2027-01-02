use std::borrow::Cow;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::{RequestBuilder, Response};
use serde::Serialize;
use teloxide::net::FinishedRequest;
use tracing::Span;

use crate::bot_commands::MessageCommand;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Button,
    /// Of a message that was sent with an inline query
    InlineButton,
    /// Like /trade
    Command,
    /// To a question of the bot, which is the `MessageCommand`
    Reply,
    Text,
    InlineQuery,
    Payment,
    GroupMessage,
    /// Or an automatic trade
    Alert,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Button => "Button",
            Kind::InlineButton => "Inline button",
            Kind::Command => "Command",
            Kind::Reply => "Reply",
            Kind::Text => "Text",
            Kind::InlineQuery => "Inline query",
            Kind::Payment => "Payment",
            Kind::GroupMessage => "Group message",
            Kind::Alert => "Alert",
        }
    }

    /// The bot does nothing about most of them
    fn is_usually_ignored(self) -> bool {
        matches!(self, Kind::GroupMessage | Kind::Alert)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Teloxide,
    Telegram,
    Rpc,
    Database,
    Service,
}

/// The times are since the update was received
struct Step {
    part: Part,
    name: Cow<'static, str>,
    started: Duration,
    ended: Duration,
}

struct Progress {
    kind: Kind,
    command: Cow<'static, str>,
    steps: Vec<Step>,
    /// When each of them was sent or edited
    messages: Vec<Duration>,
    /// Of the module that sent the first message
    span: Span,
}

/// Shared by all tasks that work on it, and logged when the last of them is done
struct ResponseTime {
    received_at: Instant,
    progress: Mutex<Progress>,
}

tokio::task_local! {
    static CURRENT: Option<Arc<ResponseTime>>;
    static PROGRESS_MESSAGE: Option<String>;
}

pub async fn measure<F: Future>(
    kind: Kind,
    command: impl Into<Cow<'static, str>>,
    received_at: Instant,
    first_step: &'static str,
    handler: F,
) -> F::Output {
    let response_time = ResponseTime {
        received_at,
        progress: Mutex::new(Progress {
            kind,
            command: command.into(),
            steps: vec![Step {
                part: Part::Teloxide,
                name: first_step.into(),
                started: Duration::ZERO,
                ended: received_at.elapsed(),
            }],
            messages: vec![],
            span: Span::current(),
        }),
    };
    CURRENT.scope(Some(Arc::new(response_time)), handler).await
}

/// For a part of a handler that runs as another task
pub fn keep_measuring<F: Future>(task: F) -> impl Future<Output = F::Output> {
    CURRENT.scope(CURRENT.try_with(Clone::clone).unwrap_or_default(), task)
}

fn with_current(f: impl FnOnce(&ResponseTime)) {
    let _ = CURRENT.try_with(|current| current.as_deref().map(f));
}

pub fn set_command(command: impl Into<Cow<'static, str>>) {
    with_current(|current| current.progress.lock().unwrap().command = command.into());
}

pub fn set_payment(reference: &impl Debug) {
    with_current(|current| {
        let mut progress = current.progress.lock().unwrap();
        progress.kind = Kind::Payment;
        progress.command = variant_name(reference).into();
    });
}

/// Does nothing for a command like /trade, as it's not a reply, and for the next question
pub fn set_reply_to(question: &MessageCommand) {
    with_current(|current| {
        let mut progress = current.progress.lock().unwrap();
        if matches!(progress.kind, Kind::Text | Kind::GroupMessage)
            && !matches!(question, MessageCommand::None)
        {
            progress.kind = Kind::Reply;
            progress.command = variant_name(question).into();
        }
    });
}

pub fn variant_name(value: &impl Debug) -> String {
    let value = format!("{value:?}");
    let name_end = value
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(value.len());
    value[..name_end].to_string()
}

pub async fn step<F: IntoFuture>(
    part: Part,
    name: impl Into<Cow<'static, str>>,
    request: F,
) -> F::Output {
    let started = Instant::now();
    let output = request.await;
    with_current(|current| {
        current.progress.lock().unwrap().steps.push(Step {
            part,
            name: name.into(),
            started: started.saturating_duration_since(current.received_at),
            ended: current.received_at.elapsed(),
        });
    });
    output
}

pub trait SendMeasured {
    /// Until the response starts
    fn send_measured(self) -> impl Future<Output = reqwest::Result<Response>> + Send;
}

impl SendMeasured for RequestBuilder {
    async fn send_measured(self) -> reqwest::Result<Response> {
        let (client, request) = self.build_split();
        let request = request?;
        let url = request.url();
        // Ends before accounts and hashes, as it would be different for each request
        let is_fixed = |segment: &&str| {
            segment.len() <= 12 && segment.chars().all(|c| c.is_ascii_alphanumeric())
        };
        let path = url
            .path_segments()
            .into_iter()
            .flatten()
            .take_while(is_fixed);
        let name = std::iter::once(url.host_str().unwrap_or_default())
            .chain(path)
            .collect::<Vec<_>>()
            .join("/");
        step(Part::Service, name, client.execute(request)).await
    }
}

pub fn rpc_step_name(request: &serde_json::Value) -> String {
    let params = &request["params"];
    let name = params["method_name"]
        .as_str()
        .or(params["request_type"].as_str())
        .or(request["method"].as_str())
        .unwrap_or("request");
    format!("RPC {name}")
}

/// Names the step after the message, if it only tells that the bot is working on something
pub async fn message_step<F: IntoFuture>(text: &str, request: F) -> F::Output {
    PROGRESS_MESSAGE
        .scope(progress_message(text), request.into_future())
        .await
}

/// "Buying" for "Buying 5 NEAR worth of INTEL...". Other messages can have secrets in them
fn progress_message(text: &str) -> Option<String> {
    let text = text.strip_suffix("\\.\\.\\.")?.trim_end();
    let mut words = text
        .split(' ')
        .skip_while(|word| !word.starts_with(char::is_alphabetic));
    let first_word = words.next()?;
    // Ends before names, amounts, and the next sentence
    let next_words = words.take_while(|word| word.chars().all(|c| c.is_ascii_lowercase()));
    Some(
        std::iter::once(first_word)
            .chain(next_words)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

pub fn record_telegram_request(request: &FinishedRequest<'_>) {
    with_current(|current| {
        let ended = current.received_at.elapsed();
        let sent = ended.saturating_sub(request.telegram);
        let mut progress = current.progress.lock().unwrap();
        let waited_since = ended.saturating_sub(request.total);
        if sent - waited_since >= Duration::from_millis(1) {
            progress.steps.push(Step {
                part: Part::Teloxide,
                name: "Queue of teloxide".into(),
                started: waited_since,
                ended: sent,
            });
        }

        let is_message = is_message(request.method)
            || progress.kind == Kind::GroupMessage && is_moderation(request.method);
        let mut name = request.method[..1].to_lowercase() + &request.method[1..];
        if request.error.is_some() {
            name += ", failed";
        } else if is_message {
            progress.messages.push(ended);
            if progress.messages.len() == 1 {
                progress.span = Span::current();
            }
            if let Ok(Some(text)) = PROGRESS_MESSAGE.try_with(Clone::clone) {
                name = format!("Message “{text}…”");
            } else if is_message_to_read(request.method) {
                name = match progress.kind {
                    // Can be sent to any number of chats
                    Kind::Alert => "Message".to_string(),
                    _ => format!("Message {}", progress.messages.len()),
                };
            }
        }
        progress.steps.push(Step {
            part: Part::Telegram,
            name: name.into(),
            started: sent,
            ended,
        });
    });
}

fn is_message_to_read(method: &str) -> bool {
    method.starts_with("Edit") || method.starts_with("Send") && method != "SendChatAction"
}

fn is_message(method: &str) -> bool {
    is_message_to_read(method) || method == "AnswerInlineQuery"
}

fn is_moderation(method: &str) -> bool {
    ["Delete", "Ban", "Restrict"]
        .iter()
        .any(|action| method.starts_with(action))
}

#[derive(Serialize)]
struct StepSummary<'a> {
    step: &'a str,
    /// How many messages were sent before it
    messages: usize,
    /// When it started the first time
    at: u64,
    ms: u64,
    times: usize,
}

/// Parts of it can happen at the same time
fn total_time(steps: impl Iterator<Item = (Duration, Duration)>) -> Duration {
    let mut steps = steps.collect::<Vec<_>>();
    steps.sort();
    let mut total = Duration::ZERO;
    let mut counted_until = Duration::ZERO;
    for (started, ended) in steps {
        total += ended.saturating_sub(started.max(counted_until));
        counted_until = counted_until.max(ended);
    }
    total
}

impl Progress {
    fn summarize_steps(&mut self, took: Duration) -> Vec<StepSummary<'_>> {
        self.steps.sort_by_key(|step| step.started);
        let times = |steps: &[&Step]| {
            total_time(steps.iter().map(|step| (step.started, step.ended))).as_millis() as u64
        };
        let all_steps = self.steps.iter().collect::<Vec<_>>();
        let mut summaries = vec![StepSummary {
            step: "The bot itself",
            messages: 0,
            at: 0,
            ms: (took.as_millis() as u64).saturating_sub(times(&all_steps)),
            times: 1,
        }];
        let messages_before = |step: &Step| {
            let messages = self.messages.iter().filter(|sent| **sent <= step.started);
            // An alert is sent to any number of chats
            let limit = if self.kind == Kind::Alert { 3 } else { 9 };
            messages.count().min(limit)
        };
        for step in &self.steps {
            let messages = messages_before(step);
            if summaries
                .iter()
                .any(|summary| summary.step == step.name && summary.messages == messages)
            {
                continue;
            }
            let same_steps = all_steps
                .iter()
                .copied()
                .filter(|other| other.name == step.name && messages_before(other) == messages)
                .collect::<Vec<_>>();
            summaries.push(StepSummary {
                step: &step.name,
                messages,
                at: step.started.as_millis() as u64,
                ms: times(&same_steps),
                times: same_steps.len(),
            });
        }
        summaries
    }
}

impl Drop for ResponseTime {
    fn drop(&mut self) {
        let took = self.received_at.elapsed();
        let progress = self.progress.get_mut().unwrap();
        if progress.kind.is_usually_ignored() && progress.messages.is_empty() {
            return;
        }
        let first_message = progress.messages.first().copied();
        let last_message = progress.messages.last().copied();
        let until_answer = |part: Part| {
            let answered = first_message.unwrap_or(took);
            total_time(
                progress
                    .steps
                    .iter()
                    .filter(|step| step.part == part && step.started < answered)
                    .map(|step| (step.started, step.ended.min(answered))),
            )
            .as_millis() as u64
        };
        let kind = progress.kind.name();
        let took_ms = took.as_millis() as u64;
        let as_millis = |time: Duration| time.as_millis() as u64;
        let [teloxide_ms, telegram_ms, rpc_ms, database_ms, services_ms] = [
            Part::Teloxide,
            Part::Telegram,
            Part::Rpc,
            Part::Database,
            Part::Service,
        ]
        .map(until_answer);
        let steps = serde_json::to_string(&progress.summarize_steps(took))
            .expect("Steps are always valid JSON");
        let _span = progress.span.enter();
        tracing::info!(
            kind,
            command = %progress.command,
            answer_ms = first_message.map(as_millis),
            last_message_ms = last_message.map(as_millis),
            handled_ms = took_ms,
            teloxide_ms,
            telegram_ms,
            rpc_ms,
            database_ms,
            services_ms,
            steps,
            "{kind} {} took {took_ms} ms",
            progress.command
        );
    }
}
