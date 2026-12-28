#[cfg(windows)]
#[allow(dead_code)]
mod common;

#[path = "common/otel.rs"]
mod otel;

use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};
use std::time::{Duration, Instant};
#[cfg(not(windows))]
use vilicus_protocol::{ClaudeState, Uuid};

#[cfg(windows)]
#[allow(unused_imports, dead_code)]
mod agent {
    use super::{SpanData, common};
    include!("common/typing.rs");

    pub fn exercise(exporter: &opentelemetry_sdk::trace::InMemorySpanExporter) -> Vec<SpanData> {
        let dir = tempfile::tempdir().unwrap();
        let mut config = claude_config(dir.path());
        config.stuck_after = Duration::from_secs(1);
        let hub = configured_hub(dir.path(), false, config);
        let id = hub.spawn(worker("Acme", "--fake-trust")).unwrap().id;
        let mut viewer = Viewer::new(&hub, id);
        claude_until(&hub, id, "startup timeout", |c| c.stuck);
        until(TIMEOUT, "trust prompt", || {
            viewer.text().contains("Trust this folder?").then_some(())
        });
        assert!(hub.write(id, b"1\r".to_vec()));
        assert!(!state_until(&hub, id, ClaudeState::Idle).stuck);
        let conversation = record(dir.path(), id)["claude_session"]
            .as_str()
            .unwrap()
            .to_owned();
        let sent = hub
            .queue_message(id, acme(), "private-otel-canary".into(), false)
            .unwrap();
        claude_until(&hub, id, "reply", |c| c.turns == 1);

        let deaf = hub.spawn(worker("Acme", "--fake-deaf")).unwrap().id;
        state_until(&hub, deaf, ClaudeState::Idle);
        let missed = hub
            .queue_message(deaf, acme(), "private-otel-canary".into(), false)
            .unwrap();
        until(TIMEOUT, "delivery failure", || {
            hub.test_failures().contains(&(deaf, missed)).then_some(())
        });

        let spans = exporter.get_finished_spans().unwrap();
        let attr = |span: &SpanData, key: &str| {
            span.attributes
                .iter()
                .find(|a| a.key.as_str() == key)
                .map(|a| a.value.to_string())
        };
        let find = |name: &str, session: Uuid, message: Option<Uuid>| {
            spans
                .iter()
                .find(|s| {
                    s.name == name
                        && attr(s, "vilicus.session.id") == Some(session.to_string())
                        && attr(s, "vilicus.message.id") == message.map(|id| id.to_string())
                })
                .unwrap_or_else(|| panic!("missing {name}"))
                .clone()
        };
        let stuck = find("vilicus.session.stuck", id, None);
        let recovered = find("vilicus.session.left_start", id, None);
        assert!(stuck.start_time < recovered.start_time);
        let delivered = find("vilicus.message.delivered", id, Some(sent));
        let failed = find("vilicus.message.failed", deaf, Some(missed));
        let hook = spans
            .iter()
            .find(|s| {
                s.name == "vilicus.hook.apply"
                    && s.span_context.trace_id() == delivered.span_context.trace_id()
                    && s.span_context.span_id() == delivered.parent_span_id
            })
            .unwrap()
            .clone();
        assert_ne!(conversation, id.to_string());
        for span in [&hook, &delivered] {
            assert_eq!(
                attr(span, "gen_ai.conversation.id").as_deref(),
                Some(conversation.as_str())
            );
        }
        assert!(matches!(
            failed.status,
            opentelemetry::trace::Status::Error { .. }
        ));
        assert_eq!(
            attr(&failed, "error.type").as_deref(),
            Some("UnconfirmedDraft")
        );
        let selected = vec![stuck, recovered, hook, delivered, failed];
        for span in &selected {
            assert_eq!(
                attr(span, "gen_ai.agent.name").as_deref(),
                Some("Claude Code")
            );
        }
        selected
    }
}

#[cfg(windows)]
#[test]
fn agent_lifecycle() {
    exercise(None);
}

