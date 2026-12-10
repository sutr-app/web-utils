mod otel_propagation;
#[cfg(test)]
mod test_support;

use std::time::Duration;

use anyhow::Result;
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{RetryTransientMiddleware, policies::ExponentialBackoff};
use reqwest_tracing::{SpanBackendWithUrl, TracingMiddleware};

use self::otel_propagation::OtelPropagationMiddleware;

#[derive(Debug, Clone)]
pub struct ReqwestClient {
    client: ClientWithMiddleware,
}
impl ReqwestClient {
    pub fn new(
        user_agent: Option<&str>,
        timeout: Option<Duration>,
        connect_timeout: Option<Duration>,
        retry: Option<u32>,
    ) -> Result<Self> {
        let mut client_builder = reqwest::Client::builder();
        if let Some(ua) = user_agent {
            client_builder = client_builder.user_agent(ua);
        }
        let client = client_builder
            .timeout(timeout.unwrap_or_else(|| Duration::new(30, 0)))
            .connect_timeout(connect_timeout.unwrap_or_else(|| Duration::new(30, 0)))
            .build()?;
        let client = ClientBuilder::new(client);
        let retry_policy = retry.map(|r| ExponentialBackoff::builder().build_with_max_retries(r));
        let client = if let Some(retry_policy) = retry_policy {
            client.with(RetryTransientMiddleware::new_with_policy(retry_policy))
        } else {
            client
        };
        let client = client
            .with(TracingMiddleware::<SpanBackendWithUrl>::new())
            .with(OtelPropagationMiddleware)
            .build();
        Ok(Self { client })
    }
    pub fn client(&self) -> &ClientWithMiddleware {
        &self.client
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tracing::Instrument;

    /// Serves a single HTTP request and returns its raw request head.
    async fn capture_one_request(listener: TcpListener) -> String {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before request head ended");
            buf.extend_from_slice(&chunk[..n]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        String::from_utf8(buf).unwrap()
    }

    fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    #[tokio::test]
    async fn client_propagates_trace_context_from_request_span() {
        let _guard = otel_subscriber_guard();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(capture_one_request(listener));

        let client = ReqwestClient::new(None, None, None, None).unwrap();
        let caller = tracing::info_span!("caller");
        let (caller_trace_id, caller_span_id) = span_ids(&caller);
        let res = client
            .client()
            .get(&url)
            .send()
            .instrument(caller)
            .await
            .unwrap();
        assert!(res.status().is_success());

        let head = server.await.unwrap();
        let traceparent =
            header_value(&head, "traceparent").expect("traceparent header should be sent");
        let (trace_id, parent_id) = parse_traceparent(traceparent);
        assert_eq!(trace_id, caller_trace_id);
        // The parent must be the per-request client span created by
        // TracingMiddleware, not the caller span itself.
        assert_ne!(parent_id, caller_span_id);
    }
}
