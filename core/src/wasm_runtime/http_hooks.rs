//! HTTP configuration module for WASI HTTP.
//!
//! Some security softwares install their certifications in the OS native store; however, the
//! default WASI implementation doesn't look into those newly installed certification. This module
//! provides custom configuration for the certification store.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use http::uri::{PathAndQuery, Scheme};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::time::{interval_at, timeout, Instant, Interval};
use wasmtime_wasi_http::io::TokioIo;
use wasmtime_wasi_http::{Error, RequestOptions, WasiBody, WasiHttpHooks};

use crate::constants::wasm_runtime::HTTP_TIMEOUT;

/// Drives the connection; `wasi:http` runs it for as long as the response lives.
type Connection = Box<dyn Future<Output = Result<(), Error>> + Send>;

/// `wasi:http` hook type.
#[derive(Default)]
pub struct NativeCertHooks;

fn client_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    Arc::clone(CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();

        // native certs
        let loaded = rustls_native_certs::load_native_certs();
        for cert in loaded.certs {
            let _ = roots.add(cert);
        }

        // plus, webpki Mozilla roots.
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }))
}

impl WasiHttpHooks for NativeCertHooks {
    fn send_request(
        &mut self,
        request: http::Request<WasiBody>,
        options: Option<RequestOptions>,
        _response_done: Connection,
    ) -> Box<dyn Future<Output = Result<(http::Response<WasiBody>, Connection), Error>> + Send>
    {
        Box::new(send(request, options))
    }
}

/// Response body that fails once no frame arrives within the between-bytes
/// timeout.
struct TimedBody {
    incoming: Incoming,
    idle: Interval,
}

impl Body for TimedBody {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        match Pin::new(&mut self.incoming).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                self.idle.reset();
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error.into()))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                ready!(self.idle.poll_tick(cx));
                Poll::Ready(Some(Err(Error::ConnectionReadTimeout)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.incoming.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.incoming.size_hint()
    }
}

/// Custom `send` function with a custom client config.
///
/// This implementation is based on:
/// <https://github.com/bytecodealliance/wasmtime/blob/release-48.0.0/crates/wasi-http/src/default_send_request.rs>
async fn send(
    mut request: http::Request<WasiBody>,
    options: Option<RequestOptions>,
) -> Result<(http::Response<WasiBody>, Connection), Error> {
    let options = options.unwrap_or_default();
    let connect_timeout = options.connect_timeout.unwrap_or(HTTP_TIMEOUT);
    let first_byte_timeout = options.first_byte_timeout.unwrap_or(HTTP_TIMEOUT);
    // A tokio interval panics on a zero period.
    let between_bytes_timeout = options
        .between_bytes_timeout
        .unwrap_or(HTTP_TIMEOUT)
        .max(Duration::from_nanos(1));

    let use_tls = request.uri().scheme() == Some(&Scheme::HTTPS);
    let authority = match request.uri().authority() {
        Some(a) if a.port().is_some() => a.to_string(),
        Some(a) => format!("{a}:{}", if use_tls { 443 } else { 80 }),
        None => return Err(Error::HttpRequestUriInvalid),
    };

    let tcp = timeout(connect_timeout, TcpStream::connect(&authority))
        .await
        .map_err(|_| Error::ConnectionTimeout)?
        .map_err(Error::Connect)?;

    let (mut sender, worker) = if use_tls {
        let connector = tokio_rustls::TlsConnector::from(client_config());
        let host = authority.split(':').next().unwrap_or(&authority);
        let domain = ServerName::try_from(host)
            .inspect_err(|e| log::warn!("dns lookup error: {e:?}"))?
            .to_owned();
        let stream = connector.connect(domain, tcp).await.map_err(Error::Tls)?;
        let stream = TokioIo::new(stream);
        let (sender, conn) = timeout(
            connect_timeout,
            hyper::client::conn::http1::handshake(stream),
        )
        .await
        .map_err(|_| Error::ConnectionTimeout)??;
        (sender, wasmtime_wasi::runtime::spawn(conn))
    } else {
        let stream = TokioIo::new(tcp);
        let (sender, conn) = timeout(
            connect_timeout,
            hyper::client::conn::http1::handshake(stream),
        )
        .await
        .map_err(|_| Error::ConnectionTimeout)??;
        (sender, wasmtime_wasi::runtime::spawn(conn))
    };

    *request.uri_mut() = http::Uri::builder()
        .path_and_query(
            request
                .uri()
                .path_and_query()
                .map_or("/", PathAndQuery::as_str),
        )
        .build()
        .expect("valid request");

    let response = timeout(first_byte_timeout, sender.send_request(request))
        .await
        .map_err(|_| Error::ConnectionReadTimeout)??
        .map(|incoming| {
            let idle = interval_at(
                Instant::now() + between_bytes_timeout,
                between_bytes_timeout,
            );
            TimedBody { incoming, idle }.boxed_unsync()
        });

    // Dropping this future aborts the connection task.
    let connection = async move { worker.await.map_err(Error::from) };
    Ok((response, Box::new(connection)))
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::time::Duration;

    use http_body_util::{BodyExt, Empty};
    use hyper::body::Bytes;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn request(server: &MockServer) -> http::Request<WasiBody> {
        hyper::Request::get(format!("{}/hook", server.uri()))
            .body(
                Empty::<Bytes>::new()
                    .map_err(|never: Infallible| match never {})
                    .boxed_unsync(),
            )
            .expect("valid test request")
    }

    fn options(first_byte_timeout: Duration) -> Option<RequestOptions> {
        Some(RequestOptions {
            connect_timeout: Some(Duration::from_secs(1)),
            first_byte_timeout: Some(first_byte_timeout),
            between_bytes_timeout: Some(Duration::from_secs(1)),
        })
    }

    #[tokio::test]
    async fn send_returns_mock_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let (response, _connection) = send(request(&server), options(Duration::from_secs(1)))
            .await
            .expect("request should succeed");
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body should be readable")
            .to_bytes();

        assert_eq!(body, "ok");
    }

    #[tokio::test]
    async fn send_reports_first_byte_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(100)))
            .mount(&server)
            .await;

        let error = send(request(&server), options(Duration::from_millis(10)))
            .await
            .err()
            .expect("delayed response should time out");

        assert!(matches!(error, Error::ConnectionReadTimeout));
    }
}
