//! The adapter's hooks in a Rig run against a stub delivery service: the model a call is sent to,
//! a bucket and a guard refusing a call, each tool mode, the ticket kept without a store, and the
//! caller's span as the run's.

mod fake;
#[path = "../../triplecloud-sdk/tests/support/mod.rs"]
mod support;

use std::{
    convert::Infallible,
    marker::PhantomData,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use opentelemetry::{
    Context, Value, global,
    trace::{Span as _, TraceContextExt as _, Tracer as _, TracerProvider as _},
};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use rig_agent::{
    AgentBuilder,
    tool::{Tool, ToolContext},
};
use rig_core::message::{AssistantContent, Message, ToolName, ToolResultContent, UserContent};
use triplecloud_rig::{RigParameters, RunSession, TripleCloudRig};
use triplecloud_sdk::{
    delivery::{BundleDelivery, DeliveryOptions},
    runtime::{Runtime, RuntimeOptions},
    telemetry::attributes,
};

use self::{
    fake::FakeLlm,
    support::{
        ENVIRONMENT, PollScript, SDK_KEY, StubDelivery, TestSigner, WORKSPACE_ID, full,
        key_list_body, now, payload,
    },
};

const CONFIG: &str = "support-agent";
const PROMPT: &str = "You are a support agent.";

/// The spans of every test of this file: the global tracer provider is set once.
fn exporter() -> &'static InMemorySpanExporter {
    static EXPORTER: OnceLock<InMemorySpanExporter> = OnceLock::new();
    EXPORTER.get_or_init(|| {
        let exporter = InMemorySpanExporter::default();
        global::set_tracer_provider(
            SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .build(),
        );
        exporter
    })
}

async fn adapter(parameters: &str) -> (StubDelivery, TripleCloudRig) {
    adapter_of(&format!(r#"{{"parameters": {parameters}, "studies": []}}"#)).await
}

async fn adapter_of(document: &str) -> (StubDelivery, TripleCloudRig) {
    let signer = TestSigner::new("k1", 1);
    let service = StubDelivery::start(key_list_body(&[&signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(5, document)),
        "e5",
    ))]);
    let delivery = BundleDelivery::start(
        DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
            .with_clock(now),
    )
    .await
    .unwrap();
    let runtime = Runtime::new(delivery, RuntimeOptions::new()).unwrap();
    (
        service,
        TripleCloudRig::new(runtime, CONFIG, RigParameters::new(PROMPT)),
    )
}

