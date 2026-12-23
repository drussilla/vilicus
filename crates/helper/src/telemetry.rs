//! Only typed identifiers and fixed labels may cross the exporter boundary.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use opentelemetry::trace::{Span, Status, TraceContextExt, Tracer, TracerProvider};
use opentelemetry::{Context, ContextGuard, KeyValue};
use opentelemetry_otlp::{Protocol, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider, SpanData, SpanExporter};
use vilicus_protocol::{AgentProvider, DiagnosticEvent, Uuid};

static TRACER: OnceLock<SdkTracer> = OnceLock::new();

pub(crate) struct Tracing(SdkTracerProvider);

impl Drop for Tracing {
    fn drop(&mut self) {
        if self.0.shutdown().is_err() {
            crate::log::line("OpenTelemetry could not flush all spans");
        }
    }
}

pub(crate) fn init() -> Option<Tracing> {
    if std::env::var("VILICUS_OTEL").as_deref() != Ok("1") {
        return None;
    }
    let Some(builder) = otlp(SdkTracerProvider::builder(), None) else {
        crate::log::line("OpenTelemetry exporter setup failed, tracing disabled");
        return None;
    };
    let provider = builder.build();
    TRACER.set(provider.tracer("vilicus-helper")).ok()?;
    Some(Tracing(provider))
}

fn otlp(
    builder: opentelemetry_sdk::trace::TracerProviderBuilder,
    endpoint: Option<String>,
) -> Option<opentelemetry_sdk::trace::TracerProviderBuilder> {
    let mut exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(Duration::from_secs(3));
    if let Some(endpoint) = endpoint {
        exporter = exporter.with_endpoint(endpoint);
    }
    Some(
        builder
            .with_resource(
                Resource::builder_empty()
                    .with_service_name("vilicus")
                    .build(),
            )
            .with_batch_exporter(Collector {
                exporter: exporter.build().ok()?,
                failed: AtomicBool::new(false),
            }),
    )
}

#[doc(hidden)]
pub fn test_tracing(
    exporter: impl SpanExporter + 'static,
    endpoint: Option<String>,
) -> SdkTracerProvider {
    let mut builder = SdkTracerProvider::builder().with_simple_exporter(exporter);
    if endpoint.is_some() {
        builder = otlp(builder, endpoint).expect("build OTLP exporter");
    }
    let provider = builder.build();
    TRACER.set(provider.tracer("vilicus-helper")).unwrap();
    provider
}

#[derive(Debug)]
struct Collector {
    exporter: opentelemetry_otlp::SpanExporter,
    failed: AtomicBool,
}

impl SpanExporter for Collector {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let result = self.exporter.export(batch).await;
        let failed = result.is_err();
        if self.failed.swap(failed, Ordering::Relaxed) != failed {
            crate::log::line(if failed {
                "OpenTelemetry export failed"
            } else {
                "OpenTelemetry export resumed"
            });
        }
        result
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.exporter.set_resource(resource);
    }

    fn shutdown_with_timeout(&mut self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }
}

pub(crate) enum Operation<'a> {
    Hub,
    Controller(bool),
    Spawn(Uuid, Option<AgentProvider>),
    Ended(Uuid),
    Stuck(Uuid),
    LeftStart(Uuid),
    Delivered(Uuid, Uuid),
    Failed(Uuid, Uuid, crate::claude::FailReason),
    Hook(Uuid, Uuid),
    Diagnostic(Uuid, &'a DiagnosticEvent),
}

fn agent_name(agent: AgentProvider) -> KeyValue {
    KeyValue::new(
        "gen_ai.agent.name",
        match agent {
            AgentProvider::Claude => "Claude Code",
            AgentProvider::Codex => "Codex CLI",
        },
    )
}

pub(crate) fn annotate_agent(
    guard: &Option<ContextGuard>,
    claude: &crate::claude::Claude,
    id: Uuid,
) {
    if guard.is_some()
        && let Some((agent, conversation)) = claude.telemetry_agent(id)
    {
        let context = Context::current();
        let span = context.span();
        span.set_attribute(agent_name(agent));
        if let Some(conversation) = conversation.filter(|id| !id.is_nil()) {
            span.set_attribute(KeyValue::new(
                "gen_ai.conversation.id",
                conversation.to_string(),
            ));
        }
    }
}

