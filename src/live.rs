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
        Ok(stream.then(move |event| {
            let output = output.clone();
            let cancel = cancel.clone();
            async move {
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
