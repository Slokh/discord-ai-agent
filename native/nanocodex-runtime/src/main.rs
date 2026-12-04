//! Long-lived nanocode host for the Discord agent.
//!
//! One process serves every agent session. The Node worker starts it once,
//! sends the stable tool catalog (`configure`), then streams turns. Sessions
//! are durable in Postgres (`DATABASE_URL`, schema `nanocode`): a turn's
//! request ID is the Discord message ID, so a retried job recovers the turn or
//! returns its recorded result instead of running it twice.
//!
//! The host runs on nanocode's own executor and follows its concurrency
//! model: every live session is owned by one task that runs the session's
//! turns in order, and the serve loop alone owns the table of those tasks, so
//! nothing locks a session. Standard input and output each get a dedicated
//! thread, so blocking pipe I/O never stalls the executor.

mod bridge;
mod protocol;

use std::{
    collections::HashMap,
    io::{BufRead, Write},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use nanocode::{
    Agent, AgentEvents, Codex, Model, Nanocode, OpenAi, PromptRequest, Thinking, Tools,
    TurnControl,
    agent::input::{Prompt, UserInput},
    codex::{auth::OpenAiAuth, transport::ResponsesGateway},
    durability::{MemoryStore, SessionStore, SqlStore},
    oai::transport::ResponsesTransport,
};
use nanocode_executor::JoinHandle;
use nanocode_store_sql::{PgConnection, PgOptions, PgPool, PgSql};
use nanocode_sync::{StreamExt, unbounded};
use serde_json::Value;
use thiserror::Error;

use crate::{
    bridge::{Bridge, ProtocolTool},
    protocol::{
        CancelRequest, Configure, Inbound, Outbound, PROTOCOL_VERSION, PromptPayload, SteerRequest,
        ToolResultMessage, TurnRequest, encode,
    },
};

/// Live sessions idle longer than this are closed; their state stays in the
/// store and the next turn reopens them.
const IDLE_SESSION: Duration = Duration::from_secs(15 * 60);
const STORE_CONNECTIONS: usize = 4;
/// nanocode's tables live in their own schema, apart from the application's.
const STORE_SCHEMA: &str = "nanocode";

#[derive(Debug, Error)]
enum HostError {
    #[error("invalid model: {0}")]
    Model(String),
    #[error("invalid thinking level: {0}")]
    Thinking(String),
    #[error("OPENROUTER_API_KEY is required")]
    MissingApiKey,
    #[error("the host is not configured yet")]
    NotConfigured,
    #[error("the host is already configured")]
    AlreadyConfigured,
    #[error("nanocode: {0}")]
    Nanocode(String),
    #[error("store: {0}")]
    Store(String),
    #[error("protocol JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

fn nanocode_error(error: impl std::fmt::Display) -> HostError {
    HostError::Nanocode(error.to_string())
}

struct LiveSession {
    agent: Agent,
    events: AgentEvents,
}

struct Host {
    runtime: Nanocode,
    store: Option<SessionStore>,
    bridge: Arc<Bridge>,
    outbound: mpsc::Sender<Value>,
    /// Running turns, for steering and cancellation.
    turns: Mutex<HashMap<String, TurnControl>>,
}

/// The serve loop's table of session owner tasks.
#[derive(Default)]
struct Sessions {
    owners: HashMap<String, SessionOwner>,
    next_owner: u64,
}

struct SessionOwner {
    id: u64,
    turns: unbounded::Sender<TurnRequest>,
    /// Turns handed to the owner, so a retirement that crossed a new turn in
    /// flight is refused.
    sent: u64,
    task: JoinHandle<()>,
}

/// An idle owner asking the serve loop to drop it. It has already closed its
/// agent; the serve loop accepts only if no turn was handed to it since.
struct Retire {
    session_id: String,
    owner: u64,
    received: u64,
}

fn main() {
    let (outbound, receiver) = mpsc::channel();
    let writer = std::thread::spawn(move || write_outbound(&receiver));
    let result = nanocode_executor::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(HostError::Io)
        .and_then(|runtime| runtime.block_on(serve(outbound.clone())));
    if let Err(error) = &result
        && let Ok(message) = encode(&Outbound::Failed {
            protocol_version: PROTOCOL_VERSION,
            request_id: None,
            error: &error.to_string(),
        })
    {
        let _ = outbound.send(message);
    }
    // Tools still hold senders, so the writer stops at this marker rather
    // than at the channel's close.
    let _ = outbound.send(Value::Null);
    let _ = writer.join();
    if result.is_err() {
        std::process::exit(1);
    }
}

async fn serve(outbound: mpsc::Sender<Value>) -> Result<(), HostError> {
    send(
        &outbound,
        &Outbound::Ready {
            protocol_version: PROTOCOL_VERSION,
        },
    )?;
    let bridge = Arc::new(Bridge::default());
    let mut host: Option<Arc<Host>> = None;
    let mut sessions = Sessions::default();
    let (retire, mut retiring) = unbounded::channel::<Retire>();
    let mut lines = read_inbound();
    loop {
        let line = nanocode_sync::select! {
            line = lines.next() => { line },
            Some(request) = retiring.next() => {
                sessions.retire(&request);
                continue;
            },
        };
        let Some(line) = line else { break };
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let message = match serde_json::from_str::<Inbound>(&line) {
            Ok(message) => message,
            Err(error) => {
                eprintln!("nanocode host: invalid inbound message: {error}");
                // A tool result the host cannot read must still end its call;
                // otherwise the turn waits until Code Mode gives up on it.
                if let Some(result) = unreadable_tool_result(&line, &error) {
                    bridge.resolve(result);
                }
                send(
                    &outbound,
                    &Outbound::Failed {
                        protocol_version: PROTOCOL_VERSION,
                        request_id: None,
                        error: &format!("invalid inbound message: {error}"),
                    },
                )?;
                continue;
            }
        };
        match message {
            Inbound::Configure(configure) => {
                if host.is_some() {
                    return Err(HostError::AlreadyConfigured);
                }
                let built = Arc::new(configure_host(*configure, &bridge, &outbound).await?);
                send(
                    &outbound,
                    &Outbound::Configured {
                        protocol_version: PROTOCOL_VERSION,
                        durable: built.store.is_some(),
                    },
                )?;
                host = Some(built);
            }
            Inbound::ToolResult(result) => {
                bridge.resolve(*result);
            }
            Inbound::Turn(turn) => match &host {
                Some(host) => sessions.dispatch(host, &retire, *turn),
                None => fail_request(&outbound, &turn.request_id, &HostError::NotConfigured)?,
            },
            Inbound::Steer(steer) => match &host {
                Some(host) => {
                    let host = Arc::clone(host);
                    nanocode_executor::spawn(async move { host.steer(steer).await });
                }
                None => fail_request(&outbound, &steer.request_id, &HostError::NotConfigured)?,
            },
            Inbound::Cancel(CancelRequest { request_id }) => {
                if let Some(host) = &host {
                    let control = host
                        .turns
                        .lock()
                        .expect("turns lock")
                        .get(&request_id)
                        .cloned();
                    if let Some(control) = control {
                        let _ = control.cancel().await;
                    }
                }
            }
        }
    }
    // The worker closed stdin: let every owner finish its queued turns and
    // close its agent, then stop the runtime.
    for (_, owner) in sessions.owners.drain() {
        drop(owner.turns);
        let _ = owner.task.await;
    }
    if let Some(host) = host {
        let _ = host.runtime.shutdown().await;
    }
    Ok(())
}

async fn configure_host(
    configure: Configure,
    bridge: &Arc<Bridge>,
    outbound: &mpsc::Sender<Value>,
) -> Result<Host, HostError> {
    let api_key = std::env::var("OPENROUTER_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or(HostError::MissingApiKey)?;
    let mut gateway = ResponsesGateway::openrouter();
    if let Some(title) = configure.app_title {
        gateway = gateway.app_title(title);
    }
    if let Some(url) = configure.app_url {
        gateway = gateway.app_url(url);
    }
    if let Some(base) = configure.api_base_url {
        gateway = gateway.base_url(base);
    }
    let openai = OpenAi::builder(OpenAiAuth::api_key(api_key))
        .responses_gateway(gateway)
        .transport(ResponsesTransport::Https)
        .model(Model::Luna)
        .build()
        .map_err(nanocode_error)?;

    // Application tools are the only tools. Every one crosses the bridge, so
    // the worker keeps authority, auditing and delivery.
    let mut tools = Tools::builder()
        .without_defaults()
        .web_search(false)
        .workspace(false);
    for definition in configure.tools {
        tools = tools.tool(ProtocolTool {
            definition,
            bridge: Arc::clone(bridge),
            outbound: outbound.clone(),
        });
    }
    let tools = tools.build().map_err(nanocode_error)?;

    // Chat keeps working if Postgres is unreachable at startup, but without
    // durable sessions; `configured.durable` tells the worker which it got.
    let store = match durable_store().await {
        Ok(store) => store,
        Err(error) => {
            eprintln!("nanocode host: durable store unavailable, sessions stay in memory: {error}");
            None
        }
    };
    let builder = Nanocode::builder()
        .openai(openai)
        .tools(tools)
        .without_cua()
        .runner_management(false);
    let runtime = match &store {
        Some(store) => builder.durability(store.clone()),
        None => builder.durability(MemoryStore::new().map_err(nanocode_error)?),
    }
    .build_async()
    .await
    .map_err(nanocode_error)?;
    Ok(Host {
        runtime,
        store,
        bridge: Arc::clone(bridge),
        outbound: outbound.clone(),
        turns: Mutex::new(HashMap::new()),
    })
}

/// Postgres when `DATABASE_URL` is set; `NANOCODE_STORE=memory` keeps sessions
/// in this process only (tests and local experiments).
async fn durable_store() -> Result<Option<SessionStore>, HostError> {
    if std::env::var("NANOCODE_STORE").is_ok_and(|mode| mode == "memory") {
        return Ok(None);
    }
    let Some(url) = std::env::var("DATABASE_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        return Ok(None);
    };
    let store_error = |error: nanocode_store_sql::PgError| HostError::Store(error.to_string());
    let mut options = PgOptions::parse(&url).map_err(store_error)?;
    options
        .settings
        .push(("search_path".to_owned(), STORE_SCHEMA.to_owned()));
    PgConnection::connect(&options)
        .await
        .map_err(store_error)?
        .simple(&format!("CREATE SCHEMA IF NOT EXISTS {STORE_SCHEMA}"))
        .await
        .map_err(store_error)?;
    let pool = PgPool::new(options, STORE_CONNECTIONS);
    // Creates or upgrades nanocode's tables before the first session opens.
    let mut store = SqlStore::new(PgSql::reading(pool.clone(), pool));
    store
        .migrate()
        .await
        .map_err(|error| HostError::Store(error.to_string()))?;
    nanocode::session_store(store)
        .map(Some)
        .map_err(|error| HostError::Store(error.to_string()))
}

impl Sessions {
    /// Hands a turn to its session's owner, starting one if the session has
    /// none (or its owner is gone).
    fn dispatch(
        &mut self,
        host: &Arc<Host>,
        retire: &unbounded::Sender<Retire>,
        turn: TurnRequest,
    ) {
        let turn = match self.owners.get_mut(&turn.session_id) {
            Some(owner) => match owner.turns.send(turn) {
                Ok(()) => {
                    owner.sent += 1;
                    return;
                }
                Err(turn) => turn,
            },
            None => turn,
        };
        let (turns, queue) = unbounded::channel();
        let session_id = turn.session_id.clone();
        let _ = turns.send(turn);
        self.next_owner += 1;
        let id = self.next_owner;
        let task = nanocode_executor::spawn(own_session(
            Arc::clone(host),
            session_id.clone(),
            id,
            queue,
            retire.clone(),
        ));
        self.owners.insert(
            session_id,
            SessionOwner {
                id,
                turns,
                sent: 1,
                task,
            },
        );
    }

    /// Drops an idle owner, unless a turn reached it after it asked.
    fn retire(&mut self, request: &Retire) {
        let current = self
            .owners
            .get(&request.session_id)
            .is_some_and(|owner| owner.id == request.owner && owner.sent == request.received);
        if current {
            // Dropping the sender ends the owner's queue, and with it the task.
            self.owners.remove(&request.session_id);
        }
    }
}

/// Owns one session: runs its turns in order and keeps its agent live between
/// them. A durable session idle for `IDLE_SESSION` closes its agent (its state
/// stays in the store) and asks to retire; in-memory sessions stay, since
/// closing them would lose their history.
async fn own_session(
    host: Arc<Host>,
    session_id: String,
    owner: u64,
    mut queue: unbounded::Receiver<TurnRequest>,
    retire: unbounded::Sender<Retire>,
) {
    let mut live: Option<LiveSession> = None;
    let mut received = 0;
    loop {
        let next = if host.store.is_some() {
            nanocode_executor::timeout(IDLE_SESSION, queue.next()).await
        } else {
            Ok(queue.next().await)
        };
        match next {
            Ok(Some(turn)) => {
                received += 1;
                host.run_turn(&mut live, turn).await;
            }
            Ok(None) => break,
            Err(_idle) => {
                if let Some(session) = live.take() {
                    close(session).await;
                }
                let _ = retire.send(Retire {
                    session_id: session_id.clone(),
                    owner,
                    received,
                });
            }
        }
    }
    if let Some(session) = live.take() {
        close(session).await;
    }
}

async fn close(session: LiveSession) {
    let _ = session.agent.flush().await;
    let _ = session.agent.shutdown().await;
}

impl Host {
    async fn run_turn(&self, live: &mut Option<LiveSession>, request: TurnRequest) {
        let request_id = request.request_id.clone();
        let session_id = request.session_id.clone();
        let outcome = self.drive_turn(live, request).await;
        self.bridge.end(&session_id);
        self.turns.lock().expect("turns lock").remove(&request_id);
        match outcome {
            Ok((final_message, usage, resumed)) => {
                let _ = send(
                    &self.outbound,
                    &Outbound::Completed {
                        protocol_version: PROTOCOL_VERSION,
                        request_id: &request_id,
                        session_id: &session_id,
                        final_message: &final_message,
                        usage,
                        resumed,
                    },
                );
            }
            Err(error) => {
                let _ = fail_request(&self.outbound, &request_id, &error);
            }
        }
    }

    async fn drive_turn(
        &self,
        live: &mut Option<LiveSession>,
        request: TurnRequest,
    ) -> Result<(String, Value, bool), HostError> {
        let model = request
            .model
            .trim()
            .trim_start_matches("openai/")
            .parse::<Model>()
            .map_err(|error| HostError::Model(error.to_string()))?;
        let thinking = request
            .thinking
            .parse::<Thinking>()
            .map_err(|error| HostError::Thinking(error.to_string()))?;
        let (mut session, resumed) = match live.take() {
            Some(session) => (session, true),
            None => {
                self.open_or_create(&request.session_id, model, thinking, &request.instructions)
                    .await?
            }
        };
        let outcome = self
            .prompt_live(&mut session, request, thinking, resumed)
            .await;
        if outcome.is_ok() {
            *live = Some(session);
        } else {
            // A failed turn may leave the live agent in an unknown state; the
            // next turn reopens it from the store.
            let _ = session.agent.shutdown().await;
        }
        outcome
    }

    async fn prompt_live(
        &self,
        live: &mut LiveSession,
        request: TurnRequest,
        thinking: Thinking,
        resumed: bool,
    ) -> Result<(String, Value, bool), HostError> {
        let mut payload = request.prompt;
        if !resumed
            && let Some(bootstrap) = request.bootstrap.filter(|text| !text.trim().is_empty())
        {
            payload.text = format!("{bootstrap}\n\n{}", payload.text);
        }
        let LiveSession { agent, events } = live;
        while events.try_recv().is_some() {}
        agent.set_thinking(thinking).await.map_err(nanocode_error)?;

        self.bridge.begin(&request.session_id, &request.request_id);
        let turn = agent
            .prompt(PromptRequest::new(prompt(payload)).request_id(&request.request_id))
            .await
            .map_err(nanocode_error)?;
        self.turns
            .lock()
            .expect("turns lock")
            .insert(request.request_id.clone(), turn.control());
        let mut result = std::pin::pin!(turn.result());
        let result = loop {
            nanocode_sync::select! {
                Some(event) = events.recv() => { self.forward(&request.request_id, &event) },
                result = &mut result => { break result },
            }
        };
        while let Some(event) = events.try_recv() {
            self.forward(&request.request_id, &event);
        }
        let result = result.map_err(nanocode_error)?;
        let usage = match result.usage() {
            Some(usage) => serde_json::to_value(usage)?,
            None => Value::Object(serde_json::Map::new()),
        };
        Ok((result.final_message().to_owned(), usage, resumed))
    }

    async fn open_or_create(
        &self,
        session_id: &str,
        model: Model,
        thinking: Thinking,
        instructions: &str,
    ) -> Result<(LiveSession, bool), HostError> {
        if let Some(store) = &self.store {
            match store.load(session_id).await {
                Ok(_) => {
                    let (agent, events) = self
                        .runtime
                        .open_session(session_id)
                        .await
                        .map_err(nanocode_error)?;
                    return Ok((LiveSession { agent, events }, true));
                }
                Err(nanocode::durability::Error::SessionNotFound { .. }) => {}
                Err(error) => return Err(HostError::Store(error.to_string())),
            }
        }
        let (agent, events) = self
            .runtime
            .spawn()
            .backend::<Codex>()
            .model(model)
            .thinking(thinking)
            .session_id(session_id)
            .instructions(instructions.to_owned())
            .build()
            .await
            .map_err(nanocode_error)?;
        Ok((LiveSession { agent, events }, false))
    }

    async fn steer(&self, request: SteerRequest) {
        let control = self
            .turns
            .lock()
            .expect("turns lock")
            .get(&request.request_id)
            .cloned();
        let outcome = match control {
            Some(control) => control
                .steer_with_id(request.steer_id.clone(), prompt(request.prompt))
                .await
                .map_err(|error| error.to_string()),
            None => Err("the turn is no longer running".to_owned()),
        };
        let _ = send(
            &self.outbound,
            &Outbound::Steered {
                protocol_version: PROTOCOL_VERSION,
                request_id: &request.request_id,
                steer_id: &request.steer_id,
                accepted: outcome.is_ok(),
                error: outcome.as_ref().err().map(String::as_str),
            },
        );
    }

    fn forward(&self, request_id: &str, event: &nanocode::agent::events::AgentEvent) {
        let Ok(event) = serde_json::to_value(event) else {
            return;
        };
        // Token deltas are only useful to a live UI; the ledger records whole
        // messages and lifecycle events.
        if matches!(
            event.get("type").and_then(Value::as_str),
            Some("assistant.delta" | "reasoning.summary.delta" | "api.event")
        ) {
            return;
        }
        let _ = send(
            &self.outbound,
            &Outbound::Event {
                protocol_version: PROTOCOL_VERSION,
                request_id,
                event,
            },
        );
    }
}

/// Turns a tool result that failed to parse into a failed result for the same
/// call, when its session and call IDs can still be read.
fn unreadable_tool_result(line: &str, error: &serde_json::Error) -> Option<ToolResultMessage> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type")?.as_str()? != "tool_result" {
        return None;
    }
    Some(ToolResultMessage {
        session_id: value.get("session_id")?.as_str()?.to_owned(),
        call_id: value.get("call_id")?.as_str()?.to_owned(),
        success: false,
        output: format!("The application tool result could not be read by the host: {error}"),
        code_mode_value: None,
        metadata: None,
    })
}

fn prompt(payload: PromptPayload) -> Prompt {
    if payload.images.is_empty() {
        return Prompt::new(payload.text);
    }
    let mut content = vec![UserInput::Text { text: payload.text }];
    content.extend(
        payload
            .images
            .into_iter()
            .map(|image_url| UserInput::Image {
                image_url,
                detail: None,
            }),
    );
    Prompt::content(content)
}

fn send(outbound: &mpsc::Sender<Value>, message: &Outbound<'_>) -> Result<(), HostError> {
    let _ = outbound.send(encode(message)?);
    Ok(())
}

fn fail_request(
    outbound: &mpsc::Sender<Value>,
    request_id: &str,
    error: &HostError,
) -> Result<(), HostError> {
    send(
        outbound,
        &Outbound::Failed {
            protocol_version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            error: &error.to_string(),
        },
    )
}

/// Reads inbound lines on their own thread, so a blocking read never holds an
/// executor worker.
fn read_inbound() -> unbounded::Receiver<std::io::Result<String>> {
    let (sender, receiver) = unbounded::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let failed = line.is_err();
            if sender.send(line).is_err() || failed {
                return;
            }
        }
    });
    receiver
}

