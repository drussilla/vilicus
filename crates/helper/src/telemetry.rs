//! Only typed identifiers and fixed labels may cross the exporter boundary.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use opentelemetry::trace::{Span, Status, TraceContextExt, Tracer, TracerProvider};
use opentelemetry::{Context, ContextGuard, KeyValue};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider, SpanData, SpanExporter};
use vilicus_protocol::{AgentProvider, DiagnosticEvent, Uuid};

static TRACER: OnceLock<SdkTracer> = OnceLock::new();
static PROVIDER: Mutex<Option<SdkTracerProvider>> = Mutex::new(None);

pub(crate) struct Tracing;

impl Drop for Tracing {
    fn drop(&mut self) {
        shutdown();
    }
}

// Tray Quit and update hand-over exit without dropping the guard. Drain the batch
// once, with a bounded wait even if the collector is unreachable.
pub(crate) fn shutdown() {
    if let Some(provider) = PROVIDER.lock().unwrap().take()
        && provider
            .shutdown_with_timeout(Duration::from_secs(2))
            .is_err()
    {
        crate::log::line("OpenTelemetry could not flush all spans");
    }
}

pub(crate) fn enabled() -> bool {
    std::env::var("VILICUS_OTEL").as_deref() == Ok("1")
}

pub(crate) fn init() -> Option<Tracing> {
    if !enabled()
        || std::env::var("OTEL_SDK_DISABLED").is_ok_and(|s| s.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    // A zero interval spins the SDK worker. Reject impossible channel capacities
    // before the SDK constructs its bounded queue.
    let number = |name| std::env::var(name).ok()?.parse::<u64>().ok();
    if number("OTEL_BSP_SCHEDULE_DELAY") == Some(0)
        || number("OTEL_BSP_MAX_QUEUE_SIZE").is_some_and(|size| {
            size == 0 || size > (isize::MAX as usize / size_of::<SpanData>()) as u64
        })
        || number("OTEL_BSP_MAX_EXPORT_BATCH_SIZE") == Some(0)
    {
        crate::log::line("Invalid OTLP batch settings, tracing disabled");
        return None;
    }
    let Some(endpoint) = trace_endpoint(
        std::env::var_os("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
        std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT"),
    ) else {
        crate::log::line("Invalid OTLP endpoint, tracing disabled");
        return None;
    };
    let Some(builder) = otlp(SdkTracerProvider::builder(), endpoint) else {
        crate::log::line("OpenTelemetry exporter setup failed, tracing disabled");
        return None;
    };
    let provider = builder.build();
    TRACER.set(provider.tracer("vilicus-helper")).ok()?;
    *PROVIDER.lock().unwrap() = Some(provider);
    Some(Tracing)
}

// The SDK silently falls back on a parse error but still attaches the headers.
// Select once and pass an explicit URL so a typo cannot change the collector.
fn trace_endpoint(
    traces: Option<std::ffi::OsString>,
    base: Option<std::ffi::OsString>,
) -> Option<reqwest::Url> {
    let append_path = traces.is_none();
    let raw = traces
        .or(base)
        .unwrap_or_else(|| "http://localhost:4318".into());
    let raw = raw.to_str()?;
    // URL parsers can repair a missing authority or strip embedded whitespace.
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || authority.is_empty()
        || authority.contains('@')
        || authority.ends_with(':')
        || raw.contains(['\\', '#'])
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let mut url = reqwest::Url::parse(raw).ok()?;
    if append_path {
        url.path_segments_mut()
            .ok()?
            .pop_if_empty()
            .extend(["v1", "traces"]);
    }
    Some(url)
}

// OTLP 0.32's built-in reqwest client uses 0.13. Keep 0.12's ring provider
// and native certificate roots, including SSL_CERT_FILE for private collectors.
#[derive(Debug)]
struct CollectorClient(reqwest::blocking::Client);

#[async_trait::async_trait]
impl HttpClient for CollectorClient {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let mut response = self.0.execute(request.try_into()?)?.error_for_status()?;
        let headers = std::mem::take(response.headers_mut());
        let mut reply = Response::builder()
            .status(response.status())
            .body(response.bytes()?)?;
        *reply.headers_mut() = headers;
        Ok(reply)
    }
}

fn otlp(
    builder: opentelemetry_sdk::trace::TracerProviderBuilder,
    endpoint: reqwest::Url,
) -> Option<opentelemetry_sdk::trace::TracerProviderBuilder> {
    // Any custom header could carry credentials, including vendor-specific keys.
    if endpoint.scheme() == "http"
        && [
            "OTEL_EXPORTER_OTLP_HEADERS",
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
    {
        crate::log::line("OTLP headers require HTTPS");
        return None;
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_http_client(CollectorClient(client))
        .with_endpoint(endpoint.to_string());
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
    let mut builder = SdkTracerProvider::builder()
        .with_max_attributes_per_span(128)
        .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOn)
        .with_simple_exporter(exporter);
    if let Some(endpoint) = endpoint {
        let url = trace_endpoint(Some(endpoint.into()), None).expect("valid test endpoint");
        builder = otlp(builder, url).expect("build OTLP exporter");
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
                "OpenTelemetry collector responded successfully"
            });
        }
        result
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.exporter.set_resource(resource);
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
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

pub(crate) struct HookTrace {
    pub context: Context,
    agent: AgentProvider,
    previous: Option<Uuid>,
    conversation: Option<Uuid>,
}

impl HookTrace {
    pub fn capture(
        agent: AgentProvider,
        previous: Option<Uuid>,
        conversation: Option<Uuid>,
    ) -> Self {
        annotate_agent(agent, conversation);
        Self {
            context: Context::current(),
            agent,
            previous,
            conversation,
        }
    }

    pub fn annotate_effect(&self, effect: &crate::claude::Effect) {
        use crate::claude::{Effect, FailReason};
        // /clear can replace the conversation before the old delivery is reported.
        let id = if matches!(effect, Effect::Failed(_, FailReason::ThreadEnded)) {
            self.previous
        } else {
            self.conversation
        };
        annotate_agent(self.agent, id);
    }
}

pub(crate) fn annotate_agent(agent: AgentProvider, conversation: Option<Uuid>) {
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
#[path = "../tests/common/otel.rs"]
pub(crate) mod otel;

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use vilicus_protocol::ClaudeState;

    #[test]
    fn selects_only_the_configured_trace_destination() {
        let base = "https://collector.example/tenant/";
        let traces = "https://traces.example/custom";
        assert_eq!(
            trace_endpoint(None, None).unwrap().as_str(),
            "http://localhost:4318/v1/traces"
        );
        assert_eq!(
            trace_endpoint(None, Some(base.into())).unwrap().as_str(),
            "https://collector.example/tenant/v1/traces"
        );
        assert_eq!(
            trace_endpoint(Some(traces.into()), Some("invalid".into()))
                .unwrap()
                .as_str(),
            traces
        );
        for bad in [
            "",
            "/v1/traces",
            "https:///path",
            "https:wrong://host",
            "https://bad host",
            "https://host:99999",
            "https://user:pass@host",
            "ftp://host",
        ] {
            assert!(trace_endpoint(Some(bad.into()), Some(base.into())).is_none());
            assert!(trace_endpoint(None, Some(bad.into())).is_none());
        }
    }

    #[test]
    fn skips_disabled_or_unsafe_export_settings() {
        const CHILD: &str = "VILICUS_TEST_REJECT_OTLP";
        if std::env::var_os(CHILD).is_some() {
            assert!(enabled());
            assert!(init().is_none());
            return;
        }
        for (key, value) in [
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "https://bad host/v1/traces",
            ),
            ("OTEL_SDK_DISABLED", "TRUE"),
            ("OTEL_BSP_SCHEDULE_DELAY", "0"),
            ("OTEL_BSP_MAX_QUEUE_SIZE", "18446744073709551615"),
            ("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", "0"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "authorization=fixture"),
            ("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-vendor-key=fixture"),
        ] {
            let status =
                otel::test_command("telemetry::tests::skips_disabled_or_unsafe_export_settings")
                    .env(CHILD, "1")
                    .env("VILICUS_OTEL", "1")
                    .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318")
                    .env(key, value)
                    .status()
                    .unwrap();
            assert!(status.success(), "{key}");
        }
    }

    #[test]
    fn hub_shutdown_delivers_the_span_over_tls_before_drop() {
        use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
        use prost::Message;
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
        };

        // Use the production initializer in a fresh process with a private test root.
        const TEST: &str = "telemetry::tests::hub_shutdown_delivers_the_span_over_tls_before_drop";
        if std::env::var_os("VILICUS_TEST_OTEL_CHILD").is_some() {
            let env = crate::direnv::base_env();
            for key in [
                "VILICUS_OTEL",
                "OTEL_EXPORTER_OTLP_HEADERS",
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            ] {
                assert!(
                    !env.iter().any(|(name, _)| name.eq_ignore_ascii_case(key)),
                    "{key}"
                );
            }
            let guard = init().unwrap();
            crate::Hub::new(Default::default()).shutdown();
            // The Quit and update paths call process::exit without dropping the guard.
            std::mem::forget(guard);
            return;
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let identity = rcgen::generate_simple_self_signed(vec![addr.ip().to_string()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("test.pem");
        std::fs::write(&root, identity.cert.pem()).unwrap();
        #[allow(
            deprecated,
            reason = "use the workspace ring provider for the loopback test"
        )]
        let config = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der())
                .into(),
        )
        .unwrap();
        let mut child = otel::test_command(TEST)
            .env("VILICUS_TEST_OTEL_CHILD", "1")
            .env("VILICUS_OTEL", "1")
            .env("SSL_CERT_FILE", &root)
            .env("NO_PROXY", "127.0.0.1")
            .env("OTEL_TRACES_SAMPLER", "always_on")
            .env("OTEL_EXPORTER_OTLP_HEADERS", "x-test=test-only")
            .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
            .env(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                format!("https://{addr}/v1/traces"),
            )
            .spawn()
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let socket = loop {
            if let Ok((socket, _)) = listener.accept() {
                break socket;
            }
            if child.try_wait().unwrap().is_some() || std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("shutdown did not connect to the test collector");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let server = rustls::ServerConnection::new(config.into()).unwrap();
        let mut stream = BufReader::new(rustls::StreamOwned::new(server, socket));
        let headers: Vec<_> = stream
            .by_ref()
            .lines()
            .map(Result::unwrap)
            .take_while(|line| !line.is_empty())
            .collect();
        let length: usize = headers
            .iter()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        let tls = stream.get_mut();
        tls.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\n\r\n",
        )
        .unwrap();
        tls.flush().unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(headers[0], "POST /v1/traces HTTP/1.1");
        assert!(
            headers
                .iter()
                .any(|line| line.eq_ignore_ascii_case("x-test: test-only"))
        );
        let request = ExportTraceServiceRequest::decode(body.as_slice()).unwrap();
        assert!(
            request
                .resource_spans
                .iter()
                .flat_map(|r| &r.scope_spans)
                .flat_map(|s| &s.spans)
                .any(|s| s.name == "vilicus.hub.init")
        );
    }

    #[test]
    fn only_agent_spawns_have_gen_ai_attributes() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_max_attributes_per_span(128)
            .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOn)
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
            .with_max_attributes_per_span(128)
            .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOn)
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
            .with_max_attributes_per_span(128)
            .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOn)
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
