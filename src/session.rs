use super::*;
use agent_client_protocol::v1::schema::{ContentChunk, SessionNotification, SessionUpdate};
use halter::session::{SessionStore, SqliteSessionStore};
use halter_protocol::{AssistantPart, SessionId, UserPart};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

fn state_dir() -> anyhow::Result<PathBuf> {
    let path = match env::var_os("HALTER_ACP_STATE") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env::var("HOME")?).join(".local/state/halter-acp"),
    };
    anyhow::ensure!(path.is_absolute(), "absolute state path required");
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
        let stored = store
            .load_session(&sid)
            .await?
            .ok_or_else(|| anyhow::anyhow!("unknown session"))?;
        anyhow::ensure!(
            stored.blueprint.working_dir == cwd
                && stored.blueprint.default_model.0 == env::var("OMLX_MODEL")?,
            "workspace or model mismatch"
        );
        let history = store.replay(&sid).await?;
        let session = runtime.resume_session(&sid).await?;
        for event in history {
            let SessionEventPayload::MessageItem { message } = event.payload else {
                continue;
            };
            let send =
                |update| peer.send_notification(SessionNotification::new(id.clone(), update));
            match message {
                Message::User(user) => {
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
        session
    } else {
        let mut init = instructions(&cwd)?;
        init.session_id = Some(session_id);
        runtime.new_session(init).await?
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
