//! Server reachability monitor.
//!
//! One background task whose whole job is keeping the answer to "is the chatter
//! server reachable" true, and mirroring it into [`OfflineState`] so the UI can
//! see it through the store it already subscribes to.
//!
//! # Why this has to exist
//!
//! Before it, reachability was written exactly twice — both times inside
//! `ChatterClient::connect` during boot — and then never revised. A client that
//! booted while the server was up said "connected" for the rest of the process,
//! and a client that booted while the server was down said "disconnected" even
//! after the server came back. Neither is a state; both are a stale reading of
//! one moment, and an indicator wired to that would be decoration.
//!
//! # What it will and will not claim
//!
//! It reports reachability: a handshake or a response from the server. That is deliberately weaker than "logged in", "authorised",
//! or "your messages are going through" — a reachable server can still reject
//! every RPC — and the wording downstream must not upgrade it.
//!
//! # Why it mostly does nothing
//!
//! Real RPCs are better evidence than a synthetic dial, and the shared
//! `GrpcTransport` records their outcomes. In Direct mode the monitor probes
//! to confirm a suspected outage or after [`PROBE_INTERVAL`] of wire silence.
//! Signed-out startup defers contact until an explicit server action.

use std::sync::Arc;
use std::time::Duration;

use crate::network::connection::{
    ConnectionState, ServerStatus, await_foreground, await_streams_inactive, monitor_evidence,
    server_status_age, subscribe_server_status, subscribe_streams_active,
};
use crate::network::grpc::GrpcClientPool;
use crate::state::OfflineState;

/// How stale the wire's last word may get before the monitor dials itself.
///
/// A compromise, and worth naming as one: shorter means the indicator notices a
/// server coming back sooner, longer means fewer radio wakeups on a phone whose
/// whole reason for running this app right now may be that there is no
/// infrastructure left to talk to. Anything the user actively tries — register,
/// log in, send — reports immediately through `GrpcTransport` regardless, so
/// this interval only governs the idle case.
const PROBE_INTERVAL: Duration = Duration::from_secs(120);

/// How often the task wakes to check whether a probe is due.
const TICK: Duration = Duration::from_secs(5);

/// Give a fresh handshake or a real RPC time to disprove a transient failure,
/// while still showing a real outage promptly (including on onion).
const OUTAGE_CONFIRMATION: Duration = Duration::from_secs(4);

/// Run the reachability monitor until the client aborts its task.
pub async fn run(pool: Arc<GrpcClientPool>, offline_state: OfflineState) {
    run_with_timing(
        pool,
        offline_state,
        PROBE_INTERVAL,
        TICK,
        OUTAGE_CONFIRMATION,
    )
    .await;
}

pub(crate) async fn run_with_timing(
    pool: Arc<GrpcClientPool>,
    offline_state: OfflineState,
    probe_interval: Duration,
    tick_interval: Duration,
    confirmation: Duration,
) {
    run_with_timing_and_streams_active(
        pool,
        offline_state,
        probe_interval,
        tick_interval,
        confirmation,
        subscribe_streams_active(),
    )
    .await;
}

