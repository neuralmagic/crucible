//! Tracing setup for `crucible-git`: an `EnvFilter`-driven stderr subscriber plus an optional
//! OTLP/HTTP trace exporter activated only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.

use opentelemetry::KeyValue;
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::collections::HashMap;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

const SERVICE_NAME: &str = "crucible-git";

/// Flushes and shuts down the OTLP tracer provider on drop.
#[must_use]
pub struct TelemetryGuard {
    provider: Option<SdkTracerProvider>,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take()
            && let Err(e) = provider.shutdown()
        {
            tracing::debug!(error = %e, "otlp tracer provider shutdown failed");
        }
    }
}

pub fn init(run_id: Option<&str>) -> TelemetryGuard {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,rmcp=warn"));
    let fmt_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);

    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let (otel_layer, provider, failed) = match endpoint.as_deref() {
        None => (None, None, None),
        Some(endpoint) => match build_provider(endpoint, run_id) {
            Ok(provider) => {
                let tracer = provider.tracer(SERVICE_NAME);
                let layer = tracing_opentelemetry::layer()
                    .with_tracer(tracer)
                    .with_error_events_to_status(true)
                    .with_error_records_to_exceptions(true);
                (Some(layer), Some(provider), None)
            }
            Err(e) => (None, None, Some(e)),
        },
    };
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .with(otel_layer)
        .try_init();
    if let Some(endpoint) = &endpoint {
        if provider.is_some() {
            tracing::info!(%endpoint, "OTLP trace export enabled");
        }
        if let Some(e) = failed {
            tracing::warn!(
                %endpoint,
                error = format!("{e:#}"),
                "OTEL_EXPORTER_OTLP_ENDPOINT is set but the OTLP exporter failed to build; tracing to stderr only"
            );
        }
    }
    TelemetryGuard { provider }
}

fn build_provider(endpoint: &str, run_id: Option<&str>) -> anyhow::Result<SdkTracerProvider> {
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(traces_url(endpoint))
        .build()?;
    let mut attrs = vec![
        KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
        KeyValue::new("crucible.git_sha", env!("CRUCIBLE_GIT_SHA")),
    ];
    if let Some(run_id) = run_id {
        attrs.push(KeyValue::new("crucible.run_id", run_id.to_string()));
    }
    let resource = Resource::builder()
        .with_service_name(SERVICE_NAME)
        .with_attributes(attrs)
        .build();
    Ok(SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build())
}

fn traces_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/v1/traces") {
        base.to_string()
    } else {
        format!("{base}/v1/traces")
    }
}

pub(crate) fn set_parent_from_env(span: &tracing::Span) {
    let Ok(traceparent) = std::env::var("TRACEPARENT") else {
        return;
    };
    if traceparent.trim().is_empty() {
        return;
    }
    let mut carrier = HashMap::new();
    carrier.insert("traceparent".to_string(), traceparent);
    if let Ok(tracestate) = std::env::var("TRACESTATE")
        && !tracestate.trim().is_empty()
    {
        carrier.insert("tracestate".to_string(), tracestate);
    }
    let cx = TraceContextPropagator::new().extract(&carrier);
    if cx.span().span_context().is_valid() {
        let _ = span.set_parent(cx);
    }
}
