//! Whole downloads over several networks, with loopback addresses standing in for them.
//!
//! Most tests tell the networks apart by the engine's own counters and need 127.0.0.1 only. The
//! ones where the server has to tell them apart need a second loopback address. Linux and
//! Windows have 127.0.0.2; on macOS add it with `sudo ifconfig lo0 alias 127.0.0.2 up`, or name
//! another one in `PRISM_TEST_LOOPBACK`.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prism_testserver::{ServerConfig, TestServer};
use url::Url;

use super::pool::tests::loopback;
use super::{NetworkInterface, NetworkState};
use crate::{DownloadHandle, DownloadRequest, Engine, EngineConfig, EngineError, ProgressSnapshot};

const HERE: &str = "127.0.0.1";
const MIB: u64 = 1 << 20;

/// The computer's networks, which a test can change.
#[derive(Clone, Default)]
struct Computer(Arc<Mutex<Vec<NetworkInterface>>>);

impl Computer {
    fn with(networks: &[(&str, &str)]) -> Computer {
        let c = Computer::default();
        c.set(networks);
        c
    }

    fn set(&self, networks: &[(&str, &str)]) {
        *self.0.lock().unwrap() = networks.iter().map(|(id, a)| loopback(id, a)).collect();
    }

    fn engine(&self) -> Engine {
        let networks = self.0.clone();
        Engine::with_interfaces(
            EngineConfig {
                connect_timeout: Duration::from_secs(5),
                read_timeout: Duration::from_secs(10),
                ..EngineConfig::default()
            },
            Arc::new(move || Ok(networks.lock().unwrap().clone())),
        )
    }
}

fn second_address() -> Option<String> {
    let found = [
        Some("127.0.0.2".to_string()),
        std::env::var("PRISM_TEST_LOOPBACK").ok(),
    ]
    .into_iter()
    .flatten()
    .find(|a| std::net::TcpListener::bind((a.as_str(), 0)).is_ok());
    if found.is_none() {
        eprintln!("skipped: this computer has no second loopback address");
    }
    found
}

async fn server() -> TestServer {
    TestServer::start(ServerConfig::default()).await.unwrap()
}

fn request(url: &str, dir: &Path, networks: &[&str]) -> DownloadRequest {
    let mut r = DownloadRequest::new(Url::parse(url).unwrap(), dir);
    r.connections = 6;
    r.networks = networks.iter().map(|n| n.to_string()).collect();
    r
}

async fn wait_until(
    h: &DownloadHandle,
    what: &str,
    pred: impl Fn(&ProgressSnapshot) -> bool,
) -> ProgressSnapshot {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let s = h.snapshot();
            if pred(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what} ({:?})", h.snapshot()))
}

/// Waits for the end and checks every byte.
async fn finished(h: &DownloadHandle, seed: u64, size: u64) {
    let done = tokio::time::timeout(Duration::from_secs(60), h.wait())
        .await
        .expect("download timed out")
        .unwrap();
    let data = std::fs::read(&done.path).unwrap();
    assert_eq!(data.len() as u64, size);
    assert_eq!(
        prism_testserver::sha256_hex(&data),
        prism_testserver::expected_sha256(seed, size)
    );
}

