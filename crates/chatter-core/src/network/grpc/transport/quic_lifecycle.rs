//! One QUIC connection from handshake to close.
//!
//! quinn's idle timer runs on `CLOCK_MONOTONIC`, which stops while a phone's
//! CPU is suspended; the server's timer does not. With the screen off the
//! server therefore dropped the connection first, in silence, and every call
//! on it hung until quinn had counted 30 s of awake time: about 5 minutes on
//! an S25 that was awake 8% of the time (2026-12-24). [`Liveness`] judges
//! silence by a clock that includes suspends, and ends the connection.

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use h3::quic::{Connection, ConnectionErrorIncoming, OpenStreams, StreamErrorIncoming};
use h3_util::client::H3Connector;
use tonic_h3::quinn::h3_quinn;

use super::BoxError;

/// Per address, matching the TCP connect timeout. quinn's own limit is the
/// idle timeout, far too long to wait on a network that drops UDP.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a connection's liveness is checked while the CPU is awake.
const TICK: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct TrackedConnector {
    pub(super) uri: http::Uri,
    server_name: String,
    endpoint: quinn::Endpoint,
    on_connect_failure: Arc<dyn Fn() + Send + Sync>,
    tick: Duration,
}

impl TrackedConnector {
    pub(super) fn new(
        uri: http::Uri,
        server_name: String,
        endpoint: quinn::Endpoint,
        on_connect_failure: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            uri,
            server_name,
            endpoint,
            on_connect_failure,
            tick: TICK,
        }
    }

    async fn dial(&self) -> Result<quinn::Connection, BoxError> {
        let mut failure = BoxError::from("no addresses resolved");
        for address in h3_util::client::dns_resolve(&self.uri).await? {
            let attempt = async {
                let connecting = self.endpoint.connect(address, &self.server_name)?;
                Ok::<_, BoxError>(connecting.await?)
            };
            match tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
                Ok(Ok(connection)) => return Ok(connection),
                Ok(Err(error)) => failure = error,
                Err(elapsed) => failure = elapsed.into(),
            }
        }
        Err(failure)
    }
}

impl H3Connector for TrackedConnector {
    type CONN = TrackedConnection;
    type OS = h3_quinn::OpenStreams;
    type SS = h3_quinn::SendStream<bytes::Bytes>;
    type RS = h3_quinn::RecvStream;
    type BS = h3_quinn::BidiStream<bytes::Bytes>;

    async fn connect(&self) -> Result<Self::CONN, BoxError> {
        let connection = match self.dial().await {
            Ok(connection) => connection,
            Err(error) => {
                (self.on_connect_failure)();
                // h3-util returns DNS and handshake errors through the next RPC.
                // Preserve the pre-send stage in a form tonic recognises.
                return Err(tonic::ConnectError(error).into());
            }
        };
        tracing::event!(target: "network_transport::h3_connected", tracing::Level::INFO, {});
        Ok(TrackedConnection {
            inner: h3_quinn::Connection::new(connection.clone()),
            connection,
            clock: Clock::new(self.tick)?,
            liveness: Liveness::default(),
            // `Instant` stops during a suspend, unlike `Clock`.
            started: std::time::Instant::now(),
            tick: self.tick,
            retired: false,
        })
    }
}

/// Silence on one connection. All times are in ticks.
#[derive(Default)]
struct Liveness {
    /// Datagrams and STREAM frames received so far.
    received: (u64, u64),
    /// Time of the last check, of the last datagram and of the last STREAM
    /// frame, suspends included.
    checked_at: u32,
    datagram_at: u32,
    stream_at: u32,
    /// Awake time at the last datagram.
    datagram_awake: u32,
}

