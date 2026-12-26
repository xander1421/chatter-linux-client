//! Test backend: plays back fixed replies and records what it was asked.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::ai_protocol::{
    AvailableModel, BackendError, ChatMessage, ChatResponse, GenerateParams, LocalAIBackend,
};

/// `(model, messages)` of every chat request, in order.
pub(crate) type Requests = Arc<Mutex<Vec<(String, Vec<ChatMessage>)>>>;

pub struct ScriptedBackend {
    replies: Mutex<VecDeque<Result<String, BackendError>>>,
    models: Vec<String>,
    pub(crate) requests: Requests,
}

impl ScriptedBackend {
    pub(crate) fn new(replies: Vec<Result<&str, BackendError>>, models: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().map(|r| r.map(str::to_string)).collect()),
            models: models.iter().map(|m| m.to_string()).collect(),
            requests: Requests::default(),
        }
    }
}

impl LocalAIBackend for ScriptedBackend {
    async fn health_check(&self) -> Result<bool, BackendError> {
        Ok(true)
    }

    async fn chat(
        &self,
        model: &str,
        messages: &[ChatMessage],
        _params: &GenerateParams,
    ) -> Result<ChatResponse, BackendError> {
        self.requests
            .lock()
            .unwrap()
            .push((model.to_string(), messages.to_vec()));
        let content = self.replies.lock().unwrap().pop_front().unwrap()?;
        Ok(ChatResponse {
            content,
            prompt_tokens: None,
            completion_tokens: None,
            model: model.to_string(),
        })
    }

    async fn embed(&self, _model: &str, _texts: &[String]) -> Result<Vec<Vec<f32>>, BackendError> {
        Err(BackendError::Unsupported("scripted"))
    }

    async fn list_models(&self) -> Result<Vec<AvailableModel>, BackendError> {
        Ok(self
            .models
            .iter()
            .map(|name| AvailableModel {
                name: name.clone(),
                size: None,
                quantization: None,
                family: None,
                parameter_size: None,
                digest: None,
            })
            .collect())
    }

    async fn pull_model(&self, _name: &str) -> Result<(), BackendError> {
        Err(BackendError::Unsupported("scripted"))
    }

    async fn delete_model(&self, _name: &str) -> Result<(), BackendError> {
        Err(BackendError::Unsupported("scripted"))
    }

    fn name(&self) -> &'static str {
        "scripted"
    }
}
