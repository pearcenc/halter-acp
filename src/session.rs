use super::*;
use agent_client_protocol::v1::schema::{ContentChunk, SessionNotification, SessionUpdate};
use halter::session::{SessionStore, SqliteSessionStore};
use halter_protocol::{AssistantPart, SessionEvent, SessionId, TokenLedger, UserPart};
use serde_json::{Value, json};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

pub struct Events {
    pub stream: SessionEventStream,
    ledger: TokenLedger,
    compactions: u64,
    last_compaction: Option<Value>,
}

impl Events {
    fn new(stream: SessionEventStream) -> Self {
        Self {
            stream,
            ledger: TokenLedger::default(),
            compactions: 0,
            last_compaction: None,
        }
    }

    pub fn usage(&self) -> SessionUpdate {
        let mut usage = acp::UsageUpdate::new(self.ledger.effective_tokens(), CONTEXT_SIZE.into());
        if let Some(compaction) = &self.last_compaction {
            usage.meta = Some(serde_json::Map::from_iter([(
                "halter".into(),
                json!({"compaction": compaction}),
            )]));
        }
        SessionUpdate::UsageUpdate(usage)
    }

    // Follow the ledger transitions in halter_protocol::fold without retaining
    // another transcript. Recorded-only messages (e.g. summaries) are private.
    pub fn record_context(&mut self, event: &SessionEvent) -> bool {
        let before = self.ledger.effective_tokens();
        let mut compacted = false;
        match &event.payload {
            SessionEventPayload::MessageItem { message } => self.ledger.record(message),
            SessionEventPayload::ContextProjectionUpdated { request_tokens } => {
                self.ledger.request_tokens = *request_tokens;
            }
            SessionEventPayload::ContextCompacted {
                summary,
                effects: Some(effects),
            }
            | SessionEventPayload::ContextWindowRolledOver { summary, effects } => {
                self.ledger
                    .rebuild_context(&effects.compacted_prefix, &effects.messages);
                self.compactions += 1;
                self.last_compaction = Some(json!({
                    "count": self.compactions,
                    "eventSequence": event.sequence(),
                    "kind": if matches!(event.payload, SessionEventPayload::ContextWindowRolledOver { .. }) {
                        "rollover"
                    } else {
                        "compaction"
                    },
                    "beforeTokens": before,
                    "afterTokens": self.ledger.effective_tokens(),
                    "eventSummaryBytes": summary.len(),
                    "retainedMessages": effects.messages.len(),
                    "compactedPrefixItems": effects.compacted_prefix.len(),
                }));
                compacted = true;
            }
            SessionEventPayload::ContextRestored { effects, .. } => {
                self.ledger = effects.token_ledger;
            }
            _ => return false,
        }
        compacted || before != self.ledger.effective_tokens()
    }
}

fn state_path() -> anyhow::Result<PathBuf> {
    let path = match env::var_os("HALTER_ACP_STATE") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env::var("HOME")?).join(".local/state/halter-acp"),
    };
    anyhow::ensure!(path.is_absolute(), "absolute state path required");
    Ok(path)
}

fn state_dir() -> anyhow::Result<PathBuf> {
    let path = state_path()?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    anyhow::ensure!(
        path.metadata()?.is_dir()
            && std::os::unix::fs::MetadataExt::mode(&path.metadata()?) & 0o077 == 0,
        "state directory must be private"
    );
    Ok(path)
}

fn instructions(cwd: &Path) -> anyhow::Result<SessionInit> {
    let mut init = SessionInit {
        working_dir: cwd.to_owned(),
        ..Default::default()
    }
    .with_system_prompt(
        env::var("HALTER_SYSTEM_PROMPT")
            .unwrap_or_else(|_| halter::prompts::default_coding_agent_prompt().into()),
    );
    let file = cwd.join("AGENTS.md");
    if file.try_exists()? {
        let meta = file.symlink_metadata()?;
        if meta.is_file() && meta.len() <= 65536 {
            init = init.append_system_prompt(format!(
                "Workspace instructions from AGENTS.md:\n{}",
                std::fs::read_to_string(file)?
            ));
        }
    }
    Ok(init)
}

async fn check_session(
    store: &SqliteSessionStore,
    sid: &SessionId,
    cwd: &Path,
) -> Result<(), Error> {
    let stored = store
        .load_session(sid)
        .await
        .map_err(|_| Error::internal_error())?
        .ok_or_else(|| acp::Error::resource_not_found(None))?;
    if stored.blueprint.working_dir != cwd
        || stored.blueprint.default_model.0
            != env::var("OMLX_MODEL").map_err(|_| Error::internal_error())?
    {
        return Err(Error::invalid_params());
    }
    Ok(())
}

/// Discover controls without opening a runtime, resuming or replaying messages.
pub async fn options(
    req: acp::SessionOptionsRequest,
) -> Result<Vec<acp::SessionConfigOption>, Error> {
    if !req.cwd.is_absolute() || !req.cwd.is_dir() || !req.additional_directories.is_empty() {
        return Err(Error::invalid_params());
    }
    let state = state_path().map_err(|_| Error::internal_error())?;
    let sid = if let Some(id) = req.session_id {
        let sid = SessionId::from(id.to_string());
        let db = state.join("sessions.sqlite");
        if !db.is_file() {
            return Err(acp::Error::resource_not_found(None).into());
        }
        state_dir().map_err(|_| Error::internal_error())?;
        let store = SqliteSessionStore::open(db).map_err(|_| Error::internal_error())?;
        let cwd = req
            .cwd
            .canonicalize()
            .map_err(|_| Error::invalid_params())?;
        check_session(&store, &sid, &cwd).await?;
        sid
    } else {
        SessionId::default()
    };
    Ok(model::Model::new(state, &sid.0)
        .map_err(|_| Error::internal_error())?
        .config())
}

