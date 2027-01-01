//! Halter commits DeltaItem events after assembling a complete message.
//! Mirror live text from the provider stream for this single-session agent.
use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use halter::compaction::{
    CompactionContext, CompactionEffects, CompactionStrategy, CompactionTrigger, ModelSummary,
};
use halter_protocol::{
    ProviderCapabilities, ProviderError, ProviderRequest, SessionState, StreamEvent,
};
use halter_providers::Provider;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

// Scope suppression to the summary future. Dropping it (including on
// cancellation) restores normal streaming for the next foreground call.
tokio::task_local! {
    static SUMMARIZING: ();
}

pub struct PrivateSummary;

#[async_trait]
impl CompactionStrategy for PrivateSummary {
    fn needs_compaction(
        &self,
        state: &SessionState,
        capabilities: &ProviderCapabilities,
        trigger: CompactionTrigger<'_>,
    ) -> bool {
        ModelSummary.needs_compaction(state, capabilities, trigger)
    }

    async fn compact(
        &self,
        ctx: CompactionContext<'_>,
    ) -> anyhow::Result<Option<CompactionEffects>> {
        SUMMARIZING.scope((), ModelSummary.compact(ctx)).await
    }
}

pub struct LiveResponses {
    pub model: tokio::sync::watch::Receiver<std::sync::Arc<crate::model::Selection>>,
    pub output: Sender<String>,
    pub inspect_only: bool,
}

const INSPECT_PROMPT: &str = "You are a read-only source inspector. Use only read, glob, and grep. Return findings and supporting evidence in your reply. Do not edit files, run commands, load skills, or try to make changes. Apply any other guidance only when it is compatible with inspection mode.";
// Local cursor tag, removed before sending the ID to oMLX. A server-side
// chain inherits its original developer prompt, so it cannot cross modes.
const INSPECT_CHAIN: &str = "halter-acp:inspect:v1:";

fn apply_tool_mode(request: &mut ProviderRequest, inspect_only: bool) {
    if let Some(id) = &mut request.previous_response_id {
        match (inspect_only, id.strip_prefix(INSPECT_CHAIN)) {
            (true, Some(raw_id)) => *id = raw_id.to_owned(),
            (true, None) | (false, Some(_)) => {
                request.previous_response_id = None;
                request.new_messages_start = 0;
            }
            (false, None) => {}
        }
    }
    if inspect_only {
        // Halter restores the original prompt snapshot on load. Replace its
        // stock coding instructions here, retaining custom and project guidance.
        let prefix = &request.prompt.rendered_prefix;
        let guidance = prefix
            .strip_prefix(halter::prompts::default_coding_agent_prompt())
            .unwrap_or(prefix)
            .trim_start();
        request.prompt.rendered_prefix = if guidance.is_empty() {
            INSPECT_PROMPT.to_owned()
        } else {
            format!("{INSPECT_PROMPT}\n\n{guidance}")
        };
        let mut cache_key = Sha256::new();
        cache_key.update(request.prompt.prefix_cache_key.as_bytes());
        cache_key.update(request.prompt.rendered_prefix.as_bytes());
        request.prompt.prefix_cache_key = format!("{:x}", cache_key.finalize());
    }
}

#[async_trait]
impl Provider for LiveResponses {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            max_output_tokens: crate::model::output_ceiling().into(),
            ..self.model.borrow().provider.capabilities()
        }
    }

    async fn stream(
        &self,
        mut request: ProviderRequest,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, Result<StreamEvent, ProviderError>>> {
        let selected = self.model.borrow().clone();
        let summarizing = SUMMARIZING.try_with(|_| ()).is_ok();
        let inspect_only = self.inspect_only;
        apply_tool_mode(&mut request, inspect_only);
        request.model.model = selected.model.clone();
        request.model.reasoning = Some(selected.effort);
        request.model.max_output_tokens = Some(if summarizing {
            crate::model::output_ceiling()
        } else {
            selected.max_tokens
        });
        let stream = selected.provider.stream(request, cancel.clone()).await?;
        if summarizing {
            return Ok(stream);
        }
        let output = self.output.clone();
        Ok(stream.then(move |mut event| {
            let output = output.clone();
            let cancel = cancel.clone();
            async move {
                if inspect_only && let Ok(StreamEvent::MessageEnd {
                    response_id: Some(id), ..
                }) = &mut event {
                    id.insert_str(0, INSPECT_CHAIN);
                }
                if let Ok(StreamEvent::TextDelta { delta, .. }) = &event {
                    tokio::select! {
                        () = cancel.cancelled() => return Err(ProviderError::cancelled()),
                        sent = output.send(delta.clone()) => sent.map_err(|_| ProviderError::cancelled())?,
                    }
                }
                event
            }
        }).boxed())
    }
}
