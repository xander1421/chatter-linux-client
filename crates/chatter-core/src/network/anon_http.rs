//! HTTP-over-Tor client for anon mode.
//!
//! In anon mode the gRPC pool routes over Tor, but the direct `reqwest` calls
//! that fetch/store CDN content (attachments, thumbnails, avatars) do NOT — they
//! would leak the client's real IP to the storage/CDN host. This module carries
//! those HTTP requests over the same Arti `TorClient` the gRPC pool uses, so the
//! client IP stays hidden.
//!
//! # What Tor does and does not give us
//! The Tor tunnel hides the client IP from the CDN host; it does **not**
//! authenticate that host. That is still TLS's job — so for `https://` we run a
//! real rustls client handshake with SNI and full certificate verification
//! against the pinned chatter CA. Cert verification is never disabled.
//!
//! # Structure
//! The [`ANON_HTTP_ACTIVE`] flag and URL parsing are always compiled so the leaf
//! media modules (gif) can gate on anon state without
//! pulling in the `onion` feature. The actual Tor transport ([`get`] / [`put`])
//! is gated behind `onion`.

use std::sync::atomic::AtomicBool;

/// Process-global "anon HTTP is active" flag.
///
/// Set true by the client when anon mode is enabled AND the transport actually
/// switched to Onion; false otherwise (including every failure path). Leaf media
/// modules that have no gRPC pool handle (gif) read this to
/// hard-disable their third-party HTTP fetches in anon mode. Under a build
/// without the `onion` feature the transport can never be Onion, so this stays
/// false and every anon branch is dead.
pub static ANON_HTTP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Maximum encrypted storage object, including log-bucket padding, CBC
/// alignment, IV and MAC. Do not trust a response's Content-Length for allocation.
pub(crate) fn storage_response_limit() -> usize {
    let size = chatter_attachment_crypto::max_attachment_size();
    usize::try_from(size.saturating_add(size / 20).saturating_add(1024)).unwrap_or(usize::MAX)
}

pub(crate) fn append_storage_chunk(
    body: &mut Vec<u8>,
    chunk: &[u8],
    limit: usize,
) -> Result<(), String> {
    let len = body
        .len()
        .checked_add(chunk.len())
        .filter(|len| *len <= limit)
        .ok_or_else(|| "storage response exceeds byte limit".to_string())?;
    body.try_reserve(len - body.len())
        .map_err(|_| "not enough memory for storage response".to_string())?;
    body.extend_from_slice(chunk);
    Ok(())
}

/// Account before writing: oversize/truncated transfers never replace an
/// existing encrypted attachment. The caller owns atomic staging/cleanup.
pub(crate) async fn write_storage_chunk<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    total: u64,
    chunk: &[u8],
    limit: u64,
) -> Result<u64, String> {
    use tokio::io::AsyncWriteExt;
    let next = total
        .checked_add(chunk.len() as u64)
        .filter(|n| *n <= limit)
        .ok_or_else(|| "storage response exceeds attachment size limit".to_string())?;
    writer
        .write_all(chunk)
        .await
        .map_err(|_| "storage file write failed".to_string())?;
    Ok(next)
}

/// Parsed components of an absolute http(s) URL.
// Used by the `onion` Tor transport below and by unit tests; unused in a plain
// non-onion build.
#[cfg(any(feature = "onion", test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedUrl {
    /// True for `https`, false for `http`.
    pub https: bool,
    /// Host (no port).
    pub host: String,
    /// Port — explicit if present, else the scheme default (443/80).
    pub port: u16,
    /// Origin-form request target: path plus `?query` when present.
    pub path_and_query: String,
}

/// Parse an absolute `http`/`https` URL into host/port/path/scheme.
///
/// Rejects any non-http(s) scheme and any URL without a host.
#[cfg(any(feature = "onion", test))]
pub(crate) fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    let u = url::Url::parse(url).map_err(|e| format!("invalid URL: {e}"))?;
    let https = match u.scheme() {
        "https" => true,
        "http" => false,
        other => return Err(format!("unsupported scheme: {other}")),
    };
    let host = u
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?
        .to_string();
    // A Tor exit does not authenticate cleartext HTTP. Only onion services
    // provide authenticated transport without TLS.
    if !https && !host.ends_with(".onion") {
        return Err("storage URL requires HTTPS or an onion service".to_string());
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("storage URL must not contain credentials".to_string());
    }
    // `port_or_known_default` fills in 443/80 for https/http when absent.
    let port = u
        .port_or_known_default()
        .unwrap_or(if https { 443 } else { 80 });
    let mut path_and_query = u.path().to_string();
    if let Some(q) = u.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

/// Response of a [`put`]: status code plus the ETag header (needed to complete
/// S3/RustFS multipart uploads).
#[cfg(feature = "onion")]
pub struct PutResponse {
    pub status: u16,
    pub etag: Option<String>,
}

#[cfg(feature = "onion")]
mod tor {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use http_body_util::{BodyExt, Full};
    use hyper::body::{Body, Bytes, Frame, SizeHint};
    use hyper_util::rt::TokioIo;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio_rustls::rustls::ClientConfig;

    use arti_client::TorClient;

