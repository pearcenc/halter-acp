mod diagnostics;
mod live;
mod model;
mod runtime_config;
mod session;
mod tools;
use agent_client_protocol::{Agent, Error, Stdio, v1::schema as acp};
use futures::StreamExt;
use halter::prelude::{
    Halter, HarnessConfig, Message, SessionEventPayload, SessionEventStream, SessionHandle,
    SessionInit,
};
use halter_protocol::{ApiKind, ModelRole, ProviderKind, ResolvedModel};
use halter_providers::ModelRegistry;
use std::{env, sync::Arc};
use tokio::sync::mpsc;
use tokio::sync::{Mutex, OnceCell};

const CONTEXT_SIZE: u32 = 262_144;

async fn harness(
    output: mpsc::Sender<String>,
    cwd: &std::path::Path,
    peer: tools::Peer,
    store: Arc<dyn halter::session::SessionStore>,
    selected: &model::Model,
) -> anyhow::Result<Halter> {
    let model = env::var("OMLX_MODEL")?;
    let settings = runtime_config::RuntimeConfig::from_env()?;
    let mut registry = ModelRegistry::new();
    registry.register_provider(
        "omlx".into(),
        Arc::new(live::LiveResponses {
            output,
            model: selected.subscribe(),
            inspect_only: settings.inspect_only,
        }),
    );
    let mut config = HarnessConfig::default();
    settings.apply(&mut config);
    config.policy.allowed_read_roots = vec![cwd.to_owned()];
    config.policy.allowed_write_roots = vec![cwd.to_owned()];
    config.policy.shell.allow = vec!["*".into()];
    config.tools.max_output_bytes = 32768;
    registry.set_default_model(ResolvedModel {
        role: ModelRole::Default,
        id: model.clone().into(),
        provider: "omlx".into(),
        provider_kind: ProviderKind::OpenAi,
        api_kind: ApiKind::OpenAiResponses,
        model,
        max_input_tokens: Some(CONTEXT_SIZE),
        max_output_tokens: Some(model::output_ceiling()),
        reasoning: None,
        tokens_per_minute: None,
    });
    let resources = halter::ResourceCompiler::from_config(&config)
        .with_skill_roots(if settings.inspect_only {
            Vec::new()
        } else {
            session::skills(cwd)?
        })
        .with_plugin_roots(Vec::new())
        .compile()
        .await?;
    Halter::builder()
        .with_compiled_resources(resources)
        .with_compaction(Arc::new(live::PrivateSummary))
        .with_session_store(store)
        .with_plugin_hook(
            "acp".into(),
            tools::permission_hook(peer, settings.inspect_only),
        )
        .with_config(config)
        .with_model_registry(registry)
        .build()
        .await
}