pub async fn open(
    cwd: PathBuf,
    id: Option<String>,
    peer: tools::Peer,
    output: mpsc::Sender<String>,
) -> anyhow::Result<Session> {
    anyhow::ensure!(cwd.is_absolute() && cwd.is_dir(), "invalid workspace");
    let cwd = cwd.canonicalize()?;
    let state = state_dir()?;
    let store = Arc::new(SqliteSessionStore::open(state.join("sessions.sqlite"))?);
    let session_id = id.clone().map(SessionId::from).unwrap_or_default();
    let selected = model::Model::new(state, &session_id.0)?;
    let runtime = harness(output, &cwd, peer.clone(), store.clone(), &selected).await?;
    let (handle, events) = if let Some(id) = id {
        let sid = SessionId::from(id.clone());
        check_session(&store, &sid, &cwd).await?;
        let history = store.replay(&sid).await?;
        let (handle, stream) = runtime.resume_session(&sid).await?;
        // Replay the same transitions as live turns, but publish only the final count.
        let mut events = Events::new(stream);
        for event in history {
            events.record_context(&event);
            let SessionEventPayload::MessageItem { message } = event.payload else {
                continue;
            };
            let send =
                |update| peer.send_notification(SessionNotification::new(id.clone(), update));
            match message {
                Message::User(user) if !user.is_harness() => {
                    for part in user.parts {
                        if let UserPart::Text { text } = part {
                            send(SessionUpdate::UserMessageChunk(ContentChunk::new(
                                text.into(),
                            )))?;
                        }
                    }
                }
                Message::Assistant(reply) => {
                    for part in reply.parts {
                        if let AssistantPart::Text { text } = part {
                            send(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                text.into(),
                            )))?;
                        }
                    }
                }
                _ => {}
            }
        }
        peer.send_notification(SessionNotification::new(id, events.usage()))?;
        (handle, events)
    } else {
        let mut init = instructions(&cwd)?;
        init.session_id = Some(session_id);
        let (handle, stream) = runtime.new_session(init).await?;
        (handle, Events::new(stream))
    };
    Ok(Session {
        handle,
        events: Arc::new(Mutex::new(events)),
        _runtime: runtime,
        selected,
    })
}

// SkillLoader follows SKILL.md files, so decline trees containing symlinks.
pub fn skills(cwd: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let root = cwd.join(".agents/skills");
    if !root.is_dir() || root.canonicalize()? != root {
        return Ok(vec![]);
    }
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if !kind.is_file() {
                return Ok(vec![]);
            }
        }
    }
    Ok(vec![root])
}

#[cfg(test)]
mod tests {
    use super::*;
    use halter_protocol::{CompactionEventEffects, Delivery, RestoredContext, Usage};

    fn events() -> Events {
        Events::new(Box::pin(futures::stream::empty()))
    }

    fn event(sequence: u64, payload: SessionEventPayload) -> SessionEvent {
        SessionEvent::new_committed(SessionId::default(), sequence, Delivery::Lossless, payload)
    }

    fn effects() -> Box<CompactionEventEffects> {
        Box::new(CompactionEventEffects {
            messages: vec![Message::user("private retained message")],
            compacted_prefix: vec![json!({"private": "native checkpoint"})],
            usage: Usage::default(),
        })
    }

    fn metadata(events: &Events) -> Value {
        let SessionUpdate::UsageUpdate(usage) = events.usage() else {
            panic!("usage update required");
        };
        serde_json::to_value(usage).unwrap()["_meta"]["halter"]["compaction"].clone()
    }

    #[test]
    fn compaction_is_observable_even_if_the_token_count_is_unchanged() {
        let mut events = events();
        let effects = effects();
        events
            .ledger
            .rebuild_context(&effects.compacted_prefix, &effects.messages);
        let tokens = events.ledger.effective_tokens();
        assert!(events.record_context(&event(
            42,
            SessionEventPayload::ContextCompacted {
                summary: "private checkpoint".into(),
                effects: Some(effects),
            }
        )));
        assert_eq!(
            metadata(&events),
            json!({
                "count": 1,
                "eventSequence": 42,
                "kind": "compaction",
                "beforeTokens": tokens,
                "afterTokens": tokens,
                "eventSummaryBytes": 18,
                "retainedMessages": 1,
                "compactedPrefixItems": 1,
            })
        );
        let serialized = serde_json::to_string(&events.usage()).unwrap();
        for private in ["private", "native checkpoint", "retained message"] {
            assert!(!serialized.contains(private));
        }
    }

    #[test]
    fn noop_and_restoration_do_not_claim_successful_compaction() {
        let mut events = events();
        assert!(!events.record_context(&event(
            1,
            SessionEventPayload::ContextCompacted {
                summary: "nothing to compact".into(),
                effects: None,
            }
        )));
        assert_eq!(metadata(&events), Value::Null);
        events.record_context(&event(
            2,
            SessionEventPayload::ContextWindowRolledOver {
                summary: "private checkpoint".into(),
                effects: effects(),
            },
        ));
        let saved = metadata(&events);
        assert_eq!(saved["kind"], "rollover");
        assert_eq!(saved["count"], 1);
        events.record_context(&event(
            3,
            SessionEventPayload::ContextCompacted {
                summary: "nothing to compact".into(),
                effects: None,
            },
        ));
        events.record_context(&event(
            4,
            SessionEventPayload::ContextRestored {
                reason: "failed compaction".into(),
                effects: Box::new(RestoredContext {
                    messages: vec![],
                    compacted_prefix: vec![],
                    token_ledger: TokenLedger::default(),
                }),
            },
        ));
        assert_eq!(metadata(&events), saved);
    }
}
