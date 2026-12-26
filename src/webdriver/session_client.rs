use bytes::Bytes;
use http::{Request, Response};
use std::sync::Arc;
use std::time::Duration;
use thirtyfour::prelude::*;
use thirtyfour::session::http::{Body, HttpClient};

/// HTTP client of a pooled WebDriver session.
///
/// When a session is dropped without a successful quit, thirtyfour ends it from another
/// thread while the dropping thread waits. Its default client reuses open connections
/// for that, but they are driven by the runtime whose thread may be the one waiting:
/// the request then makes no progress until it times out after two minutes. Here,
/// [`HttpClient::new`] returns a client without open connections instead.
pub(super) struct SessionHttpClient(reqwest::Client);

impl SessionHttpClient {
    /// The default of thirtyfour's own client.
    const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
    /// Short because the dropping thread is blocked meanwhile.
    const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

    pub(super) fn for_commands() -> WebDriverResult<Self> {
        Self::with_timeout(Self::COMMAND_TIMEOUT)
    }

    fn with_timeout(timeout: Duration) -> WebDriverResult<Self> {
        Ok(Self(reqwest::Client::builder().timeout(timeout).build()?))
    }
}

#[async_trait::async_trait]
impl HttpClient for SessionHttpClient {
    async fn send(&self, request: Request<Body<'_>>) -> WebDriverResult<Response<Bytes>> {
        self.0.send(request).await
    }

    /// Called by thirtyfour only to end a session that is being dropped.
    async fn new(&self) -> Arc<dyn HttpClient> {
        let client = Self::with_timeout(Self::TEARDOWN_TIMEOUT)
            .expect("only the timeout differs from the client built for this session");
        Arc::new(client)
    }
}

#[cfg(test)]
mod tests {
    use super::SessionHttpClient;
    use crate::webdriver::{WebDriverConfig, WebDriverPool};
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};
    use tokio::runtime::Builder;

    struct FakeDriver {
        url: String,
        quit_requests: Arc<AtomicUsize>,
    }

    /// Starts a WebDriver server that creates sessions but has always lost them
    /// afterwards. It rejects the first `rejected_quits` requests to end a session, and
    /// never answers later ones.
    ///
    /// It keeps connections open, as real drivers do: the hang under test needs a
    /// connection that the client can reuse.
    fn start_fake_driver(rejected_quits: usize) -> FakeDriver {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let quit_requests = Arc::new(AtomicUsize::new(0));
        let counter = quit_requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let counter = counter.clone();
                std::thread::spawn(move || serve_connection(stream, rejected_quits, &counter));
            }
        });
        FakeDriver { url, quit_requests }
    }

    fn serve_connection(
        stream: TcpStream,
        rejected_quits: usize,
        quit_requests: &AtomicUsize,
    ) -> std::io::Result<()> {
        const CREATED: &str = r#"{"value":{"sessionId":"fake","capabilities":{}}}"#;
        const DONE: &str = r#"{"value":null}"#;
        const LOST: &str =
            r#"{"value":{"error":"invalid session id","message":"lost","stacktrace":""}}"#;

        let mut reader = BufReader::new(&stream);
        while let Some(request_line) = read_request(&mut reader)? {
            let mut words = request_line.split_whitespace();
            let (status, body) = match (words.next(), words.next()) {
                (Some("POST"), Some("/session")) => ("200 OK", CREATED),
                (Some("DELETE"), _) => {
                    if quit_requests.fetch_add(1, Ordering::SeqCst) >= rejected_quits {
                        loop {
                            std::thread::park();
                        }
                    }
                    ("404 Not Found", LOST)
                }
                (Some("GET"), _) => ("404 Not Found", LOST),
                _ => ("200 OK", DONE),
            };
            write!(
                &stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )?;
        }
        Ok(())
    }

    /// Reads one request and returns its first line, or `None` at the end of the
    /// connection.
    fn read_request(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line)? == 0 {
            return Ok(None);
        }
        let mut body_length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim().to_ascii_lowercase();
            if header.is_empty() {
                break;
            }
            if let Some(value) = header.strip_prefix("content-length:") {
                body_length = value.trim().parse().expect("a valid content length");
            }
        }
        reader.read_exact(&mut vec![0; body_length])?;
        Ok(Some(request_line))
    }

    async fn single_session_pool(driver: &FakeDriver) -> WebDriverPool {
        WebDriverPool::new(WebDriverConfig {
            url: Some(driver.url.clone()),
            pool_max_size: 1,
            ..Default::default()
        })
        .await
    }

    /// Runs `scenario` on a thread of its own, so that a hang fails the test instead
    /// of blocking it.
    fn assert_returns(scenario: impl FnOnce() + Send + 'static) {
        // Longer than the teardown timeout, shorter than the two minutes of a hang.
        const LIMIT: Duration = Duration::from_secs(20);

        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            scenario();
            let _ = done.send(());
        });
        finished
            .recv_timeout(LIMIT)
            .expect("the scenario did not return");
    }

    /// Like [`assert_returns`], on the only worker of a multi-thread runtime.
    fn assert_returns_on_worker(scenario: impl Future<Output = ()> + Send + 'static) {
        assert_returns(move || {
            let runtime = Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(runtime.spawn(scenario)).unwrap();
        });
    }

    #[test]
    fn replacing_a_session_that_cannot_quit_does_not_block_the_worker() {
        assert_returns_on_worker(async {
            // The pool asks twice; only the attempt made by the drop goes unanswered.
            let driver = start_fake_driver(2);
            let pool = single_session_pool(&driver).await;
            drop(pool.get().await.unwrap());

            let started = Instant::now();
            let _replacement = pool.get().await.expect("a new session");
            while driver.quit_requests.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let elapsed = started.elapsed();
            assert!(elapsed < SessionHttpClient::TEARDOWN_TIMEOUT, "{elapsed:?}");
        });
    }

    #[test]
    fn dropping_a_pool_on_a_worker_returns() {
        assert_returns_on_worker(async {
            let pool = single_session_pool(&start_fake_driver(usize::MAX)).await;
            drop(pool.get().await.unwrap());
        });
    }

    #[test]
    fn dropping_a_pool_on_a_current_thread_runtime_returns() {
        assert_returns(|| {
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let pool = single_session_pool(&start_fake_driver(usize::MAX)).await;
                drop(pool.get().await.unwrap());
            });
        });
    }

    #[test]
    fn dropping_a_pool_returns_even_if_the_driver_never_answers() {
        assert_returns_on_worker(async {
            let pool = single_session_pool(&start_fake_driver(0)).await;
            drop(pool.get().await.unwrap());
        });
    }
}