#[tokio::test]
async fn a_call_goes_to_the_model_its_parameters_and_pool_choose() {
    let (_service, adapter) =
        adapter(r#"{"model": "strong", "tc.endpoints": {"strong": [{"id": "strong-eu"}]}}"#).await;
    let (default, strong, strong_eu) = (FakeLlm::default(), FakeLlm::default(), FakeLlm::default());
    let agent = AgentBuilder::new(default.model())
        .model_route("strong", strong.model())
        .model_route("strong-eu", strong_eu.model())
        .build();

    agent
        .prompt("Hi")
        .add_hook(adapter.hook(RunSession::new()))
        .await
        .unwrap();

    assert_eq!(
        [&default, &strong, &strong_eu].map(|llm| llm.requests().len()),
        [0, 0, 1]
    );
}

#[tokio::test]
async fn a_bucket_without_room_refuses_the_call() {
    let (_service, adapter) =
        adapter(r#"{"tc.rate_limits": {"default": {"batch": {"requests_per_minute": 1}}}}"#).await;
    let adapter = adapter.with_priority("batch");
    let llm = FakeLlm::default();
    let agent = AgentBuilder::new(llm.model()).build();

    for _ in 0..2 {
        let _ = agent
            .prompt("Hi")
            .add_hook(adapter.hook(RunSession::new()))
            .await;
    }

    assert_eq!(llm.requests().len(), 1);
}

#[tokio::test]
async fn a_call_settles_its_bucket_from_the_usage_it_reports() {
    // Each answer reports 1,100 tokens; a short prompt estimates far fewer.
    let (_service, adapter) =
        adapter(r#"{"tc.rate_limits": {"default": {"default": {"tokens_per_minute": 1500}}}}"#)
            .await;
    let llm = FakeLlm::default();
    let agent = AgentBuilder::new(llm.model()).build();

    for _ in 0..3 {
        let _ = agent
            .prompt("Hi")
            .add_hook(adapter.hook(RunSession::new()))
            .await;
    }

    // The second call's usage left the bucket in debt: the third is refused.
    assert_eq!(llm.requests().len(), 2);
}

/// The name of a [`CountingTool`].
trait NamedTool: Send + Sync + 'static {
    const NAME: &'static str;
}

macro_rules! named_tool {
    ($marker:ident, $name:literal) => {
        #[derive(Clone)]
        struct $marker;

        impl NamedTool for $marker {
            const NAME: &'static str = $name;
        }
    };
}

named_tool!(Lookup, "lookup");
named_tool!(Refund, "refund");
named_tool!(Search, "search");
named_tool!(Notes, "notes");

/// A tool that counts its runs.
#[derive(Clone)]
struct CountingTool<N> {
    calls: Arc<AtomicUsize>,
    name: PhantomData<N>,
}

impl<N> CountingTool<N> {
    fn new() -> Self {
        Self {
            calls: Arc::default(),
            name: PhantomData,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl<N: NamedTool + Clone> Tool for CountingTool<N> {
    const NAME: &'static str = N::NAME;
    type Args = serde_json::Value;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        format!("The {} tool", N::NAME)
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn call(&self, _: &mut ToolContext, _: Self::Args) -> Result<String, Infallible> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(format!("{} ran", N::NAME))
    }
}

fn tool_call(id: &str, name: &str) -> AssistantContent {
    AssistantContent::tool_call(id, ToolName::new(name).unwrap(), serde_json::json!({}))
}

/// The text of the tool results the model was sent last.
fn tool_results(llm: &FakeLlm) -> Vec<String> {
    llm.requests()
        .pop()
        .unwrap()
        .chat_history
        .iter()
        .filter_map(|message| match &**message {
            Message::User { content } => Some(content.clone()),
            _ => None,
        })
        .flatten()
        .filter_map(|content| match content {
            UserContent::ToolResult(result) => Some(result.content),
            _ => None,
        })
        .flatten()
        .filter_map(|content| match content {
            ToolResultContent::Text(text) => Some(text.text),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn each_tool_mode_runs_stubs_or_refuses_the_call() {
    let (_service, adapter) = adapter(
        r#"{"tc.tool_modes": {"lookup": "stub", "refund": "read_only", "search": "read_only"}}"#,
    )
    .await;
    let adapter = adapter
        .with_read_only_tools(["search"])
        .with_recorded_outputs(|tool: &str, _: &str| {
            (tool == "lookup").then(|| "order 42 shipped".to_owned())
        });
    let (lookup, refund, search, notes) = (
        CountingTool::<Lookup>::new(),
        CountingTool::<Refund>::new(),
        CountingTool::<Search>::new(),
        CountingTool::<Notes>::new(),
    );
    let llm = FakeLlm::scripted([
        tool_call("call-1", "lookup"),
        tool_call("call-2", "refund"),
        tool_call("call-3", "search"),
        tool_call("call-4", "notes"),
    ]);
    let agent = AgentBuilder::new(llm.model())
        .tool(lookup.clone())
        .tool(refund.clone())
        .tool(search.clone())
        .tool(notes.clone())
        .build();

    agent
        .prompt("Where is my order?")
        .max_turns(10)
        .add_hook(adapter.hook(RunSession::new()))
        .await
        .unwrap();

    assert_eq!(
        [
            lookup.calls(),
            refund.calls(),
            search.calls(),
            notes.calls()
        ],
        [0, 0, 1, 1]
    );
    let results = tool_results(&llm);
    assert!(
        results.contains(&"order 42 shipped".to_owned()),
        "{results:?}"
    );
    assert!(
        results
            .iter()
            .any(|result| result.contains("refund is not read-only")),
        "{results:?}"
    );
}

#[tokio::test]
async fn a_tripped_guard_stops_the_run_at_its_next_call() {
    let (_service, adapter) = adapter(r#"{"tc.guards": {"max_steps": 1}}"#).await;
    let notes = CountingTool::<Notes>::new();
    let llm = FakeLlm::scripted([tool_call("call-1", "notes")]);
    let agent = AgentBuilder::new(llm.model()).tool(notes.clone()).build();
    let hook = adapter.hook(RunSession::new());

    let error = agent
        .prompt("Take notes")
        .max_turns(10)
        .add_hook(hook)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("max_steps"), "{error}");
    assert_eq!((llm.requests().len(), notes.calls()), (1, 1));
}

#[tokio::test]
async fn a_caller_without_a_store_keeps_the_ticket_it_reads_from_the_hook() {
    let (_service, adapter) = adapter_of(
        r#"{"parameters": {}, "studies": [
            {"name": "prompt", "unit": "session", "layer": "prompt", "salt": "tone-v1",
             "fallback": {"exclude": true},
             "arms": [{"name": "concise", "slots": [0, 10000],
                       "parameters": {"system_prompt": "Be brief."}}]}
        ]}"#,
    )
    .await;
    let agent = AgentBuilder::new(FakeLlm::default().model()).build();

    let first = adapter.hook(RunSession::new().with_session_id("session-1"));
    agent.prompt("Hi").add_hook(first.clone()).await.unwrap();
    let ticket = first.ticket().unwrap();
    let second = adapter.hook(
        RunSession::new()
            .with_session_id("session-1")
            .with_ticket(ticket.clone()),
    );
    agent
        .prompt("Again")
        .add_hook(second.clone())
        .await
        .unwrap();

    assert_eq!(second.ticket(), Some(ticket));
}

fn spans_of(trace: opentelemetry::trace::TraceId) -> Vec<SpanData> {
    exporter()
        .get_finished_spans()
        .unwrap()
        .into_iter()
        .filter(|span| span.span_context.trace_id() == trace)
        .collect()
}

#[tokio::test]
async fn a_run_in_the_callers_span_is_its_trace() {
    exporter();
    let (_service, adapter) = adapter("{}").await;
    let agent = AgentBuilder::new(FakeLlm::default().model()).build();
    let caller = global::tracer_provider()
        .tracer("caller")
        .start("handle request");
    let caller_span_id = caller.span_context().span_id();
    let trace = caller.span_context().trace_id();
    let context = Context::current_with_span(caller);

    let hook = {
        let _current = context.clone().attach();
        adapter.hook(RunSession::new())
    };
    agent.prompt("Hi").add_hook(hook).await.unwrap();
    context.span().end();

    let spans = spans_of(trace);
    let call = spans.iter().find(|span| span.name == "chat").unwrap();
    assert_eq!(call.parent_span_id, caller_span_id);
    assert!(
        !spans
            .iter()
            .any(|span| span.name.starts_with("invoke_agent"))
    );
    assert_eq!(
        call.attributes
            .iter()
            .find(|attribute| attribute.key.as_str() == attributes::CONFIG_NAME)
            .map(|attribute| &attribute.value),
        Some(&Value::from(CONFIG))
    );
}

#[tokio::test]
async fn a_guard_refusal_is_stamped_on_the_refused_calls_span() {
    exporter();
    let (_service, adapter) = adapter(r#"{"tc.guards": {"max_steps": 0}}"#).await;
    let agent = AgentBuilder::new(FakeLlm::default().model()).build();
    let caller = global::tracer_provider()
        .tracer("caller")
        .start("handle request");
    let trace = caller.span_context().trace_id();
    let context = Context::current_with_span(caller);
    let hook = {
        let _current = context.clone().attach();
        adapter.hook(RunSession::new())
    };

    assert!(agent.prompt("Hi").add_hook(hook).await.is_err());

    let spans = spans_of(trace);
    let call = spans.iter().find(|span| span.name == "chat").unwrap();
    assert!(call.attributes.iter().any(|attribute| {
        attribute.key.as_str() == attributes::GUARD_TRIPPED
            && attribute.value == Value::from("max_steps")
    }));
}
