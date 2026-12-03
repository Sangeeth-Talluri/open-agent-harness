//! A scripted fake provider for tests, demos, and offline plumbing
//! verification. It plays back a fixed script of responses — it does
//! not simulate model intelligence, and results obtained with it say
//! nothing about model skill (the same honesty rule OpenSoftwareFactory
//! applies to its scripted runs).

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Mutex;

use crate::provider::Provider;
use crate::types::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptStep {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ScriptToolCall>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// Simulated cost; omit to leave cost unknown.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptToolCall {
    pub name: String,
    #[serde(default)]
    pub input: Value,
}

pub struct FakeProvider {
    steps: Mutex<std::collections::VecDeque<ScriptStep>>,
    pub calls: Mutex<Vec<ChatRequest>>,
}

impl FakeProvider {
    pub fn new(steps: Vec<ScriptStep>) -> Self {
        FakeProvider {
            steps: Mutex::new(steps.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn from_json(text: &str) -> Result<Self> {
        let steps: Vec<ScriptStep> = serde_json::from_str(text)?;
        Ok(Self::new(steps))
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        self.calls.lock().unwrap().push(req.clone());
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow!("fake provider script exhausted"))?;
        let mut content = Vec::new();
        if let Some(t) = &step.text {
            if !t.is_empty() {
                content.push(Content::text(t));
            }
        }
        for (i, call) in step.tool_calls.iter().enumerate() {
            content.push(Content::ToolUse {
                thought_signature: None,
                id: format!("fake-call-{}-{}", self.calls.lock().unwrap().len(), i),
                name: call.name.clone(),
                input: call.input.clone(),
            });
        }
        let stop = if step.tool_calls.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        };
        Ok(ChatResponse {
            message: Message {
                role: Role::Assistant,
                content,
            },
            usage: Usage {
                input_tokens: step.input_tokens,
                output_tokens: step.output_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            stop_reason: stop,
            cost_usd: step.cost_usd,
        })
    }
}
