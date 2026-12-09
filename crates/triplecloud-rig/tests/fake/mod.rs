//! A fake LLM client: it answers each request from a script, or with a short text, reports the
//! same usage every time, and keeps the requests it was sent.

// Each test crate uses a part of this module, the rest being dead to it.
#![allow(dead_code, unreachable_pub)]

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use futures_util::stream;
use rig_core::{
    completion::{CompletionRequest, CompletionResponse, Usage},
    driver::{Exchange, Model, Opened, Opening, Transport},
    message::{AssistantContent, Message, Origin},
    test_utils::{MockFrame, MockScript},
};

/// The model the fake reports it is, the key of `tc.prices`.
pub const FAKE_MODEL: &str = "fake-gpt-1";
/// The input tokens of each answer.
pub const INPUT_TOKENS: u64 = 1_000;
/// The output tokens of each answer.
pub const OUTPUT_TOKENS: u64 = 100;

#[derive(Clone, Default)]
pub struct FakeLlm {
    script: Arc<Mutex<VecDeque<AssistantContent>>>,
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl FakeLlm {
    /// A fake answering with `script` in order, then with a short text.
    pub fn scripted(script: impl IntoIterator<Item = AssistantContent>) -> Self {
        Self {
            script: Arc::new(Mutex::new(script.into_iter().collect())),
            requests: Arc::default(),
        }
    }

    /// The fake as a Rig model.
    pub fn model(&self) -> Model<MockScript, Self> {
        Model::new(MockScript::new("fake"), self.clone())
    }

    /// The requests sent so far.
    pub fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// The system prompt of the last request.
    pub fn last_system_prompt(&self) -> String {
        let request = self.requests().pop().unwrap();
        match &*request.chat_history[0] {
            Message::System { content } => content.clone(),
            other => panic!("the request starts with {other:?}, not a system prompt"),
        }
    }

    /// The temperature of the last request.
    pub fn last_temperature(&self) -> Option<f64> {
        self.requests().pop().unwrap().temperature
    }
}

impl Transport<MockScript> for FakeLlm {
    fn send(&self, request: CompletionRequest, _exchange: Exchange) -> Opening<MockFrame> {
        self.requests.lock().unwrap().push(request);
        let answer = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| AssistantContent::text("Happy to help."));
        let mut origin = Origin::new("fake.api", "fake", "");
        origin.response_model = Some(FAKE_MODEL.to_owned());
        let response = CompletionResponse::new(
            vec![answer],
            Usage::new()
                .input_tokens(INPUT_TOKENS)
                .output_tokens(OUTPUT_TOKENS),
            origin,
            serde_json::Value::Null,
        );
        Opening::ready(Opened::new(stream::iter([Ok(MockFrame::Response(
            Box::new(response),
        ))])))
    }
}