struct Session {
    _runtime: Halter,
    selected: model::Model,
    handle: SessionHandle,
    events: Arc<Mutex<session::Events>>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!("halter-acp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // Reject invalid launch settings before creating a session or contacting oMLX.
    runtime_config::RuntimeConfig::from_env()?;
    let (output, chunks) = mpsc::channel(32);
    let chunks = Arc::new(Mutex::new(chunks));
    let resume_output = output.clone();
    let session = Arc::new(OnceCell::<Session>::new());
    let new = session.clone();
    let resume = session.clone();
    let options = session.clone();
    let prompts = session.clone();
    let agent = Agent.v1().name("halter-acp");
    let agent = agent.on_receive_request(
        async move |_: acp::InitializeRequest, responder, _| {
            responder.respond(
                acp::InitializeResponse::new(agent_client_protocol::schema::ProtocolVersion::V1)
                    .agent_capabilities(
                        acp::AgentCapabilities::new()
                            .load_session(true)
                            .session_capabilities(
                                acp::SessionCapabilities::new()
                                    .options(acp::SessionOptionsCapabilities::new()),
                            ),
                    ),
            )
        },
        agent_client_protocol::on_receive_request!(),
    );
    let agent = agent.on_receive_request(
        async move |req: acp::SessionOptionsRequest, responder, _| match session::options(req).await
        {
            Ok(config) => {
                responder.respond(acp::SessionOptionsResponse::new().config_options(config))
            }
            Err(error) => responder.respond_with_error(error),
        },
        agent_client_protocol::on_receive_request!(),
    );
    let agent = agent.on_receive_request(
        async move |req: acp::NewSessionRequest, responder, peer| {
            if !req.cwd.is_absolute()
                || !req.cwd.is_dir()
                || new.initialized()
                || !req.mcp_servers.is_empty()
                || !req.additional_directories.is_empty()
                || !model::unique_options(&req.config_options)
            {
                return responder.respond_with_error(Error::invalid_params());
            }
            let Ok(state) = session::open(req.cwd, None, peer.into(), output.clone()).await else {
                return responder.respond_with_error(Error::internal_error());
            };
            let id = state.handle.id().to_string();
            if state.selected.apply_initial(req.config_options).is_err() {
                return responder.respond_with_error(Error::internal_error());
            }
            let config = state.selected.config();
            if new.set(state).is_err() {
                return responder.respond_with_error(Error::invalid_params());
            }
            responder.respond(acp::NewSessionResponse::new(id).config_options(config))
        },
        agent_client_protocol::on_receive_request!(),
    );
    let agent = agent.on_receive_request(
        async move |req: acp::LoadSessionRequest, responder, peer| {
            if resume.initialized()
                || !req.mcp_servers.is_empty()
                || !req.additional_directories.is_empty()
                || !model::unique_options(&req.config_options)
            {
                return responder.respond_with_error(Error::invalid_params());
            }
            let Ok(state) = session::open(
                req.cwd,
                Some(req.session_id.to_string()),
                peer.into(),
                resume_output.clone(),
            )
            .await
            else {
                return responder.respond_with_error(Error::invalid_params());
            };
            if state.selected.apply_initial(req.config_options).is_err() {
                return responder.respond_with_error(Error::internal_error());
            }
            let config = state.selected.config();
            if resume.set(state).is_err() {
                return responder.respond_with_error(Error::invalid_params());
            }
            responder.respond(acp::LoadSessionResponse::new().config_options(config))
        },
        agent_client_protocol::on_receive_request!(),
    );
    let agent = agent.on_receive_request(
        async move |req: acp::SetSessionConfigOptionRequest, responder, _| {
            let Some(s) = options
                .get()
                .filter(|s| s.handle.id().to_string() == req.session_id.to_string())
            else {
                return responder.respond_with_error(Error::invalid_params());
            };
            let Ok(_idle) = s.events.try_lock() else {
                return responder.respond_with_error(Error::invalid_params());
            };
            if !s.selected.set(&req.config_id, &req.value) {
                return responder.respond_with_error(Error::invalid_params());
            }
            responder.respond(acp::SetSessionConfigOptionResponse::new(
                s.selected.config(),
            ))
        },
        agent_client_protocol::on_receive_request!(),
    );
    let agent = agent.on_receive_notification(
        async move |req: acp::CancelNotification, _| {
            if let Some(s) = session
                .get()
                .filter(|s| s.handle.id().to_string() == req.session_id.to_string())
            {
                let _ = s.handle.interrupt(None).await;
            }
            Ok(())
        },
        agent_client_protocol::on_receive_notification!(),
    );
    let agent = agent.on_receive_request(
        async move |req: acp::PromptRequest, responder, connection| {
            let Some(s) = prompts
                .get()
                .filter(|s| s.handle.id().to_string() == req.session_id.to_string())
            else {
                return responder.respond_with_error(Error::invalid_params());
            };
            let Ok(mut events) = s.events.clone().try_lock_owned() else {
                return responder.respond_with_error(Error::invalid_params());
            };
            let mut parts = Vec::new();
            for block in req.prompt {
                let acp::ContentBlock::Text(text) = block else {
                    return responder.respond_with_error(Error::invalid_params());
                };
                parts.push(text.text);
            }
            let text = parts.join("\n");
            if text.trim().is_empty() {
                return responder.respond_with_error(Error::invalid_params());
            }
            let mut chunks = chunks.clone().lock_owned().await;
            let timeouts = s.selected.provider_timeouts();
            let Ok(submission) = s.handle.submit(Message::user(text)).await else {
                return responder.respond_with_error(Error::internal_error());
            };
            // Leave the ACP dispatcher available for session/cancel while inference runs.
            connection.clone().spawn(async move {
                let mut stop_reason = acp::StopReason::EndTurn;
                loop {
                    // Drain text queued before the terminal event. Ignore committed
                    // DeltaItem copies so the client sees each fragment exactly once.
                    let event = tokio::select! {
                        biased;
                        Some(text) = chunks.recv() => {
                            let update = acp::SessionUpdate::AgentMessageChunk(
                                acp::ContentChunk::new(text.into())
                            );
                            connection.send_notification(acp::SessionNotification::new(
                                req.session_id.clone(), update
                            ))?;
                            continue;
                        }
                        event = events.stream.next() => match event { Some(Ok(event)) => event, _ => break },
                    };
                    if events.record_context(&event) {
                        connection.send_notification(acp::SessionNotification::new(
                            req.session_id.clone(), events.usage()
                        ))?;
                    }
                    // Resume can close an interrupted turn before accepting this
                    // prompt. Its cancellation belongs to the previous process.
                    if event.sequence() < submission.sequence {
                        continue;
                    }
                    match event.payload {
                        SessionEventPayload::MessageItem { message: Message::Assistant(reply) } => {
                            stop_reason = match reply.stop_reason {
                                Some(halter_protocol::StopReason::MaxTokens) => acp::StopReason::MaxTokens,
                                _ => acp::StopReason::EndTurn,
                            };
                        }
                        SessionEventPayload::ToolExecutionCompleted { outcome } => {
                            connection.send_notification(acp::SessionNotification::new(
                                req.session_id.clone(), tools::completed(outcome)
                            ))?;
                        }
                        SessionEventPayload::TurnCompleted { .. } => {
                            return responder
                                .respond(acp::PromptResponse::new(stop_reason));
                        }
                        SessionEventPayload::TurnFailed {
                            cancelled: true, ..
                        } => {
                            return responder
                                .respond(acp::PromptResponse::new(acp::StopReason::Cancelled));
                        }
                        SessionEventPayload::TurnFailed { refusal: Some(_), .. } => {
                            return responder.respond(acp::PromptResponse::new(acp::StopReason::Refusal));
                        }
                        SessionEventPayload::TurnFailed { error, retryable, .. } => {
                            return responder.respond_with_error(diagnostics::turn_failed(&error, retryable, timeouts));
                        }
                        SessionEventPayload::InputRejected { .. } => {
                            return responder.respond_with_error(diagnostics::input_rejected());
                        }
                        _ => {}
                    }
                }
                responder.respond_with_error(Error::internal_error())
            })
        },
        agent_client_protocol::on_receive_request!(),
    );
    agent.connect_to(Stdio::new()).await?;
    Ok(())
}
