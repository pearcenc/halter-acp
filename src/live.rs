//! Halter commits DeltaItem events after assembling a complete message.
//! Mirror live text from the provider stream for this single-session agent.
use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use halter_protocol::{ProviderCapabilities, ProviderError, ProviderRequest, StreamEvent};
use halter_providers::Provider;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

pub struct LiveChat {
    pub model: tokio::sync::watch::Receiver<std::sync::Arc<crate::model::Selection>>,
    pub output: Sender<String>,
}

#[async_trait]
impl Provider for LiveChat {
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
        request.model.model = selected.model.clone();
        request.model.max_output_tokens = Some(selected.max_tokens);
        let stream = selected.provider.stream(request, cancel.clone()).await?;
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
