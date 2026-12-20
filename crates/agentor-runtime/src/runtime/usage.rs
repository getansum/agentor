use std::sync::{Arc, Mutex};

use agentor_model::{
    CancellationToken, ModelEvent, ModelProvider, ModelRequest, ModelStream, StreamExt, TokenUsage,
};

pub(super) struct Metered {
    pub supervisor: crate::supervisor::Supervisor,
    pub inner: Arc<dyn ModelProvider>,
    pub totals: Arc<Mutex<TokenUsage>>,
}

impl ModelProvider for Metered {
    fn supports_late_system_messages(&self) -> bool {
        self.inner.supports_late_system_messages()
    }

    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
        let totals = self.totals.clone();
        let operation = self.supervisor.start("model", None, None);
        self.inner
            .stream(request, cancellation)
            .inspect(move |event| {
                operation.activity();
                if let Ok(ModelEvent::Completed(response)) = event
                    && let Some(usage) = response.usage
                {
                    totals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record(usage);
                }
            })
            .boxed()
    }
}