fn exercise(endpoint: Option<String>) -> Vec<SpanData> {
    let exporter = InMemorySpanExporter::default();
    let provider = vilicus_helper::test_tracing(exporter.clone(), endpoint);
    #[cfg(windows)]
    let selected = agent::exercise(&exporter);
    #[cfg(not(windows))]
    let selected = {
        let dir = tempfile::tempdir().unwrap();
        vilicus_helper::diagnostics::record(
            dir.path(),
            Uuid::new_v4(),
            "private-otel-canary",
            None,
            Some(ClaudeState::Waiting),
        );
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "vilicus.diagnostic.write");
        spans
    };
    for span in exporter.get_finished_spans().unwrap() {
        for a in span.attributes {
            let key = a.key.as_str();
            assert!(!key.contains("token"));
            if key.starts_with("gen_ai.") {
                assert!(matches!(
                    key,
                    "gen_ai.agent.name" | "gen_ai.conversation.id"
                ));
            }
            assert!(!a.value.to_string().contains("private-otel-canary"));
        }
    }
    provider.force_flush().unwrap();
    provider.shutdown().unwrap();
    selected
}

fn jaeger() -> testcontainers::ContainerRequest<testcontainers::GenericImage> {
    use testcontainers::{
        GenericImage, ImageExt,
        core::{IntoContainerPort, WaitFor, wait::HttpWaitStrategy},
    };
    const TAG: &str =
        "2.17.0@sha256:6266573208d665ce5c17483bce0a75d0806480d92c84766d288d0aee885ce708";
    GenericImage::new("jaegertracing/jaeger", TAG)
        .with_exposed_port(4318.tcp())
        .with_exposed_port(16686.tcp())
        .with_wait_for(WaitFor::http(
            HttpWaitStrategy::new("/")
                .with_port(16686.tcp())
                .with_expected_status_code(200u16),
        ))
        // The OTLP receiver starts independently. Its POST-only route rejects GET.
        .with_wait_for(WaitFor::http(
            HttpWaitStrategy::new("/v1/traces")
                .with_port(4318.tcp())
                .with_expected_status_code(405u16),
        ))
        .with_mapped_port(0, 4318.tcp())
        .with_mapped_port(0, 16686.tcp())
        .with_host_config_modifier(|config| {
            for bindings in config
                .port_bindings
                .iter_mut()
                .flat_map(|ports| ports.values_mut())
                .flatten()
            {
                for binding in bindings {
                    binding.host_ip = Some("127.0.0.1".into());
                }
            }
        })
}

#[test]
fn jaeger_is_pinned_and_waits_for_both_services() {
    let image = jaeger();
    let descriptor = image.descriptor();
    let digest = descriptor
        .strip_prefix("jaegertracing/jaeger:2.17.0@sha256:")
        .unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(image.ready_conditions().len(), 2);
}

fn query_traces(url: &str) -> Result<String, ureq::Error> {
    match ureq::get(url)
        .config()
        .timeout_global(Some(Duration::from_secs(4)))
        .build()
        .call()
    {
        // An empty result goes through the same deadline and backoff as a partial trace.
        Err(ureq::Error::StatusCode(404)) => Ok(String::new()),
        response => response?.body_mut().read_to_string(),
    }
}

#[test]
fn only_missing_traces_are_retried() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api/v3/traces", server.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        for (status, body) in [
            ("404 Not Found", "No traces found"),
            ("200 OK", "{}"),
            ("500 Error", ""),
        ] {
            let (mut socket, _) = server.accept().unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).unwrap() > 0);
            write!(
                socket,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    assert!(query_traces(&url).unwrap().is_empty());
    assert_eq!(query_traces(&url).unwrap(), "{}");
    assert!(matches!(
        query_traces(&url),
        Err(ureq::Error::StatusCode(500))
    ));
    worker.join().unwrap();
}

#[test]
fn jaeger_child_drops_inherited_exporter_settings() {
    const TEST: &str = "jaeger_child_drops_inherited_exporter_settings";
    const STAGE: &str = "VILICUS_TEST_OTEL_STAGE";
    const KEYS: [&str; 4] = [
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        "OTEL_EXPORTER_OTLP_COMPRESSION",
        "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION",
    ];
    // Simulate a developer shell without changing this process's environment.
    let status = match std::env::var(STAGE).as_deref() {
        Ok("clean") => {
            for key in KEYS {
                assert!(std::env::var_os(key).is_none(), "{key}");
            }
            return;
        }
        Ok("shell") => otel::test_command(TEST).env(STAGE, "clean").status(),
        _ => std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST])
            .env(STAGE, "shell")
            .envs(KEYS.map(|key| (key, "fixture")))
            .status(),
    };
    assert!(status.unwrap().success());
}