    use super::{ParsedUrl, PutResponse, parse_url};
    use crate::network::grpc::onion_transport::SharedTorClient;
    use crate::network::pq_tls::{
        OnionTlsPolicy, connect_inner_tls, pinned_client_config_with_alpn,
        resolve_onion_tls_policy, server_name_from_host,
    };

    /// Chunk size for streaming PUT bodies over Tor so large uploads advance
    /// incrementally and reset the idle timeout on forward progress instead of
    /// failing at a fixed whole-request deadline.
    const UPLOAD_CHUNK_SIZE: usize = 64 * 1024;
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
    const REQUEST_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
    const RESPONSE_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Fixed-length request body streamed in bounded chunks (`Bytes::split_to`
    /// is zero-copy). Exact `size_hint` keeps hyper on `Content-Length` rather
    /// than `Transfer-Encoding: chunked`, preserving S3/RustFS SigV4 PUTs.
    struct ChunkedBytesBody {
        data: Bytes,
        chunk_size: usize,
    }

    impl ChunkedBytesBody {
        fn new(data: Bytes, chunk_size: usize) -> Self {
            Self {
                data,
                chunk_size: chunk_size.max(1),
            }
        }
    }

    impl Body for ChunkedBytesBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            if self.data.is_empty() {
                return Poll::Ready(None);
            }
            let n = self.data.len().min(self.chunk_size);
            let chunk = self.data.split_to(n);
            Poll::Ready(Some(Ok(Frame::data(chunk))))
        }

        fn is_end_stream(&self) -> bool {
            self.data.is_empty()
        }