fn peers(server: &TestServer) -> HashSet<IpAddr> {
    server
        .stats()
        .connections
        .iter()
        .map(|c| c.peer.ip())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_runs_on_both_networks() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Computer::with(&[("a", HERE), ("b", HERE)]).engine();
    let url = format!("{}/file/f?size=12M&seed=3&throttle=2M", server.base_url());
    let h = engine.start(request(&url, dir.path(), &["a", "b"]), None, Vec::new());
    let s = wait_until(&h, "both deliver", |s| {
        s.networks.len() == 2 && s.networks.iter().all(|n| n.downloaded > MIB)
    })
    .await;
    assert!(s.networks.iter().all(|n| n.state == NetworkState::Ready));
    assert!(
        s.networks.iter().all(|n| n.connections == 3),
        "{:?}",
        s.networks
    );
    finished(&h, 3, 12 * MIB).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_network_connects_from_its_own_address() {
    let Some(second) = second_address() else {
        return;
    };
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Computer::with(&[("a", HERE), ("b", &second)]).engine();
    let url = format!("{}/file/f?size=8M&seed=4&throttle=2M", server.base_url());
    let h = engine.start(request(&url, dir.path(), &["a", "b"]), None, Vec::new());
    finished(&h, 4, 8 * MIB).await;
    assert_eq!(
        peers(&server),
        HashSet::from([HERE.parse().unwrap(), second.parse().unwrap()])
    );
}

/// One chosen network: everything goes through it, whatever else there is.
#[tokio::test(flavor = "multi_thread")]
async fn a_single_network_carries_everything() {
    let Some(second) = second_address() else {
        return;
    };
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Computer::with(&[("a", HERE), ("b", &second)]).engine();
    let url = format!("{}/file/f?size=4M&seed=5", server.base_url());
    let h = engine.start(request(&url, dir.path(), &["b"]), None, Vec::new());
    finished(&h, 5, 4 * MIB).await;
    assert_eq!(peers(&server), HashSet::from([second.parse().unwrap()]));
}

/// A link signed for another address, or a hotspot's login page: the download goes on over the
/// network that works, whichever one was asked first, and the server isn't taken for one that
/// allows few connections.
#[tokio::test(flavor = "multi_thread")]
async fn a_network_the_server_refuses_is_left_out() {
    let Some(second) = second_address() else {
        return;
    };
    for refused in [HERE, &second] {
        let server = server().await;
        let dir = tempfile::tempdir().unwrap();
        let engine = Computer::with(&[("a", HERE), ("b", &second)]).engine();
        let url = format!(
            "{}/file/f?size=8M&seed=6&throttle=2M&forbid_from={refused}",
            server.base_url()
        );
        let h = engine.start(request(&url, dir.path(), &["a", "b"]), None, Vec::new());
        let bad = usize::from(refused != HERE);
        let s = wait_until(&h, "all on the one that works", |s| {
            s.networks.len() == 2 && s.networks[1 - bad].connections == 6
        })
        .await;
        assert_eq!(s.networks[bad].state, NetworkState::NotResponding);
        assert_eq!(s.networks[bad].connections, 0);
        assert_eq!(s.target_connections, 6);
        finished(&h, 6, 8 * MIB).await;
        assert!(
            engine.host_limits().is_empty(),
            "{:?}",
            engine.host_limits()
        );
    }
}

/// Refused through every network: the server's own answer is what the user sees.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_everywhere_is_the_downloads_error() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Computer::with(&[("a", HERE), ("b", HERE)]).engine();
    let url = format!("{}/status/404", server.base_url());
    let h = engine.start(request(&url, dir.path(), &["a", "b"]), None, Vec::new());
    let e = tokio::time::timeout(Duration::from_secs(20), h.wait())
        .await
        .expect("gives up at once")
        .unwrap_err();
    assert!(matches!(e, EngineError::Http { status: 404 }), "{e:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_network_unplugged_and_plugged_in_again_during_a_download() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let computer = Computer::with(&[("a", HERE), ("b", HERE)]);
    let engine = computer.engine();
    let url = format!("{}/file/f?size=48M&seed=7&throttle=1M", server.base_url());
    let h = engine.start(request(&url, dir.path(), &["a", "b"]), None, Vec::new());
    wait_until(&h, "on both", |s| {
        s.networks.iter().filter(|n| n.connections == 3).count() == 2
    })
    .await;

    computer.set(&[("a", HERE)]);
    let s = wait_until(&h, "moved to the one left", |s| {
        s.networks[0].connections == 6
    })
    .await;
    assert_eq!(s.networks[1].state, NetworkState::NotConnected);
    assert!(s.downloaded < 48 * MIB, "still running");

    computer.set(&[("a", HERE), ("b", HERE)]);
    wait_until(&h, "back on it", |s| s.networks[1].connections > 0).await;
    finished(&h, 7, 48 * MIB).await;
    assert!(engine.host_limits().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_networks_can_change_during_a_download() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Computer::with(&[("a", HERE), ("b", HERE)]).engine();
    let url = format!("{}/file/f?size=48M&seed=8&throttle=1M", server.base_url());
    let h = engine.start(request(&url, dir.path(), &[]), None, Vec::new());
    wait_until(&h, "started", |s| s.downloaded > MIB).await;
    assert!(h.snapshot().networks.is_empty(), "the system's route");

    h.set_networks(&["b".into()]);
    wait_until(&h, "on b", |s| {
        s.networks.len() == 1 && s.networks[0].connections > 0 && s.networks[0].downloaded > MIB
    })
    .await;

    h.set_networks(&[]);
    let s = wait_until(&h, "off b", |s| {
        s.networks.iter().all(|n| n.connections == 0)
    })
    .await;
    assert!(s.downloaded < 48 * MIB, "still running");
    finished(&h, 8, 48 * MIB).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_download_goes_on_over_another_network() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Computer::with(&[("a", HERE), ("b", HERE)]).engine();
    let url = format!("{}/file/f?size=12M&seed=9&throttle=1M", server.base_url());
    let h = engine.start(request(&url, dir.path(), &["a"]), None, Vec::new());
    wait_until(&h, "some of it", |s| s.downloaded > 3 * MIB).await;
    h.request_pause();
    assert!(h.wait().await.is_err());
    let state = h.resume_state().expect("resumable");

    let h = engine.start(request(&url, dir.path(), &["b"]), Some(state), Vec::new());
    finished(&h, 9, 12 * MIB).await;
    let s = h.snapshot();
    assert_eq!(s.networks.len(), 1);
    assert_eq!(s.networks[0].id, "b");
    assert!(
        s.networks[0].downloaded < 11 * MIB,
        "it goes on instead of starting over: {:?}",
        s.networks
    );
}

/// Chosen networks that aren't there don't stop a download.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_chosen_network_the_systems_route_is_used() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Computer::with(&[]).engine();
    let url = format!("{}/file/f?size=2M&seed=10", server.base_url());
    let h = engine.start(request(&url, dir.path(), &["phone"]), None, Vec::new());
    finished(&h, 10, 2 * MIB).await;
    assert_eq!(h.snapshot().networks[0].state, NetworkState::NotConnected);
}
