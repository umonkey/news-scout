use anyhow::{Result, anyhow};
use rig::completion::{AssistantContent, CompletionModel, Message};
use rig::prelude::*;
use rig::providers::openrouter;

pub struct LlmClient {
    model: openrouter::CompletionModel,
}

impl LlmClient {
    pub fn new(api_key: &str, model: &str) -> Result<Self> {
        // Pin the HTTP client type: the provider threads its `H` parameter
        // through `completion_model`, so it cannot be inferred.
        let client: openrouter::Client = openrouter::Client::new(api_key)?;

        Ok(Self {
            model: client.completion_model(model),
        })
    }

    pub async fn complete(&self, preamble: Option<String>, user: String) -> Result<String> {
        let response = match preamble {
            Some(preamble) => {
                self.model
                    .completion_request(Message::user(user))
                    .preamble(preamble)
                    .send()
                    .await?
            }
            None => {
                self.model
                    .completion_request(Message::user(user))
                    .send()
                    .await?
            }
        };

        let text = response
            .choice
            .iter()
            .filter_map(|content| match content {
                AssistantContent::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        if text.trim().is_empty() {
            return Err(anyhow!("model returned an empty response"));
        }

        Ok(text)
    }
}