impl Liveness {
    /// 35 s awake without a datagram: a keepalive (25 s) went unanswered for
    /// 10 s, the limits the HTTP/2 transport uses.
    const SILENT_AWAKE: u32 = 7;
    /// 90 s without a datagram, suspends included. The server gives up 60 s
    /// after its own unanswered keepalive at 25 s.
    const SERVER_GONE: u32 = 18;
    /// 150 s without a STREAM frame, `heartbeat::STREAM_SILENCE_LIMIT`: no live
    /// subscription, and no unary call lasts this long. Closing an unused
    /// connection stops its keepalives from waking the radio.
    const UNUSED: u32 = 30;
    /// 10 s (2 ticks) without a STREAM frame while backgrounded
    /// (`!streams_are_active()`): let any push-triggered catch-up RPC finish,
    /// then drop the connection so 25 s QUIC PINGs and the 5 s timerfd stop.
    const UNUSED_BACKGROUND: u32 = 2;

    /// Whether to end the connection, `now` ticks into its life, of which the
    /// CPU was awake for `awake`.
    fn is_over(&mut self, now: u32, awake: u32, received: (u64, u64), streams_active: bool) -> bool {
        // Whatever is new arrived within a tick of the last check, because the
        // clock ticks as soon as a longer suspend ends.
        let arrived = now.min(self.checked_at + 1);
        if received.0 != self.received.0 {
            self.datagram_at = arrived;
            self.datagram_awake = awake;
        }
        if received.1 != self.received.1 {
            self.stream_at = arrived;
        }
        self.received = received;
        self.checked_at = now;
        let unused_limit = if streams_active {
            Self::UNUSED
        } else {
            Self::UNUSED_BACKGROUND
        };
        awake - self.datagram_awake >= Self::SILENT_AWAKE
            || now - self.datagram_at >= Self::SERVER_GONE
            || now - self.stream_at >= unused_limit
    }
}

/// Ticks on `CLOCK_BOOTTIME`, which counts suspends and does not cause wakeups.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct Clock {
    timer: tokio::io::unix::AsyncFd<std::fs::File>,
    ticks: u32,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Clock {
    fn new(tick: Duration) -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};

        // SAFETY: plain syscall; the result is checked before use.
        let fd = unsafe {
            libc::timerfd_create(libc::CLOCK_BOOTTIME, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC)
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new descriptor that nothing else owns.
        let timer = unsafe { std::fs::File::from_raw_fd(fd) };
        let every = libc::timespec {
            tv_sec: tick.as_secs() as _,
            tv_nsec: tick.subsec_nanos() as _,
        };
        let spec = libc::itimerspec {
            it_interval: every,
            it_value: every,
        };
        // SAFETY: `timer` is open and `spec` outlives the call.
        if unsafe {
            libc::timerfd_settime(timer.as_raw_fd(), 0, &raw const spec, std::ptr::null_mut())
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a `File` keeps the one descriptor it owns open until dropped.
        let timer = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(timer, tokio::io::Interest::READABLE)
        }?;
        Ok(Self { timer, ticks: 0 })
    }

    /// Ready once per wakeup with the number of ticks since the start.
    fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<u32> {
        use std::io::Read;

        loop {
            let Ok(mut ready) = std::task::ready!(self.timer.poll_read_ready(cx)) else {
                // The runtime is shutting down.
                return Poll::Pending;
            };
            let mut expirations = [0; 8];
            match ready.try_io(|timer| timer.get_ref().read(&mut expirations)) {
                Ok(Ok(_)) => {
                    let expired = u64::from_ne_bytes(expirations);
                    self.ticks = self
                        .ticks
                        .saturating_add(u32::try_from(expired).unwrap_or(u32::MAX));
                    return Poll::Ready(self.ticks);
                }
                Ok(Err(_)) => return Poll::Pending,
                Err(_would_block) => {}
            }
        }
    }
}

