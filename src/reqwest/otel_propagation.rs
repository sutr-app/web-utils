use http::Extensions;
use opentelemetry_http::HeaderInjector;
use reqwest::header::HeaderMap;
use reqwest::{Request, Response};
use reqwest_middleware::{Middleware, Next, Result};
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// Writes the OpenTelemetry context of the current tracing span into `headers`
/// using the globally registered text map propagator (W3C `traceparent` etc.).
pub fn inject_current_context(headers: &mut HeaderMap) {
    let cx = tracing::Span::current().context();
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&cx, &mut HeaderInjector(headers));
    });
}

/// Propagates the trace context of the current span to the downstream server.
///
/// Register it after `reqwest_tracing::TracingMiddleware` so that the current
/// span is the per-request client span and the server becomes its child.
#[derive(Debug, Clone, Copy, Default)]
pub struct OtelPropagationMiddleware;

#[async_trait::async_trait]
impl Middleware for OtelPropagationMiddleware {
    async fn handle(
        &self,
        mut req: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response> {
        inject_current_context(req.headers_mut());
        next.run(req, extensions).await
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::propagation::TraceContextPropagator;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use tracing::subscriber::DefaultGuard;
    use tracing_subscriber::layer::SubscriberExt;

    /// Installs an otel-backed subscriber for the current thread only, so tests
    /// do not depend on (or leak into) a process-wide subscriber.
    pub fn otel_subscriber_guard() -> DefaultGuard {
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        let tracer = SdkTracerProvider::builder()
            .build()
            .tracer("web-utils-test");
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
        tracing::subscriber::set_default(subscriber)
    }

    /// Returns (trace-id, parent-id) of a W3C `traceparent` value.
    pub fn parse_traceparent(value: &str) -> (String, String) {
        let parts: Vec<&str> = value.split('-').collect();
        assert_eq!(parts.len(), 4, "malformed traceparent: {value}");
        (parts[1].to_string(), parts[2].to_string())
    }

    pub fn span_ids(span: &tracing::Span) -> (String, String) {
        use opentelemetry::trace::TraceContextExt;
        use tracing_opentelemetry::OpenTelemetrySpanExt;
        let cx = span.context();
        let sc = cx.span().span_context().clone();
        (sc.trace_id().to_string(), sc.span_id().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn injects_traceparent_of_current_span() {
        let _guard = otel_subscriber_guard();
        let span = tracing::info_span!("caller");
        let (trace_id, span_id) = span_ids(&span);

        let mut headers = HeaderMap::new();
        span.in_scope(|| inject_current_context(&mut headers));

        let value = headers
            .get("traceparent")
            .expect("traceparent should be injected")
            .to_str()
            .unwrap();
        assert_eq!(parse_traceparent(value), (trace_id, span_id));
    }

    #[test]
    fn does_not_inject_without_valid_span_context() {
        let _guard = otel_subscriber_guard();
        let mut headers = HeaderMap::new();

        inject_current_context(&mut headers);

        assert!(headers.get("traceparent").is_none());
    }

    #[test]
    fn overwrites_stale_traceparent() {
        let _guard = otel_subscriber_guard();
        let span = tracing::info_span!("caller");
        let (trace_id, _) = span_ids(&span);
        let mut headers = HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-00000000000000000000000000000001-0000000000000001-01"
                .parse()
                .unwrap(),
        );

        span.in_scope(|| inject_current_context(&mut headers));

        let values: Vec<_> = headers.get_all("traceparent").iter().collect();
        assert_eq!(values.len(), 1);
        assert_eq!(parse_traceparent(values[0].to_str().unwrap()).0, trace_id);
    }
}
