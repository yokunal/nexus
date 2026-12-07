use crate::events::NexusEvent;
use crate::provider::{LlmProvider, ProviderError};
use crate::session::Message;
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::{self, Sender};

/// Wraps a primary and fallback `LlmProvider`, automatically failing over when the primary errors.
pub struct FailoverProvider {
    primary: Arc<dyn LlmProvider>,
    fallback: Arc<dyn LlmProvider>,
    fallback_model: String,
    failover_count: Arc<AtomicUsize>,
}

impl FailoverProvider {
    pub fn new(
        primary: Arc<dyn LlmProvider>,
        fallback: Arc<dyn LlmProvider>,
        fallback_model: impl Into<String>,
    ) -> Self {
        Self {
            primary,
            fallback,
            fallback_model: fallback_model.into(),
            failover_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn failover_count(&self) -> usize {
        self.failover_count.load(Ordering::SeqCst)
    }

    pub fn fallback_model(&self) -> &str {
        &self.fallback_model
    }
}

#[async_trait]
impl LlmProvider for FailoverProvider {
    async fn stream_turn(
        &self,
        system_prompt: &str,
        history: &[Message],
        tools: &[serde_json::Value],
        event_tx: Sender<NexusEvent>,
    ) -> Result<Message, ProviderError> {
        let (ptx, mut prx) = mpsc::channel(64);
        let saw_output = Arc::new(AtomicBool::new(false));
        let saw_output_flag = saw_output.clone();
        let fwd_tx = event_tx.clone();

        let forward_handle = tokio::spawn(async move {
            while let Some(ev) = prx.recv().await {
                if let NexusEvent::TokenChunk(ref chunk) = ev {
                    if !chunk.is_empty() {
                        saw_output_flag.store(true, Ordering::SeqCst);
                    }
                }
                if fwd_tx.send(ev).await.is_err() {
                    break;
                }
            }
        });

        let primary_res = self
            .primary
            .stream_turn(system_prompt, history, tools, ptx)
            .await;
        let _ = forward_handle.await;

        match primary_res {
            Ok(msg) => Ok(msg),
            Err(primary_err) => {
                self.failover_count.fetch_add(1, Ordering::SeqCst);
                if saw_output.load(Ordering::SeqCst) {
                    let _ = event_tx
                        .send(NexusEvent::TokenChunk(format!(
                            "\n\n[⟡ Failover → {}]\n",
                            self.fallback_model
                        )))
                        .await;
                }
                match self
                    .fallback
                    .stream_turn(system_prompt, history, tools, event_tx)
                    .await
                {
                    Ok(msg) => Ok(msg),
                    Err(fallback_err) => Err(ProviderError::Stream(format!(
                        "Dual-model failure (primary: {}; fallback '{}': {})",
                        primary_err, self.fallback_model, fallback_err
                    ))),
                }
            }
        }
    }

    fn with_model(&self, model: &str) -> Option<Arc<dyn LlmProvider>> {
        self.primary.with_model(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    struct MockProvider {
        reply: Result<String, String>,
    }

    #[async_trait]
    impl LlmProvider for MockProvider {
        async fn stream_turn(
            &self,
            _system_prompt: &str,
            _history: &[Message],
            _tools: &[serde_json::Value],
            event_tx: Sender<NexusEvent>,
        ) -> Result<Message, ProviderError> {
            match &self.reply {
                Ok(text) => {
                    let _ = event_tx.send(NexusEvent::TokenChunk(text.clone())).await;
                    Ok(Message {
                        role: "assistant".to_string(),
                        content: text.clone(),
                        tool_calls: None,
                        tool_results: None,
                        timestamp: Utc::now(),
                    })
                }
                Err(msg) => Err(ProviderError::Api {
                    status: 429,
                    message: msg.clone(),
                }),
            }
        }
    }

    #[tokio::test]
    async fn test_failover_provider_switches_on_primary_error() {
        let primary = Arc::new(MockProvider {
            reply: Err("Rate limit exceeded".to_string()),
        });
        let fallback = Arc::new(MockProvider {
            reply: Ok("Recovered from fallback".to_string()),
        });
        let router = FailoverProvider::new(primary, fallback, "gemini-2.5-flash");

        let (tx, mut rx) = mpsc::channel(16);
        let msg = router.stream_turn("sys", &[], &[], tx).await.unwrap();

        assert_eq!(msg.content, "Recovered from fallback");
        assert_eq!(router.failover_count(), 1);
        let mut streamed = String::new();
        while let Some(ev) = rx.recv().await {
            if let NexusEvent::TokenChunk(c) = ev {
                streamed.push_str(&c);
            }
        }
        assert_eq!(streamed, "Recovered from fallback");
    }

    #[tokio::test]
    async fn test_failover_provider_reports_dual_failure() {
        let primary = Arc::new(MockProvider {
            reply: Err("Primary timeout".to_string()),
        });
        let fallback = Arc::new(MockProvider {
            reply: Err("Fallback 503".to_string()),
        });
        let router = FailoverProvider::new(primary, fallback, "backup-model");

        let (tx, _rx) = mpsc::channel(16);
        let err = router.stream_turn("sys", &[], &[], tx).await.unwrap_err();
        let err_str = err.to_string();
        assert!(err_str.contains("Dual-model failure"));
        assert!(err_str.contains("backup-model"));
        assert_eq!(router.failover_count(), 1);
    }
}