/// Elsewhere, ticks on tokio's clock.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
struct Clock {
    timer: tokio::time::Interval,
    ticks: u32,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl Clock {
    fn new(tick: Duration) -> std::io::Result<Self> {
        let start = tokio::time::Instant::now() + tick;
        let mut timer = tokio::time::interval_at(start, tick);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Ok(Self { timer, ticks: 0 })
    }

    fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<u32> {
        std::task::ready!(self.timer.poll_tick(cx));
        self.ticks += 1;
        Poll::Ready(self.ticks)
    }
}

// The h3 driver owns this connection, so both handles go when the driver ends.
pub struct TrackedConnection {
    inner: h3_quinn::Connection,
    connection: quinn::Connection,
    clock: Clock,
    liveness: Liveness,
    started: std::time::Instant,
    tick: Duration,
    retired: bool,
}

impl Drop for TrackedConnection {
    fn drop(&mut self) {
        if self.retired {
            // Streams still hold quinn handles. h3 has recorded the timeout by
            // now, so this wakes them with that error.
            let code = h3::error::Code::H3_NO_ERROR.value();
            let code = quinn::VarInt::from_u64(code).unwrap_or_default();
            self.connection.close(code, b"");
        }
        tracing::event!(target: "network_transport::h3_driver_closed", tracing::Level::INFO, {});
    }
}

impl Connection<bytes::Bytes> for TrackedConnection {
    type RecvStream = h3_quinn::RecvStream;
    type OpenStreams = h3_quinn::OpenStreams;

    fn poll_accept_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
        // The h3 driver polls this for as long as the connection lives.
        while let Poll::Ready(now) = self.clock.poll_tick(cx) {
            let stats = self.connection.stats();
            let received = (stats.udp_rx.datagrams, stats.frame_rx.stream);
            let awake = self.started.elapsed().as_millis() / self.tick.as_millis();
            let awake = u32::try_from(awake).unwrap_or(u32::MAX);
            let streams_active = crate::network::connection::streams_are_active();
            if self.liveness.is_over(now, awake, received, streams_active) {
                self.retired = true;
                return Poll::Ready(Err(ConnectionErrorIncoming::Timeout));
            }
        }
        Connection::<bytes::Bytes>::poll_accept_recv(&mut self.inner, cx)
    }

    fn poll_accept_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
        Connection::<bytes::Bytes>::poll_accept_bidi(&mut self.inner, cx)
    }

    fn opener(&self) -> Self::OpenStreams {
        Connection::<bytes::Bytes>::opener(&self.inner)
    }
}