impl Operation<'_> {
    pub(crate) fn enter(self) -> Option<ContextGuard> {
        Some(self.attach(TRACER.get()?))
    }

    fn attach(self, tracer: &SdkTracer) -> ContextGuard {
        let name = match self {
            Self::Hub => "vilicus.hub.init",
            Self::Controller(_) => "vilicus.controller.start",
            Self::Ended(_) => "vilicus.session.ended",
            Self::Spawn(..) => "vilicus.session.spawn",
            Self::Stuck(_) => "vilicus.session.stuck",
            Self::LeftStart(_) => "vilicus.session.left_start",
            Self::Delivered(..) => "vilicus.message.delivered",
            Self::Failed(..) => "vilicus.message.failed",
            Self::Hook(..) => "vilicus.hook.apply",
            Self::Diagnostic(..) => "vilicus.diagnostic.write",
        };
        let mut attributes = Vec::new();
        let session = |id: Uuid| KeyValue::new("vilicus.session.id", id.to_string());
        match self {
            Self::Hub => {}
            Self::Controller(restart) => attributes.push(KeyValue::new("vilicus.restart", restart)),
            Self::Spawn(id, agent) => {
                attributes.push(session(id));
                if let Some(agent) = agent {
                    attributes.push(agent_name(agent));
                }
            }
            Self::Ended(id) | Self::Stuck(id) | Self::LeftStart(id) => attributes.push(session(id)),
            Self::Delivered(id, message) | Self::Failed(id, message, _) => {
                attributes.push(session(id));
                attributes.push(KeyValue::new("vilicus.message.id", message.to_string()));
            }
            Self::Hook(id, frame) => {
                attributes.push(session(id));
                attributes.push(KeyValue::new("vilicus.frame.id", frame.to_string()));
            }
            Self::Diagnostic(id, event) => {
                attributes.push(session(id));
                if let Some(frame) = event.frame {
                    attributes.push(KeyValue::new("vilicus.frame.id", frame.to_string()));
                }
                if let Some(message) = event.message_id {
                    attributes.push(KeyValue::new("vilicus.message.id", message.to_string()));
                }
                if let Some(state) = &event.state {
                    attributes.push(KeyValue::new("vilicus.state", format!("{state:?}")));
                }
            }
        }
        let mut span = tracer
            .span_builder(name)
            .with_attributes(attributes)
            .start(tracer);
        if let Self::Failed(_, _, reason) = self {
            span.set_attribute(KeyValue::new("error.type", format!("{reason:?}")));
            span.set_status(Status::error("message delivery failed"));
        }
        Context::current_with_span(span).attach()
    }

    pub(crate) fn run<T, E>(self, action: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        self.run_with(TRACER.get(), action)
    }

    fn run_with<T, E>(
        self,
        tracer: Option<&SdkTracer>,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let guard = tracer.map(|tracer| self.attach(tracer));
        let result = action();
        if guard.is_some() && result.is_err() {
            Context::current()
                .span()
                .set_status(Status::error("operation failed"));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use vilicus_protocol::ClaudeState;

    #[test]
    fn only_agent_spawns_have_gen_ai_attributes() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("test");
        for agent in [
            None,
            Some(AgentProvider::Codex),
            Some(AgentProvider::Claude),
        ] {
            drop(Operation::Spawn(Uuid::new_v4(), agent).attach(&tracer));
        }
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 3);
        for (span, expected) in spans
            .iter()
            .zip([None, Some("Codex CLI"), Some("Claude Code")])
        {
            let attrs: Vec<_> = span
                .attributes
                .iter()
                .filter(|a| a.key.as_str().starts_with("gen_ai."))
                .cloned()
                .collect();
            assert_eq!(
                attrs,
                expected
                    .map(|name| KeyValue::new("gen_ai.agent.name", name))
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn diagnostic_is_a_child_of_the_hook_and_omits_free_text() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("test");
        let id = Uuid::new_v4();
        let frame = Uuid::new_v4();
        let message = Uuid::new_v4();
        let event = DiagnosticEvent {
            at: 0,
            stage: "private stage".into(),
            hook: Some("private payload".into()),
            frame: Some(frame),
            message_id: Some(message),
            related_session: None,
            state: Some(ClaudeState::Waiting),
        };
        {
            let _hook = Operation::Hook(id, frame).attach(&tracer);
            let result = Operation::Diagnostic(id, &event)
                .run_with(Some(&tracer), || Err::<(), _>("private error"));
            assert_eq!(result, Err("private error"));
        }
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);
        let child = &spans[0];
        let parent = &spans[1];
        assert_eq!(parent.name, "vilicus.hook.apply");
        assert_eq!(child.name, "vilicus.diagnostic.write");
        assert_eq!(child.parent_span_id, parent.span_context.span_id());
        assert_eq!(
            child.span_context.trace_id(),
            parent.span_context.trace_id()
        );
        assert_eq!(child.status, Status::error("operation failed"));
        assert_eq!(
            child.attributes,
            vec![
                KeyValue::new("vilicus.session.id", id.to_string()),
                KeyValue::new("vilicus.frame.id", frame.to_string()),
                KeyValue::new("vilicus.message.id", message.to_string()),
                KeyValue::new("vilicus.state", "Waiting"),
            ]
        );
    }

    #[test]
    fn disabled_tracing_preserves_the_callers_span_and_result() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        {
            let _parent = Operation::Hub.attach(&provider.tracer("test"));
            let result = Operation::Controller(false).run_with(None, || Err::<(), _>("failed"));
            assert_eq!(result, Err("failed"));
        }
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].status, Status::Unset);
    }
}