pub(crate) async fn run_with_timing_and_streams_active(
    pool: Arc<GrpcClientPool>,
    offline_state: OfflineState,
    probe_interval: Duration,
    tick_interval: Duration,
    confirmation: Duration,
    mut streams_active_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut status_rx = subscribe_server_status();
    let mut tick = tokio::time::interval(tick_interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    let pool = &*pool;
    // Always confirm reachability with real wire I/O (including when HTTP/3
    // is cached `Working`, where `dial()` alone builds a lazy `H3Channel` with
    // zero network I/O and would leave stale outage evidence unrefreshed).
    let probe = || Box::pin(pool.probe_for_confirmation());
    let mut in_flight = None;
    let mut deadline = None;
    let mut last_reachable = 0;

    loop {
        if !*streams_active_rx.borrow_and_update() {
            in_flight = None;
            deadline = None;
            tracing::debug!("server monitor: paused (app backgrounded)");
            if !await_foreground(&mut streams_active_rx).await {
                return;
            }
            let _ = status_rx.borrow_and_update();
            tick.reset();
            continue;
        }

        // Read the evidence together: a watch can coalesce a successful RPC
        // followed immediately by another failure into an Unreachable reading.
        let (status, reachable_revision) = monitor_evidence();
        match status {
            ServerStatus::Reachable => {
                if deadline.take().is_some() {
                    in_flight = None;
                }
                publish(&offline_state, ConnectionState::Connected);
            }
            ServerStatus::Unreachable
                if offline_state.connection_state() == ConnectionState::Connected =>
            {
                if deadline.is_none() || reachable_revision != last_reachable {
                    deadline = Some(tokio::time::Instant::now() + confirmation);
                    in_flight = probe_is_worth_it(pool).then(probe);
                }
                if deadline.is_some_and(|at| tokio::time::Instant::now() >= at) {
                    deadline = None;
                    in_flight = None;
                    publish(&offline_state, ConnectionState::Disconnected);
                }
            }
            ServerStatus::Unreachable => publish(&offline_state, ConnectionState::Disconnected),
            ServerStatus::Unknown => {
                if deadline.take().is_some() {
                    in_flight = None;
                }
            }
        }
        last_reachable = reachable_revision;

        tokio::select! {
            inactive = await_streams_inactive(&mut streams_active_rx) => {
                if !inactive {
                    return;
                }
                in_flight = None;
                deadline = None;
                continue;
            }
            result = status_rx.changed() => {
                if result.is_err() { return; }
            }
            () = async {
                if let Some(at) = deadline {
                    tokio::time::sleep_until(at).await;
                }
            }, if deadline.is_some() => {}
            result = async {
                match in_flight.as_mut() {
                    Some(fut) => fut.await,
                    None => std::future::pending().await,
                }
            }, if in_flight.is_some() => {
                in_flight = None;
                if let Err(error) = result {
                    tracing::debug!(%error, "server monitor: probe failed");
                }
            }
            _ = tick.tick() => {
                let stale = server_status_age().is_none_or(|age| age >= probe_interval);
                if deadline.is_none() && in_flight.is_none() && stale && probe_is_worth_it(pool) {
                    in_flight = Some(probe());
                }
            }
        }
    }
}

/// Whether a synthetic dial is a reasonable thing to spend right now.
///
/// It is not, under onion transport: every probe would build a fresh Tor circuit,
/// and doing that twice a minute forever costs far more than the indicator is
/// worth. Anon mode is also the case that needs it least — it implies a signed-in
/// session, whose own RPCs report reachability through `GrpcTransport` for
/// free. So under Tor this reports whatever the real traffic last said and stops
/// there, which is a staler answer but never a fabricated one.
fn probe_is_worth_it(pool: &GrpcClientPool) -> bool {
    use crate::network::grpc::client_pool::TransportMode;
    pool.transport_mode() == TransportMode::Direct
}

/// Mirror the startup dial synchronously so sign-in can read its result as
/// soon as the attempt returns. An already-connected store belongs to the
/// monitor's confirmation path when the wire reports a failure.
pub(crate) fn mirror_initial(offline_state: &OfflineState, first_contact: bool) {
    let status = subscribe_server_status();
    // Hold the watch read while publishing so newer wire evidence cannot be
    // published between reading this result and updating OfflineState.
    match *status.borrow() {
        ServerStatus::Reachable => publish(offline_state, ConnectionState::Connected),
        ServerStatus::Unreachable if first_contact => {
            // A reused client may still display Connected. Always publish
            // this first-contact result, even if already Disconnected.
            offline_state.set_connection_state(ConnectionState::Disconnected);
        }
        ServerStatus::Unreachable
            if offline_state.connection_state() != ConnectionState::Connected =>
        {
            publish(offline_state, ConnectionState::Disconnected);
        }
        _ => {}
    }
}

fn publish(offline_state: &OfflineState, next: ConnectionState) {
    // Store writes broadcast even if the value hasn't changed.
    if offline_state.connection_state() != next {
        offline_state.set_connection_state(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::connection::{
        server_evidence_revision, server_status, set_server_status,
    };

    static MONITOR_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// TR-1 regression: when `quic_probe == Working`, `dial()` builds an
    /// `H3Channel` locally with zero network I/O (`fresh == false`). The
    /// periodic staleness tick must confirm reachability with real wire I/O so
    /// the monitor recovers from an outage (and refreshes outage evidence when
    /// still down instead of spinning every tick).
    #[cfg(feature = "quic")]
    #[tokio::test]
    async fn periodic_staleness_tick_refreshes_reachability_when_quic_is_working() {
        use crate::network::grpc::client_pool::QuicProbeState;
        use crate::network::grpc::transport::client_endpoint;
        use crate::network::pq_tls::{self, test_pki};
        use rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768;

        let _serial = MONITOR_TEST_LOCK.lock().await;

        let pki = test_pki::for_domain("127.0.0.1");
        let server_tls = test_pki::server_config(&pki, vec![X25519MLKEM768], &[b"h3"]);
        let quic_server = quinn::crypto::rustls::QuicServerConfig::try_from(server_tls).unwrap();
        let server_ep = quinn::Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(quic_server)),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let server_addr = server_ep.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            while let Some(incoming) = server_ep.accept().await {
                tokio::spawn(async move {
                    let _ = incoming.await;
                });
            }
        });

        let pool = Arc::new(GrpcClientPool::new(&format!("https://{server_addr}")).unwrap());
        let client_tls = pq_tls::client_config(pq_tls::roots_from_pem(&pki.ca_pem).unwrap());
        pool.set_quic_endpoint_for_test(client_endpoint(client_tls).unwrap());
        pool.set_quic_probe_state_for_test(QuicProbeState::Working);

        set_server_status(ServerStatus::Unreachable);
        let offline_state = OfflineState::new();
        offline_state.set_connection_state(ConnectionState::Disconnected);
        let mut events = offline_state.subscribe();

        let (_active_tx, active_rx) = tokio::sync::watch::channel(true);
        let monitor = tokio::spawn(run_with_timing_and_streams_active(
            pool.clone(),
            offline_state.clone(),
            Duration::ZERO,
            Duration::from_millis(20),
            Duration::from_secs(4),
            active_rx,
        ));

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if offline_state.connection_state() == ConnectionState::Connected {
                    break;
                }
                let _ = events.recv().await;
            }
        })
        .await
        .expect("periodic staleness tick must recover from outage even when quic_probe == Working");
        assert_eq!(server_status(), ServerStatus::Reachable);

        monitor.abort();
        let _ = monitor.await;
        accept_task.abort();
        let _ = accept_task.await;

        // Also confirm the outage case refreshes evidence (revision advances)
        // instead of returning a no-op cached channel every tick.
        let closed_port = {
            let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = tcp.local_addr().unwrap().port();
            drop(tcp);
            port
        };
        let down_pool = Arc::new(GrpcClientPool::new(&format!("https://127.0.0.1:{closed_port}")).unwrap());
        down_pool.set_quic_probe_state_for_test(QuicProbeState::Working);
        set_server_status(ServerStatus::Unreachable);
        let before_rev = server_evidence_revision();
        let down_offline = OfflineState::new();
        down_offline.set_connection_state(ConnectionState::Disconnected);
        let (_down_tx, down_rx) = tokio::sync::watch::channel(true);
        let down_monitor = tokio::spawn(run_with_timing_and_streams_active(
            down_pool,
            down_offline,
            Duration::ZERO,
            Duration::from_millis(20),
            Duration::from_secs(4),
            down_rx,
        ));

        tokio::time::timeout(Duration::from_secs(5), async {
            while server_evidence_revision() == before_rev {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("periodic staleness tick must record failed wire probe so evidence age resets");
        assert_eq!(server_status(), ServerStatus::Unreachable);

        down_monitor.abort();
        let _ = down_monitor.await;
    }

    /// TR-5 regression: server monitor must park cleanly with no probes while
    /// `streams_active == false`, cancel any in-flight probe when backgrounded,
    /// resume probing when `streams_active` returns to `true`, and exit cleanly
    /// if the watch closes.
    #[tokio::test]
    async fn server_monitor_parks_when_streams_inactive_and_resumes_on_active() {
        let _serial = MONITOR_TEST_LOCK.lock().await;
        set_server_status(ServerStatus::Unreachable);

        let pool = Arc::new(GrpcClientPool::new("https://127.0.0.1:1").unwrap());
        let (started_tx, mut started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        pool.control_next_dial(Box::pin(async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
            Err(crate::error::NetworkError::ConnectionFailed(
                "controlled".into(),
            ))
        }));

        let offline_state = OfflineState::new();
        let (active_tx, active_rx) = tokio::sync::watch::channel(false);
        let monitor = tokio::spawn(run_with_timing_and_streams_active(
            pool.clone(),
            offline_state,
            Duration::ZERO,
            Duration::from_millis(10),
            Duration::from_secs(4),
            active_rx,
        ));

        // While inactive, several tick intervals pass with zero probes.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            started_rx.try_recv().is_err(),
            "monitor must not probe while streams_active == false"
        );

        // Foregrounding wakes the monitor and lets the periodic probe run.
        active_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .expect("monitor must resume probing once streams_active == true")
            .unwrap();

        // Backgrounding while a probe is in flight cancels the in-flight probe.
        active_tx.send(false).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !release_tx.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("backgrounding must cancel in-flight probe");

        // Closing the watch exits the parked task cleanly.
        drop(active_tx);
        tokio::time::timeout(Duration::from_secs(1), monitor)
            .await
            .expect("monitor must exit cleanly on shutdown")
            .unwrap();
    }
}