        fn size_hint(&self) -> SizeHint {
            SizeHint::with_exact(self.data.len() as u64)
        }
    }

    /// Observes actual bytes accepted by the underlying transport stream so the
    /// request timeout resets only when upload bytes make forward progress.
    struct ProgressIo<T> {
        inner: T,
        progress: tokio::sync::watch::Sender<u64>,
    }

    impl<T> ProgressIo<T> {
        fn new(inner: T, progress: tokio::sync::watch::Sender<u64>) -> Self {
            Self { inner, progress }
        }

        fn note_written(&self, n: usize) {
            if n > 0 {
                self.progress
                    .send_modify(|total| *total = total.wrapping_add(n as u64));
            }
        }
    }

    impl<T: AsyncRead + Unpin> AsyncRead for ProgressIo<T> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<T: AsyncWrite + Unpin> AsyncWrite for ProgressIo<T> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let res = Pin::new(&mut self.inner).poll_write(cx, buf);
            if let Poll::Ready(Ok(n)) = &res {
                self.note_written(*n);
            }
            res
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[std::io::IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let res = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
            if let Poll::Ready(Ok(n)) = &res {
                self.note_written(*n);
            }
            res
        }

        fn is_write_vectored(&self) -> bool {
            self.inner.is_write_vectored()
        }
    }

    /// Await `fut`, resetting `idle_timeout` each time `progress` advances.
    async fn with_idle_timeout<F, T>(
        fut: F,
        mut progress: tokio::sync::watch::Receiver<u64>,
        idle_timeout: Duration,
    ) -> Result<T, ()>
    where
        F: std::future::Future<Output = T>,
    {
        tokio::pin!(fut);
        let sleep = tokio::time::sleep(idle_timeout);
        tokio::pin!(sleep);
        let _ = progress.borrow_and_update();
        loop {
            tokio::select! {
                biased;
                res = &mut fut => return Ok(res),
                changed = progress.changed() => {
                    if changed.is_ok() {
                        sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    } else {
                        return tokio::select! {
                            biased;
                            res = &mut fut => Ok(res),
                            () = &mut sleep => Err(()),
                        };
                    }
                }
                () = &mut sleep => return Err(()),
            }
        }
    }

    struct TorTask<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for TorTask<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    /// Host header value: bare host, or `host:port` when the port is non-default.
    fn host_header(p: &ParsedUrl) -> String {
        let default = if p.https { 443 } else { 80 };
        if p.port == default {
            p.host.clone()
        } else {
            format!("{}:{}", p.host, p.port)
        }
    }

    /// Build a PQ-only TLS 1.3 rustls client config verifying the server
    /// certificate against the pinned chatter CA (ALPN `http/1.1` matching
    /// hyper's HTTP/1.1 framing and nginx's storage/push adapters).
    fn tls_config() -> Result<Arc<ClientConfig>, String> {
        pinned_client_config_with_alpn(&[b"http/1.1"])
            .map(Arc::new)
            .map_err(|e| {
                tracing::error!(error = %e, "pinned chatter TLS CA unusable");
                e
            })
    }

    /// Resolve inner TLS policy for a Tor HTTP target:
    /// - `.onion` targets ALWAYS layer inner PQ-TLS 1.3 using the pinned direct
    ///   server domain (`tls_origin`) as SNI (never `.onion`), except in
    ///   `dev-trust-root`/`test` builds against a loopback `http://` dev server.
    /// - Non-`.onion` targets (`https://` over Tor exit, e.g. in-app updates)
    ///   verify against their own hostname (`p.host`) under the pinned CA.
    fn resolve_http_tls_policy(p: &ParsedUrl, tls_origin: &str) -> Result<OnionTlsPolicy, String> {
        if p.host.to_ascii_lowercase().ends_with(".onion") {
            resolve_onion_tls_policy(Some(tls_origin))
        } else {
            server_name_from_host(&p.host).map(OnionTlsPolicy::PqTls)
        }
    }

    /// Bootstrap (once) and connect a raw Tor stream to `host:port`.
    ///
    /// This shares the gRPC pool's `SharedTorClient` OnceCell, so the init here
    /// MUST match the gRPC connector's: run on the dedicated Tor runtime (so Arti
    /// never binds to the app's DB-starved runtime, whichever path wins the init
    /// race) and install the default (aws-lc-rs) crypto provider before bootstrap. See
    /// [`crate::network::grpc::onion_transport::tor_runtime`].
    /// `isolated`: dial on a fresh isolation group. arti keeps onion-service
    /// state (descriptor, intro/rendezvous circuits) per (service, isolation)
    /// and reuses any circuit that is not closing, so a stalled one keeps
    /// being handed back on the shared group; a new group builds its own.
    async fn connect_tor(
        tor: &SharedTorClient,
        host: &str,
        port: u16,
        isolated: bool,
    ) -> Result<arti_client::DataStream, String> {
        use crate::network::grpc::onion_transport::tor_runtime;
        let base = tor
            .get_or_try_init(|| async {
                let config = crate::network::grpc::onion_transport::tor_client_config()?;
                let mut task = TorTask(tor_runtime().spawn(async {
                    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
                        .install_default();
                    TorClient::create_bootstrapped(config).await
                }));
                match tokio::time::timeout(std::time::Duration::from_secs(120), &mut task.0).await {
                    Err(_) => Err("Tor bootstrap timed out after 120s".to_string()),
                    Ok(Err(join)) => Err(format!("Tor bootstrap task panicked: {join}")),
                    Ok(Ok(Err(e))) => Err(format!("Tor bootstrap failed: {e}")),
                    Ok(Ok(Ok(c))) => Ok(c),
                }
            })
            .await?;
        let client = if isolated {
            base.isolated_client()
        } else {
            base.clone()
        };
        let (dial_host, dial_port) = (host.to_string(), port);
        let mut task = TorTask(tor_runtime().spawn(async move {
            let retry_client = client.isolated_client();
            crate::network::grpc::onion_transport::hedged_dial(
                client.connect((dial_host.as_str(), dial_port)),
                retry_client.connect((dial_host.as_str(), dial_port)),
                crate::network::grpc::onion_transport::HEDGE_DELAY,
            )
            .await
        }));
        match tokio::time::timeout(Duration::from_secs(90), &mut task.0).await {
            Err(_) => Err("Tor connect timed out after 90s".to_string()),
            Ok(Err(join)) => Err(format!("Tor connect task panicked: {join}")),
            Ok(Ok(Err(_))) => Err("Tor connect failed".to_string()),
            Ok(Ok(Ok(s))) => Ok(s),
        }
    }

    /// Drive one HTTP/1.1 request over `io` using write-progress-aware idle
    /// timeouts and return (status, headers, body).
    async fn send_inner<T, B>(
        io: TokioIo<T>,
        req: hyper::Request<B>,
        limit: usize,
        write_progress: tokio::sync::watch::Receiver<u64>,
        request_idle_timeout: Duration,
    ) -> Result<(u16, hyper::HeaderMap, Vec<u8>), String>
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (mut sender, conn) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            hyper::client::conn::http1::handshake(io),
        )
        .await
        .map_err(|_| "storage HTTP handshake stalled".to_string())?
        .map_err(|e| format!("HTTP handshake failed: {e}"))?;
        // The connection must be driven concurrently with sending the request.
        struct Driver(tokio::task::JoinHandle<()>);
        impl Drop for Driver {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _driver = Driver(tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "anon_http: connection closed with error");
            }
        }));
        let resp = with_idle_timeout(
            sender.send_request(req),
            write_progress,
            request_idle_timeout,
        )
        .await
        .map_err(|()| "storage response stalled".to_string())?
        .map_err(|e| format!("HTTP request failed: {e}"))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let mut incoming = resp.into_body();
        if incoming.size_hint().lower() > limit as u64 {
            return Err("storage response exceeds byte limit".into());
        }
        let mut body = Vec::new();
        while let Some(frame) =
            tokio::time::timeout(RESPONSE_BODY_IDLE_TIMEOUT, incoming.frame())
                .await
                .map_err(|_| "storage response stalled".to_string())?
        {
            let frame = frame.map_err(|e| format!("reading response body failed: {e}"))?;
            if let Ok(data) = frame.into_data() {
                super::append_storage_chunk(&mut body, &data, limit)?;
            }
        }
        Ok((status, headers, body))
    }

    /// Drive one HTTP/1.1 request over `io` and return (status, headers, body).
    #[cfg(test)]
    async fn send<T, B>(
        io: TokioIo<T>,
        req: hyper::Request<B>,
        limit: usize,
    ) -> Result<(u16, hyper::HeaderMap, Vec<u8>), String>
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (progress_tx, progress_rx) = tokio::sync::watch::channel(0u64);
        let tracked = TokioIo::new(ProgressIo::new(io.into_inner(), progress_tx));
        send_inner(tracked, req, limit, progress_rx, REQUEST_IDLE_TIMEOUT).await
    }

    async fn send_with_tls<S, B>(
        stream: S,
        policy: OnionTlsPolicy,
        tls_cfg: Option<Arc<ClientConfig>>,
        req: hyper::Request<B>,
        limit: usize,
    ) -> Result<(u16, hyper::HeaderMap, Vec<u8>), String>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        // Wrap the raw underlying stream before TLS so write progress measures
        // bytes actually accepted by the Tor stream, not merely buffered in TLS.
        let (progress_tx, progress_rx) = tokio::sync::watch::channel(0u64);
        let tracked_stream = ProgressIo::new(stream, progress_tx);
        match policy {
            OnionTlsPolicy::PqTls(server_name) => {
                let cfg = tls_cfg.ok_or_else(|| "storage TLS config unavailable".to_string())?;
                let tls_start = std::time::Instant::now();
                let tls = connect_inner_tls(
                    tracked_stream,
                    cfg,
                    server_name,
                    None,
                    HANDSHAKE_TIMEOUT,
                )
                .await
                .map_err(|_| "storage PQ-TLS handshake failed".to_string())?;
                tracing::info!(
                    elapsed_ms = tls_start.elapsed().as_millis(),
                    "storage TLS handshake complete"
                );
                let request_start = std::time::Instant::now();
                let result = send_inner(
                    TokioIo::new(tls),
                    req,
                    limit,
                    progress_rx,
                    REQUEST_IDLE_TIMEOUT,
                )
                .await;
                tracing::info!(
                    elapsed_ms = request_start.elapsed().as_millis(),
                    "storage HTTP request complete"
                );
                result
            }
            #[cfg(any(test, feature = "dev-trust-root"))]
            OnionTlsPolicy::DevCleartext => {
                let request_start = std::time::Instant::now();
                let result = send_inner(
                    TokioIo::new(tracked_stream),
                    req,
                    limit,
                    progress_rx,
                    REQUEST_IDLE_TIMEOUT,
                )
                .await;
                tracing::info!(
                    elapsed_ms = request_start.elapsed().as_millis(),
                    "storage HTTP request complete"
                );
                result
            }
        }
    }

    /// Issue `req` to the parsed URL over Tor, layering inner PQ-TLS 1.3 for
    /// all `.onion` and `https://` targets.
    async fn request<B>(
        tor: &SharedTorClient,
        tls_origin: &str,
        p: &ParsedUrl,
        req: hyper::Request<B>,
        limit: usize,
    ) -> Result<(u16, hyper::HeaderMap, Vec<u8>), String>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let policy = resolve_http_tls_policy(p, tls_origin)?;
        let tls_cfg = match &policy {
            OnionTlsPolicy::PqTls(_) => Some(tls_config()?),
            #[cfg(any(test, feature = "dev-trust-root"))]
            OnionTlsPolicy::DevCleartext => None,
        };
        let dial_start = std::time::Instant::now();
        let stream = connect_tor(tor, &p.host, p.port, false).await?;
        tracing::info!(
            elapsed_ms = dial_start.elapsed().as_millis(),
            "storage Tor dial complete"
        );
        send_with_tls(stream, policy, tls_cfg, req, limit).await
    }

    /// HTTP GET over Tor. Verifies the response is 2xx and returns the body.
    pub async fn get(
        tor: &SharedTorClient,
        tls_origin: &str,
        url: &str,
    ) -> Result<Vec<u8>, String> {
        get_with_limit(tor, tls_origin, url, super::storage_response_limit()).await
    }

    pub(crate) async fn get_with_limit(
        tor: &SharedTorClient,
        tls_origin: &str,
        url: &str,
        limit: usize,
    ) -> Result<Vec<u8>, String> {
        let p = parse_url(url)?;
        let req = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(&p.path_and_query)
            .header(hyper::header::HOST, host_header(&p))
            .body(Full::new(Bytes::new()))
            .map_err(|e| format!("building GET request failed: {e}"))?;
        let (status, _headers, body) = request(tor, tls_origin, &p, req, limit).await?;
        if !(200..300).contains(&status) {
            return Err(format!("storage GET returned status {status}"));
        }
        Ok(body)
    }

    /// A missing public object means no update has been published yet.
    pub async fn get_optional(
        tor: &SharedTorClient,
        tls_origin: &str,
        url: &str,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, String> {
        let p = parse_url(url)?;
        let req = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(&p.path_and_query)
            .header(hyper::header::HOST, host_header(&p))
            .body(Full::new(Bytes::new()))
            .map_err(|_| "update request construction failed".to_string())?;
        let (status, _headers, body) = request(tor, tls_origin, &p, req, limit).await?;
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(format!("update GET returned status {status}"));
        }
        Ok(Some(body))
    }

    /// Stream the authenticated Tor/PQ-TLS response into an encrypted staging
    /// file. No redirect, direct fallback or full-body allocation is used.
    pub async fn get_to_file(
        tor: &SharedTorClient,
        tls_origin: &str,
        url: &str,
        file: &mut tokio::fs::File,
        limit: u64,
    ) -> Result<u64, String> {
        get_to_file_with_progress(tor, tls_origin, url, file, limit, &|_| {}).await
    }

    pub async fn get_to_file_with_progress(
        tor: &SharedTorClient,
        tls_origin: &str,
        url: &str,
        file: &mut tokio::fs::File,
        limit: u64,
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<u64, String> {
        let p = parse_url(url)?;
        let policy = resolve_http_tls_policy(&p, tls_origin)?;
        let tls_cfg = match &policy {
            OnionTlsPolicy::PqTls(_) => Some(tls_config()?),
            #[cfg(any(test, feature = "dev-trust-root"))]
            OnionTlsPolicy::DevCleartext => None,
        };
        let req = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(&p.path_and_query)
            .header(hyper::header::HOST, host_header(&p))
            .body(Full::new(Bytes::new()))
            .map_err(|_| "storage request construction failed".to_string())?;
        // A failed dial is retried once on fresh circuits (RC109: one device
        // failed every storage fetch on the shared ones while another device
        // fetched the same object fine).
        let stream = match connect_tor(tor, &p.host, p.port, false).await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::warn!(error = %e, "storage Tor connect failed; retrying on fresh circuits");
                connect_tor(tor, &p.host, p.port, true).await.map_err(|e| {
                    tracing::warn!(error = %e, "storage Tor connect failed on fresh circuits");
                    "storage Tor connection failed".to_string()
                })?
            }
        };
        match policy {
            OnionTlsPolicy::PqTls(server_name) => {
                let cfg = tls_cfg.ok_or_else(|| "storage TLS config unavailable".to_string())?;
                let tls =
                    connect_inner_tls(stream, cfg, server_name, None, Duration::from_secs(30))
                        .await
                        .map_err(|_| "storage PQ-TLS handshake failed".to_string())?;
                send_to_file(TokioIo::new(tls), req, file, limit, progress).await
            }
            #[cfg(any(test, feature = "dev-trust-root"))]
            OnionTlsPolicy::DevCleartext => {
                send_to_file(TokioIo::new(stream), req, file, limit, progress).await
            }
        }
    }

    async fn send_to_file<T>(
        io: TokioIo<T>,
        req: hyper::Request<Full<Bytes>>,
        file: &mut tokio::fs::File,
        limit: u64,
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<u64, String>
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sender, connection) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            hyper::client::conn::http1::handshake(io),
        )
        .await
        .map_err(|_| "storage HTTP handshake stalled".to_string())?
        .map_err(|_| "storage HTTP handshake failed".to_string())?;
        struct Driver(tokio::task::JoinHandle<()>);
        impl Drop for Driver {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _driver = Driver(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let response =
            tokio::time::timeout(std::time::Duration::from_secs(30), sender.send_request(req))
                .await
                .map_err(|_| "storage response stalled".to_string())?
                .map_err(|_| "storage request failed".to_string())?;
        if !response.status().is_success() {
            return Err(format!("storage GET returned status {}", response.status()));
        }
        if response
            .headers()
            .get(hyper::header::CONTENT_LENGTH)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.parse::<u64>().ok())
            .is_some_and(|len| len > limit)
        {
            return Err("storage response exceeds attachment size limit".into());
        }
        let mut incoming = response.into_body();
        let mut total = 0;
        while let Some(frame) =
            tokio::time::timeout(std::time::Duration::from_secs(30), incoming.frame())
                .await
                .map_err(|_| "storage response stalled".to_string())?
        {
            let frame = frame.map_err(|_| "storage response read failed".to_string())?;
            if let Ok(data) = frame.into_data() {
                total = super::write_storage_chunk(file, total, &data, limit).await?;
                progress(total);
            }
        }
        Ok(total)
    }

    /// HTTP PUT over Tor. Returns the status and ETag; the caller decides how to
    /// treat non-2xx (part uploads retry, single PUTs error).
    pub async fn put(
        tor: &SharedTorClient,
        tls_origin: &str,
        url: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> Result<PutResponse, String> {
        let p = parse_url(url)?;
        let req = hyper::Request::builder()
            .method(hyper::Method::PUT)
            .uri(&p.path_and_query)
            .header(hyper::header::HOST, host_header(&p))
            .header(hyper::header::CONTENT_TYPE, content_type)
            .body(ChunkedBytesBody::new(Bytes::from(body), UPLOAD_CHUNK_SIZE))
            .map_err(|e| format!("building PUT request failed: {e}"))?;
        let (status, headers, _body) =
            request(tor, tls_origin, &p, req, super::storage_response_limit()).await?;
        let etag = headers
            .get(hyper::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim_matches('"').to_string())
            .filter(|s| !s.is_empty());
        Ok(PutResponse { status, etag })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[tokio::test]
        async fn buffered_get_enforces_limit_with_or_without_content_length() {
            for (response, expected) in [
                (
                    "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n",
                    Err("storage response exceeds byte limit"),
                ),
                (
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n",
                    Err("storage response exceeds byte limit"),
                ),
                (
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc",
                    Ok(&b"abc"[..]),
                ),
            ] {
                let (client, mut server) = tokio::io::duplex(512);
                let responder = tokio::spawn(async move {
                    let mut byte = [0];
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        server.read_exact(&mut byte).await.unwrap();
                        request.push(byte[0]);
                    }
                    server.write_all(response.as_bytes()).await.unwrap();
                });
                let request = hyper::Request::get("/")
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let result = send(TokioIo::new(client), request, 3)
                    .await
                    .map(|(_, _, body)| body);
                assert_eq!(result.as_deref().map_err(String::as_str), expected);
                responder.await.unwrap();
            }
        }

        #[tokio::test]
        async fn onion_storage_http_layers_inner_pq_tls_with_pinned_sni_and_onion_host_header() {
            use crate::network::pq_tls::{client_config_with_alpn, roots_from_pem, test_pki};
            use rustls::crypto::aws_lc_rs;

            let pki = test_pki::for_domain("chat.example.test");
            let server_cfg = test_pki::server_config(
                &pki,
                vec![aws_lc_rs::kx_group::X25519MLKEM768],
                &[b"http/1.1"],
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
            let onion_host = format!("{}.onion", "a".repeat(56));
            let expected_host_header = format!("host: {onion_host}:9000");
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = acceptor.accept(tcp).await.expect("PQ TLS handshake");
                assert_eq!(tls.get_ref().1.server_name(), Some("chat.example.test"));
                let mut req_buf = Vec::new();
                let mut byte = [0u8; 1];
                while !req_buf.ends_with(b"\r\n\r\n") {
                    tls.read_exact(&mut byte).await.unwrap();
                    req_buf.push(byte[0]);
                }
                let req_str = String::from_utf8_lossy(&req_buf);
                assert!(
                    req_str.to_ascii_lowercase().contains(&expected_host_header),
                    "SigV4 Host header must preserve onion authority: {req_str}"
                );
                tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nblob")
                    .await
                    .unwrap();
                tls.shutdown().await.unwrap();
            });

            let url = format!("http://{onion_host}:9000/chatter-files/obj?sig=1");
            let p = parse_url(&url).unwrap();
            let policy = resolve_http_tls_policy(&p, "https://chat.example.test:443").unwrap();
            let cfg = Arc::new(client_config_with_alpn(
                roots_from_pem(&pki.ca_pem).unwrap(),
                &[b"http/1.1"],
            ));
            let req = hyper::Request::builder()
                .method(hyper::Method::GET)
                .uri(&p.path_and_query)
                .header(hyper::header::HOST, host_header(&p))
                .body(Full::new(Bytes::new()))
                .unwrap();
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (status, _, body) = send_with_tls(tcp, policy, Some(cfg), req, 1024)
                .await
                .expect("onion storage HTTP over inner PQ-TLS must succeed");
            assert_eq!(status, 200);
            assert_eq!(body, b"blob");
            server.await.unwrap();
        }

        #[tokio::test]
        async fn onion_storage_http_rejects_classical_plaintext_and_bad_certs() {
            use crate::network::pq_tls::{client_config_with_alpn, roots_from_pem, test_pki};
            use rustls::crypto::aws_lc_rs;

            let pki = test_pki::for_domain("chat.example.test");
            let wrong_domain = test_pki::for_domain("other.example.test");
            let untrusted = test_pki::for_domain("chat.example.test");
            let onion_url = format!("http://{}.onion:9000/bucket/key", "a".repeat(56));
            let p = parse_url(&onion_url).unwrap();

            // 1. Classical X25519-only server -> rejected
            let classical_cfg =
                test_pki::server_config(&pki, vec![aws_lc_rs::kx_group::X25519], &[b"http/1.1"]);
            // 2. Wrong domain cert -> rejected
            let wrong_domain_cfg = test_pki::server_config(
                &wrong_domain,
                vec![aws_lc_rs::kx_group::X25519MLKEM768],
                &[b"http/1.1"],
            );
            // 3. Untrusted CA -> rejected
            let untrusted_cfg = test_pki::server_config(
                &untrusted,
                vec![aws_lc_rs::kx_group::X25519MLKEM768],
                &[b"http/1.1"],
            );

            for (label, server_cfg, ca_pem) in [
                ("classical X25519", classical_cfg, pki.ca_pem.as_str()),
                (
                    "wrong domain",
                    wrong_domain_cfg,
                    wrong_domain.ca_pem.as_str(),
                ),
                ("untrusted CA", untrusted_cfg, pki.ca_pem.as_str()),
            ] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
                let server = tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let _ = acceptor.accept(tcp).await;
                });
                let policy = resolve_http_tls_policy(&p, "https://chat.example.test:443").unwrap();
                let cfg = Arc::new(client_config_with_alpn(
                    roots_from_pem(ca_pem).unwrap(),
                    &[b"http/1.1"],
                ));
                let req = hyper::Request::builder()
                    .method(hyper::Method::GET)
                    .uri(&p.path_and_query)
                    .header(hyper::header::HOST, host_header(&p))
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
                assert!(
                    send_with_tls(tcp, policy, Some(cfg), req, 1024)
                        .await
                        .is_err(),
                    "{label} must be rejected"
                );
                let _ = server.await;
            }

            // 4. Plaintext HTTP server -> rejected (no silent downgrade)
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 64];
                let _ = tcp.read(&mut buf).await;
                let _ = tcp
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            });
            let policy = resolve_http_tls_policy(&p, "https://chat.example.test:443").unwrap();
            let cfg = Arc::new(client_config_with_alpn(
                roots_from_pem(&pki.ca_pem).unwrap(),
                &[b"http/1.1"],
            ));
            let req = hyper::Request::builder()
                .method(hyper::Method::GET)
                .uri(&p.path_and_query)
                .header(hyper::header::HOST, host_header(&p))
                .body(Full::new(Bytes::new()))
                .unwrap();
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            assert!(
                send_with_tls(tcp, policy, Some(cfg), req, 1024)
                    .await
                    .is_err(),
                "plaintext HTTP server must be rejected"
            );
            let _ = server.await;
        }

        /// TR-2 regression: a slow multi-chunk PUT upload over Tor taking far
        /// longer than the 30s idle timeout must succeed as long as bytes keep
        /// advancing, while preserving exact `Content-Length` (no chunked TE).
        #[tokio::test(start_paused = true)]
        async fn chunked_put_succeeds_across_slow_upload_exceeding_idle_timeout() {
            let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
            let expected = payload.clone();
            let (client, mut server) = tokio::io::duplex(4096);

            let responder = tokio::spawn(async move {
                let mut headers = Vec::new();
                let mut byte = [0u8; 1];
                while !headers.ends_with(b"\r\n\r\n") {
                    server.read_exact(&mut byte).await.unwrap();
                    headers.push(byte[0]);
                }
                let header_str = String::from_utf8_lossy(&headers).to_ascii_lowercase();
                assert!(
                    header_str.contains(&format!("content-length: {}", expected.len())),
                    "PUT must send exact Content-Length: {header_str}"
                );
                assert!(
                    !header_str.contains("transfer-encoding: chunked"),
                    "PUT must not use chunked TE: {header_str}"
                );

                // Drain 8 KiB per second (~64 seconds total, >2x the 30s idle timeout).
                let mut received = Vec::with_capacity(expected.len());
                let mut chunk = [0u8; 8192];
                while received.len() < expected.len() {
                    let want = (expected.len() - received.len()).min(chunk.len());
                    server.read_exact(&mut chunk[..want]).await.unwrap();
                    received.extend_from_slice(&chunk[..want]);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                assert_eq!(received, expected);
                server
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nETag: \"slow-upload-ok\"\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await
                    .unwrap();
            });

            let req = hyper::Request::builder()
                .method(hyper::Method::PUT)
                .uri("/bucket/big-object")
                .header(hyper::header::HOST, "storage.onion")
                .header(hyper::header::CONTENT_TYPE, "application/octet-stream")
                .body(ChunkedBytesBody::new(
                    Bytes::from(payload),
                    UPLOAD_CHUNK_SIZE,
                ))
                .unwrap();

            let started = tokio::time::Instant::now();
            let (status, headers, _body) = send(TokioIo::new(client), req, 1024)
                .await
                .expect("slow steady multi-chunk upload must not time out at 30s");
            assert_eq!(status, 200);
            assert_eq!(
                headers.get(hyper::header::ETAG).and_then(|v| v.to_str().ok()),
                Some("\"slow-upload-ok\"")
            );
            assert!(
                started.elapsed() >= Duration::from_secs(60),
                "upload must span beyond the 30s idle timeout: {:?}",
                started.elapsed()
            );
            responder.await.unwrap();
        }

        /// TR-2 regression: a PUT upload that genuinely stalls mid-body with
        /// zero forward progress must still time out after the idle deadline.
        #[tokio::test(start_paused = true)]
        async fn chunked_put_times_out_when_upload_stalls_mid_body() {
            let payload = vec![0xABu8; 512 * 1024];
            let (client, mut server) = tokio::io::duplex(4096);

            let _stalled_server = tokio::spawn(async move {
                let mut headers = Vec::new();
                let mut byte = [0u8; 1];
                while !headers.ends_with(b"\r\n\r\n") {
                    server.read_exact(&mut byte).await.unwrap();
                    headers.push(byte[0]);
                }
                // Read a little bit then stall completely forever.
                let mut partial = [0u8; 16 * 1024];
                server.read_exact(&mut partial).await.unwrap();
                std::future::pending::<()>().await;
            });

            let req = hyper::Request::builder()
                .method(hyper::Method::PUT)
                .uri("/bucket/stalled-body")
                .header(hyper::header::HOST, "storage.onion")
                .body(ChunkedBytesBody::new(
                    Bytes::from(payload),
                    UPLOAD_CHUNK_SIZE,
                ))
                .unwrap();

            let started = tokio::time::Instant::now();
            let err = send(TokioIo::new(client), req, 1024)
                .await
                .expect_err("stalled upload must time out");
            assert!(err.contains("stalled"), "{err}");
            assert!(
                started.elapsed() >= REQUEST_IDLE_TIMEOUT
                    && started.elapsed() < REQUEST_IDLE_TIMEOUT + Duration::from_secs(2),
                "unexpected stall timeout duration: {:?}",
                started.elapsed()
            );
        }

        /// TR-2 regression: once the upload body finishes writing, a server
        /// that hangs without sending response headers must still time out.
        #[tokio::test(start_paused = true)]
        async fn chunked_put_times_out_when_response_headers_stall() {
            let payload = vec![0xCDu8; 128 * 1024];
            let expected_len = payload.len();
            let (client, mut server) = tokio::io::duplex(4096);

            let _silent_server = tokio::spawn(async move {
                let mut headers = Vec::new();
                let mut byte = [0u8; 1];
                while !headers.ends_with(b"\r\n\r\n") {
                    server.read_exact(&mut byte).await.unwrap();
                    headers.push(byte[0]);
                }
                let mut body = vec![0u8; expected_len];
                server.read_exact(&mut body).await.unwrap();
                // Entire upload received, but server never sends response headers.
                std::future::pending::<()>().await;
            });

            let req = hyper::Request::builder()
                .method(hyper::Method::PUT)
                .uri("/bucket/stalled-headers")
                .header(hyper::header::HOST, "storage.onion")
                .body(ChunkedBytesBody::new(
                    Bytes::from(payload),
                    UPLOAD_CHUNK_SIZE,
                ))
                .unwrap();

            let started = tokio::time::Instant::now();
            let err = send(TokioIo::new(client), req, 1024)
                .await
                .expect_err("stalled response headers must time out");
            assert!(err.contains("stalled"), "{err}");
            assert!(
                started.elapsed() >= REQUEST_IDLE_TIMEOUT
                    && started.elapsed() < REQUEST_IDLE_TIMEOUT + Duration::from_secs(2),
                "unexpected response-header timeout duration: {:?}",
                started.elapsed()
            );
        }
    }
}