impl OpenStreams<bytes::Bytes> for TrackedConnection {
    type BidiStream = h3_quinn::BidiStream<bytes::Bytes>;
    type SendStream = h3_quinn::SendStream<bytes::Bytes>;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        OpenStreams::<bytes::Bytes>::poll_open_bidi(&mut self.inner, cx)
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        OpenStreams::<bytes::Bytes>::poll_open_send(&mut self.inner, cx)
    }

    fn close(&mut self, code: h3::error::Code, reason: &[u8]) {
        OpenStreams::<bytes::Bytes>::close(&mut self.inner, code, reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::NetworkError;
    use crate::network::grpc::retry::{RetryConfig, retry_unary};
    use crate::network::grpc::transport::GrpcTransport;
    use crate::network::grpc::transport::quic_enabled::{client_endpoint, transport_over};
    use crate::network::pq_tls::{self, test_pki};
    use chatter_proto::chat_v1::{
        KtSearchRequest, key_transparency_service_client::KeyTransparencyServiceClient,
    };
    use rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU32, Ordering};

    const S25_SUSPEND: u32 = 9; // 45 s, the longest seen on 2026-12-24

    #[test]
    fn suspended_phone_keeps_a_connection_the_server_still_pings() {
        let mut liveness = Liveness::default();
        let mut now = 0;
        for beat in 1..200 {
            now += S25_SUSPEND;
            // Ten suspends to one tick of awake time; every wakeup is late.
            assert!(!liveness.is_over(now, now / 10, (beat, beat), true), "at {now}");
        }
    }

    #[test]
    fn connection_the_server_dropped_during_a_suspend_ends_at_the_wakeup() {
        let mut liveness = Liveness::default();
        assert!(!liveness.is_over(1, 1, (5, 5), true));
        // A datagram that came just before the suspend is noticed only after
        // it, and must not count as a sign of life from after it.
        assert!(liveness.is_over(1 + 1 + Liveness::SERVER_GONE, 1, (6, 6), true));
    }

    #[test]
    fn short_wakeups_do_not_count_as_awake_time() {
        let mut liveness = Liveness::default();
        for now in 1..Liveness::SERVER_GONE {
            assert!(!liveness.is_over(now, now / 12, (0, 0), true), "at {now}");
        }
        assert!(liveness.is_over(Liveness::SERVER_GONE, 1, (0, 0), true));
    }

    #[test]
    fn silent_path_ends_while_awake_and_unused_connection_is_released() {
        let mut dead = Liveness::default();
        assert!((1..Liveness::SILENT_AWAKE).all(|now| !dead.is_over(now, now, (0, 0), true)));
        assert!(dead.is_over(Liveness::SILENT_AWAKE, Liveness::SILENT_AWAKE, (0, 0), true));

        // Keepalive answers only: nothing uses the connection.
        let mut unused = Liveness::default();
        assert!((1..Liveness::UNUSED).all(|n| !unused.is_over(n, n, (n.into(), 0), true)));
        assert!(unused.is_over(Liveness::UNUSED, Liveness::UNUSED, (99, 0), true));

        // One heartbeat a minute is use.
        let mut subscribed = Liveness::default();
        assert!((1..500).all(|n| !subscribed.is_over(n, n, (n.into(), (n / 13).into()), true)));
    }

    #[test]
    fn background_idle_connection_is_released_promptly_while_active_streams_stay() {
        // Backgrounded with no STREAM traffic: retires after UNUSED_BACKGROUND ticks.
        let mut bg_idle = Liveness::default();
        assert!(!bg_idle.is_over(1, 1, (1, 0), false));
        assert!(bg_idle.is_over(Liveness::UNUSED_BACKGROUND, Liveness::UNUSED_BACKGROUND, (2, 0), false));

        // Backgrounded while a push catch-up RPC is actively receiving STREAM frames: stays alive.
        let mut bg_busy = Liveness::default();
        assert!((1..=10).all(|n| !bg_busy.is_over(n, n, (n.into(), n.into()), false)));
    }

    #[test]
    fn liveness_limits_match_the_protocol_timeouts() {
        use crate::network::grpc::transport::quic_enabled::{
            KEEP_ALIVE_INTERVAL, MAX_IDLE_TIMEOUT,
        };
        assert!(TICK * Liveness::SILENT_AWAKE > KEEP_ALIVE_INTERVAL);
        assert!(TICK * Liveness::SERVER_GONE > KEEP_ALIVE_INTERVAL + MAX_IDLE_TIMEOUT);
        assert_eq!(
            TICK * Liveness::UNUSED,
            crate::network::streaming::heartbeat::STREAM_SILENCE_LIMIT
        );
    }

    #[tokio::test]
    async fn clock_counts_every_tick_across_a_late_poll() {
        let mut clock = Clock::new(Duration::from_millis(20)).unwrap();
        let first = std::future::poll_fn(|cx| clock.poll_tick(cx)).await;
        assert!(first >= 1);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // As after a suspend: one wakeup reports all the time that passed.
            std::thread::sleep(Duration::from_millis(200));
            let late = std::future::poll_fn(|cx| clock.poll_tick(cx)).await;
            assert!(late >= first + 9, "{first} then {late}");
        }
    }

    /// An HTTP/3 server that offers only X25519MLKEM768 and answers every call
    /// with an empty message. It has its own runtime, so dropping that makes it
    /// vanish without a CONNECTION_CLOSE.
    fn serve(pki: &test_pki::Pki, address: SocketAddr) -> (SocketAddr, tokio::runtime::Runtime) {
        let tls = test_pki::server_config(pki, vec![X25519MLKEM768], &[b"h3"]);
        let tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let config = quinn::ServerConfig::with_crypto(Arc::new(tls));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let guard = runtime.enter();
        let endpoint = quinn::Endpoint::server(config, address).unwrap();
        drop(guard);
        let address = endpoint.local_addr().unwrap();
        runtime.spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(async move {
                    let connection = h3_quinn::Connection::new(incoming.await.unwrap());
                    let mut connection = h3::server::Connection::<_, bytes::Bytes>::new(connection)
                        .await
                        .unwrap();
                    while let Ok(Some(request)) = connection.accept().await {
                        let (_, mut stream) = request.resolve_request().await.unwrap();
                        let response = http::Response::builder()
                            .header("content-type", "application/grpc")
                            .body(())
                            .unwrap();
                        stream.send_response(response).await.unwrap();
                        let empty = bytes::Bytes::from_static(&[0; 5]);
                        stream.send_data(empty).await.unwrap();
                        let mut trailers = http::HeaderMap::new();
                        trailers.insert("grpc-status", "0".parse().unwrap());
                        stream.send_trailers(trailers).await.unwrap();
                    }
                });
            }
        });
        (address, runtime)
    }

    fn connector(
        pki: &test_pki::Pki,
        server: SocketAddr,
        failures: Arc<AtomicU32>,
    ) -> TrackedConnector {
        let tls = pq_tls::client_config(pq_tls::roots_from_pem(&pki.ca_pem).unwrap());
        TrackedConnector::new(
            format!("https://{server}").parse().unwrap(),
            "localhost".into(),
            client_endpoint(tls).unwrap(),
            Arc::new(move || {
                failures.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    async fn search(transport: GrpcTransport) -> Result<(), NetworkError> {
        KeyTransparencyServiceClient::new(transport)
            .search(KtSearchRequest::default())
            .await
            .map(drop)
            .map_err(|status| NetworkError::from_status(&status))
    }

    #[tokio::test]
    async fn call_on_a_dead_connection_fails_fast_and_its_retry_reconnects() {
        let pki = test_pki::for_domain("localhost");
        let (address, first) = serve(&pki, "127.0.0.1:0".parse().unwrap());
        let mut connector = connector(&pki, address, Arc::default());
        connector.tick = Duration::from_millis(300);
        let mut transport = transport_over(connector).unwrap();
        transport.record = |_| {}; // leave the process-wide status to other tests
        search(transport.clone()).await.unwrap();

        first.shutdown_background();
        // The port is free once the old runtime has let go of its socket.
        while std::net::UdpSocket::bind(address).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (_, second) = serve(&pki, address);

        let errors = parking_lot::Mutex::new(Vec::new());
        let started = std::time::Instant::now();
        retry_unary(&RetryConfig::default(), "search", None::<fn()>, || async {
            let result = search(transport.clone()).await;
            if let Err(error) = &result {
                errors.lock().push(error.clone());
            }
            result
        })
        .await
        .unwrap();
        // The first attempt had been sent, so it is retryable but not "unsent".
        let errors = errors.into_inner();
        assert!(
            matches!(errors.as_slice(), [NetworkError::Timeout]),
            "{errors:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(20));
        second.shutdown_background();
    }

    #[tokio::test(start_paused = true)]
    async fn network_that_drops_udp_fails_the_connect_unsent_and_reports_it() {
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let failures = Arc::new(AtomicU32::new(0));
        let pki = test_pki::for_domain("localhost");
        let connector = connector(&pki, silent.local_addr().unwrap(), failures.clone());
        let started = tokio::time::Instant::now();
        let Err(error) = connector.connect().await else {
            panic!("nothing answers on that port");
        };
        assert!(started.elapsed() <= CONNECT_TIMEOUT + Duration::from_secs(1));
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        let failure = NetworkError::from_status(&tonic::Status::from_error(error));
        assert!(
            failure.is_provably_unsent() && failure.is_retryable(),
            "{failure}"
        );
    }

    #[tokio::test]
    async fn resolution_failure_reaches_tonic_as_unsent() {
        let pki = test_pki::for_domain("localhost");
        let mut connector = connector(&pki, "127.0.0.1:1".parse().unwrap(), Arc::default());
        // Missing authority fails h3-util's resolver before it can contact DNS.
        connector.uri = http::Uri::default();
        let Err(error) = connector.connect().await else {
            panic!("a missing authority cannot resolve");
        };
        let failure = NetworkError::from_status(&tonic::Status::from_error(error));
        assert!(
            failure.is_provably_unsent() && failure.is_retryable(),
            "{failure}"
        );
    }
}