#[test]
#[ignore = "requires Docker"]
fn otel_e2e() {
    use testcontainers::{core::IntoContainerPort, runners::SyncRunner};
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};
    if std::env::var_os("VILICUS_TEST_JAEGER_CHILD").is_none() {
        let status = otel::test_command("otel_e2e")
            .arg("--ignored")
            .env("VILICUS_TEST_JAEGER_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let container = jaeger().start().unwrap();
    let port = |p: u16| container.get_host_port_ipv4(p.tcp()).unwrap();
    let ui = format!("http://127.0.0.1:{}", port(16686));
    let start = (OffsetDateTime::now_utc() - time::Duration::seconds(5))
        .format(&Rfc3339)
        .unwrap();
    let expected = exercise(Some(format!("http://127.0.0.1:{}/v1/traces", port(4318))));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let end = OffsetDateTime::now_utc().format(&Rfc3339).unwrap();
        let url = format!(
            "{ui}/api/v3/traces?query.service_name=vilicus&query.num_traces=100&query.start_time_min={start}&query.start_time_max={end}"
        );
        let raw = query_traces(&url).unwrap();
        assert!(!raw.contains("private-otel-canary"));
        let rows: Vec<serde_json::Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let received: Vec<_> = rows
            .iter()
            .flat_map(|row| {
                row["result"]["resourceSpans"]
                    .as_array()
                    .into_iter()
                    .flatten()
            })
            .flat_map(|resource| resource["scopeSpans"].as_array().into_iter().flatten())
            .flat_map(|scope| scope["spans"].as_array().into_iter().flatten())
            .collect();
        let missing = expected.iter().find(|span| {
            !received.iter().any(|s| {
                s["name"] == span.name.as_ref()
                    && s["traceId"] == span.span_context.trace_id().to_string()
                    && s["spanId"] == span.span_context.span_id().to_string()
                    && (span.parent_span_id == opentelemetry::trace::SpanId::INVALID
                        || s["parentSpanId"] == span.parent_span_id.to_string())
                    && (!matches!(span.status, opentelemetry::trace::Status::Error { .. })
                        || s["status"]["code"] == 2)
                    && span.attributes.iter().all(|a| {
                        s["attributes"].as_array().unwrap().iter().any(|v| {
                            v["key"] == a.key.as_str()
                                && v["value"]["stringValue"] == a.value.to_string()
                        })
                    })
            })
        });
        let Some(missing) = missing else {
            let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
            std::fs::create_dir_all(&target).unwrap();
            let path = target.join("otel-spans.json");
            std::fs::write(&path, serde_json::to_vec_pretty(&received).unwrap()).unwrap();
            println!("Captured {} spans in {}", received.len(), path.display());
            break;
        };
        assert!(
            Instant::now() < deadline,
            "Jaeger missing or mismatched {} among {} spans",
            missing.name,
            received.len()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    if let Some(path) = std::env::var_os("VILICUS_TEST_REPORT") {
        let mut report = String::from("### Jaeger verified spans\n\n");
        for span in &expected {
            report.push_str(&format!(
                "* `{}` in trace `{}`\n",
                span.name,
                span.span_context.trace_id()
            ));
        }
        std::fs::write(path, report).unwrap();
    }
    if std::env::var("VILICUS_OTEL_SCREENSHOTS").as_deref() == Ok("1") {
        let mut capture = std::process::Command::new("node");
        capture
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/tests/capture-otel-traces.cjs"
            ))
            .arg(&ui);
        for span in &expected {
            capture
                .arg(span.name.as_ref())
                .arg(span.span_context.trace_id().to_string());
        }
        assert!(capture.status().expect("start Node.js").success());
    }
    for span in expected {
        println!(
            "Verified {} {ui}/trace/{}",
            span.name,
            span.span_context.trace_id()
        );
    }
}