#[cfg(feature = "onion")]
pub(crate) use tor::get_with_limit;
#[cfg(feature = "onion")]
pub use tor::{get, get_optional, get_to_file, get_to_file_with_progress, put};

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streamed_ciphertext_limit_rejects_before_writing_or_overflowing() {
        use tokio::io::AsyncWriteExt;
        let staging = tempfile::NamedTempFile::new().unwrap();
        let mut file = tokio::fs::File::from_std(staging.reopen().unwrap());
        let total = write_storage_chunk(&mut file, 0, b"abc", 6).await.unwrap();
        let total = write_storage_chunk(&mut file, total, b"def", 6)
            .await
            .unwrap();
        assert_eq!(total, 6);
        assert!(
            write_storage_chunk(&mut file, total, b"g", 6)
                .await
                .is_err()
        );
        assert!(
            write_storage_chunk(&mut file, u64::MAX, b"x", u64::MAX)
                .await
                .is_err()
        );
        file.flush().await.unwrap();
        file.sync_all().await.unwrap();
        assert_eq!(std::fs::read(staging.path()).unwrap(), b"abcdef");
    }

    #[tokio::test]
    async fn streamed_ciphertext_buffered_write_failure_is_detected_before_publish() {
        use tokio::io::AsyncWriteExt;
        let staging = tempfile::NamedTempFile::new().unwrap();
        let mut file = tokio::fs::File::from_std(std::fs::File::open(staging.path()).unwrap());
        let write = write_storage_chunk(&mut file, 0, b"ciphertext", 128).await;
        let flush = file.flush().await;
        assert!(write.is_err() || flush.is_err());
        assert!(std::fs::read(staging.path()).unwrap().is_empty());
    }

    #[test]
    fn storage_response_limit_is_enforced_before_append() {
        let mut body = vec![1, 2];
        append_storage_chunk(&mut body, &[3, 4], 4).unwrap();
        assert!(append_storage_chunk(&mut body, &[5], 4).is_err());
        assert_eq!(body, [1, 2, 3, 4]);
    }

    #[test]
    fn parse_https_default_port() {
        let p = parse_url("https://cdn.example.com/path/to/obj?sig=abc").unwrap();
        assert!(p.https);
        assert_eq!(p.host, "cdn.example.com");
        assert_eq!(p.port, 443);
        assert_eq!(p.path_and_query, "/path/to/obj?sig=abc");
    }

    #[test]
    fn parse_http_default_port() {
        let p = parse_url("http://storage.onion/bucket/key").unwrap();
        assert!(!p.https);
        assert_eq!(p.host, "storage.onion");
        assert_eq!(p.port, 80);
        assert_eq!(p.path_and_query, "/bucket/key");
    }

    #[test]
    fn parse_explicit_non_default_port() {
        let p = parse_url("https://rustfs.internal:9000/b/k").unwrap();
        assert!(p.https);
        assert_eq!(p.host, "rustfs.internal");
        assert_eq!(p.port, 9000);
        assert_eq!(p.path_and_query, "/b/k");
    }

    #[test]
    fn parse_root_path_defaults_to_slash() {
        let p = parse_url("https://h").unwrap();
        assert_eq!(p.path_and_query, "/");
    }

    #[test]
    fn parse_rejects_unauthenticated_storage() {
        assert!(parse_url("http://storage.local/bucket/key").is_err());
        assert!(parse_url("http://storage.onion.evil.example/key").is_err());
        assert!(parse_url("https://user:secret@storage.example/key").is_err());
    }

    #[test]
    fn parse_rejects_non_http_scheme() {
        assert!(parse_url("ftp://h/x").is_err());
        assert!(parse_url("not a url").is_err());
    }
}