/// Writes outbound messages in order until the shutdown marker (`null`).
fn write_outbound(receiver: &mpsc::Receiver<Value>) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    while let Ok(message) = receiver.recv() {
        if message.is_null() {
            break;
        }
        let mut encoded = serde_json::to_vec(&message)?;
        encoded.push(b'\n');
        stdout.write_all(&encoded)?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_owner_retires_only_if_no_turn_crossed_its_request() {
        let runtime = nanocode_executor::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let (turns, _queue) = unbounded::channel();
            let mut sessions = Sessions::default();
            sessions.owners.insert(
                "s".to_owned(),
                SessionOwner {
                    id: 7,
                    turns,
                    sent: 2,
                    task: nanocode_executor::spawn(async {}),
                },
            );
            let retire = |owner, received| Retire {
                session_id: "s".to_owned(),
                owner,
                received,
            };
            sessions.retire(&retire(7, 1));
            assert!(
                sessions.owners.contains_key("s"),
                "a turn is still in flight"
            );
            sessions.retire(&retire(6, 2));
            assert!(
                sessions.owners.contains_key("s"),
                "an older owner's request"
            );
            sessions.retire(&retire(7, 2));
            assert!(!sessions.owners.contains_key("s"));
        });
    }

    #[test]
    fn an_unreadable_tool_result_still_fails_its_call() {
        let line = r#"{"type":"tool_result","session_id":"s","call_id":"c","success":"yes"}"#;
        let error = serde_json::from_str::<Inbound>(line).expect_err("malformed");
        let result = unreadable_tool_result(line, &error).expect("ids are readable");
        assert_eq!(
            (
                result.session_id.as_str(),
                result.call_id.as_str(),
                result.success
            ),
            ("s", "c", false)
        );
        assert!(unreadable_tool_result(r#"{"type":"cancel"}"#, &error).is_none());
        assert!(unreadable_tool_result("not json", &error).is_none());
    }

    #[test]
    fn text_only_prompts_stay_plain_text() {
        let prompt = prompt(PromptPayload {
            text: "hello".into(),
            images: Vec::new(),
        });
        assert_eq!(
            serde_json::to_value(&prompt).expect("serializes")["instruction"],
            "hello"
        );
    }

    #[test]
    fn images_become_image_inputs_after_the_text() {
        let prompt = prompt(PromptPayload {
            text: "look".into(),
            images: vec!["data:image/png;base64,AA==".into()],
        });
        let value = serde_json::to_value(&prompt).expect("serializes");
        let content = value["instruction"].as_array().expect("content prompt");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["image_url"], "data:image/png;base64,AA==");
    }
}
