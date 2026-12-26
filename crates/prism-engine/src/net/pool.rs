//! The networks one download runs on, and which worker goes through which.
//!
//! Workers are spread evenly: each takes the network with the fewest workers, and is asked again
//! before every request ([`NetworkPool::assign`]). So they move when a network is benched, goes
//! away or isn't chosen any more, and spread out again when one joins or recovers.
//!
//! A network is benched when connections through it fail, or when the first answer it gets for
//! this download is a refusal: links can be signed for the address they were made for, and a
//! hotspot's login page answers in place of the server. It gets another chance after a while,
//! with a single worker first.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use super::bind::can_pin;
use super::bridge::{Bridge, DialError};
use super::{NetworkInterface, NetworkKind, NetworkState, NetworkView};
use crate::request::ProxyConfig;
use crate::speed::SpeedMeter;

/// How often the interfaces are looked at while a download uses chosen networks. Nothing tells a
/// process on every system when one appears, goes away or gets a new address.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// Longest time a network is left out before it is tried again.
const MAX_BENCH: Duration = Duration::from_secs(300);

/// Lists the computer's networks ([`super::list_interfaces`], replaced in tests).
pub(crate) type ListInterfaces = Arc<dyn Fn() -> io::Result<Vec<NetworkInterface>> + Send + Sync>;

/// Why a network is benched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bench {
    /// The server can't be reached through it.
    Unreachable,
    /// The server doesn't serve this download through it.
    Refused,
}

impl Bench {
    /// How long it is left out the first time; doubled while it keeps failing.
    fn first(self) -> Duration {
        match self {
            Bench::Unreachable => Duration::from_secs(10),
            Bench::Refused => Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// As last seen; kept when it goes away, for its name.
    iface: Option<NetworkInterface>,
    present: bool,
    chosen: bool,
    /// Cancelled to cut the connections through it.
    cut: CancellationToken,
    /// Workers on it.
    workers: usize,
    /// It delivered something for this download.
    proven: bool,
    benched_until: Option<Instant>,
    /// How long it was benched last; `None` once it works.
    penalty: Option<Duration>,
    meter: SpeedMeter,
}

impl State {
    fn usable(&self) -> bool {
        self.present && self.chosen
    }

    /// Whether a worker may go there: not benched, and after a bench only one at a time until it
    /// works again.
    fn open(&self, now: Instant) -> bool {
        self.usable()
            && self.benched_until.is_none_or(|t| now >= t)
            && (self.penalty.is_none() || self.workers == 0)
    }

    fn forgive(&mut self) {
        self.benched_until = None;
        self.penalty = None;
    }

    fn cut(&mut self) {
        std::mem::take(&mut self.cut).cancel();
    }
}

/// One of the chosen networks.
#[derive(Debug)]
pub(crate) struct Network {
    id: String,
    /// Bytes it delivered.
    pub(super) down: AtomicU64,
    state: Mutex<State>,
}

impl Network {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("network state lock")
    }

    /// The interface to dial through (`None` while it isn't there), and what cuts the connection
    /// again.
    pub(super) fn link(&self) -> (Option<NetworkInterface>, CancellationToken) {
        let s = self.state();
        (s.iface.clone().filter(|_| s.usable()), s.cut.clone())
    }

    /// Whether nothing is known about it yet: it neither delivered nor failed.
    pub(super) fn untried(&self) -> bool {
        let s = self.state();
        !s.proven && s.penalty.is_none()
    }

    pub(super) fn name(&self) -> String {
        self.shown(&self.state())
    }

    /// What it is called. Ids stay out of the log: they can hold a phone's serial number.
    fn shown(&self, s: &State) -> String {
        s.iface
            .as_ref()
            .map_or_else(|| self.id.clone(), |i| i.display_name.clone())
    }

    fn view(&self) -> NetworkView {
        let downloaded = self.down.load(Ordering::Relaxed);
        let mut s = self.state();
        let speed = s.meter.update(downloaded, Instant::now());
        NetworkView {
            id: self.id.clone(),
            name: self.shown(&s),
            kind: s.iface.as_ref().map_or(NetworkKind::Other, |i| i.kind),
            state: if !s.present {
                NetworkState::NotConnected
            } else if s.penalty.is_some() {
                NetworkState::NotResponding
            } else {
                NetworkState::Ready
            },
            downloaded,
            speed,
            connections: s.workers as u32,
        }
    }
}

/// A worker's place on a network. Dropping it closes its connections.
#[derive(Debug)]
pub(crate) struct Lease {
    network: Arc<Network>,
    bridge: Bridge,
}

impl Lease {
    /// The proxy that sends the worker's client through the network.
    pub(crate) fn proxy(&self) -> ProxyConfig {
        self.bridge.proxy()
    }

    pub(crate) fn name(&self) -> String {
        self.network.name()
    }

    #[cfg(test)]
    pub(super) fn bridge(&self) -> &Bridge {
        &self.bridge
    }

    /// Whether the network delivered something for this download.
    pub(crate) fn proven(&self) -> bool {
        self.network.state().proven
    }

    /// See [`Bridge::failed`].
    pub(crate) fn failed(&self) -> bool {
        self.bridge.failed()
    }

    /// See [`Bridge::take_failure`].
    pub(crate) fn take_failure(&self) -> Option<DialError> {
        self.bridge.take_failure()
    }

    /// The network answered as it should.
    pub(crate) fn worked(&self) {
        let mut s = self.network.state();
        s.proven = true;
        s.forgive();
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.network.state().workers -= 1;
    }
}

/// What a worker does before its next request.
#[derive(Debug)]
pub(crate) enum Assign {
    /// It stays where it is.
    Keep,
    /// It goes to another network, or (`None`) to the system's route.
    Move(Option<Lease>),
}

/// Whether a network other than `than` can take a worker.
fn other_open(networks: &[Arc<Network>], than: &Arc<Network>, now: Instant) -> bool {
    networks
        .iter()
        .any(|n| !Arc::ptr_eq(n, than) && n.state().open(now))
}

/// See the module documentation.
pub(crate) struct NetworkPool {
    list: ListInterfaces,
    connect_timeout: Duration,
    networks: Mutex<Vec<Arc<Network>>>,
    /// Cancelled when the download ends.
    closed: CancellationToken,
    watching: AtomicBool,
    /// Where the interfaces are followed: the choice can change from outside the runtime.
    runtime: Option<tokio::runtime::Handle>,
}

impl std::fmt::Debug for NetworkPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("NetworkPool").field(&*self.lock()).finish()
    }
}

impl Drop for NetworkPool {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

impl NetworkPool {
    /// The networks with the ids `chosen`. With none chosen, or none of them connected, workers
    /// use the system's route.
    pub(crate) fn new(
        list: ListInterfaces,
        chosen: &[String],
        connect_timeout: Duration,
    ) -> Arc<NetworkPool> {
        let pool = Arc::new(NetworkPool {
            list,
            connect_timeout,
            networks: Mutex::default(),
            closed: CancellationToken::new(),
            watching: AtomicBool::new(false),
            runtime: tokio::runtime::Handle::try_current().ok(),
        });
        pool.choose(chosen);
        pool
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Arc<Network>>> {
        self.networks.lock().expect("networks lock")
    }

    /// Changes the chosen networks. Connections through the ones that aren't any more are cut.
    pub(crate) fn choose(self: &Arc<Self>, chosen: &[String]) {
        {
            let mut networks = self.lock();
            for id in chosen {
                if !networks.iter().any(|n| n.id == *id) {
                    networks.push(Arc::new(Network {
                        id: id.clone(),
                        down: AtomicU64::new(0),
                        state: Mutex::default(),
                    }));
                }
            }
            for n in networks.iter() {
                let mut s = n.state();
                s.chosen = chosen.contains(&n.id);
                if !s.chosen {
                    s.cut();
                    s.forgive();
                }
            }
        }
        if !chosen.is_empty() && !self.closed.is_cancelled() {
            self.look((self.list)());
            self.watch();
        }
    }

    /// Follows the interfaces until the download ends.
    fn watch(self: &Arc<Self>) {
        let Some(runtime) = &self.runtime else { return };
        if self.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        let pool: Weak<NetworkPool> = Arc::downgrade(self);
        let closed = self.closed.clone();
        let list = self.list.clone();
        runtime.spawn(async move {
            loop {
                tokio::select! {
                    _ = closed.cancelled() => return,
                    _ = tokio::time::sleep(LOOK_EVERY) => {}
                }
                let list = list.clone();
                let Ok(found) = tokio::task::spawn_blocking(move || list()).await else {
                    return;
                };
                let Some(pool) = pool.upgrade() else { return };
                pool.look(found);
            }
        });
    }

    /// Takes in what interfaces there are now.
    fn look(&self, found: io::Result<Vec<NetworkInterface>>) {
        let found = match found {
            Ok(f) => f,
            Err(e) => {
                // Nothing known at the start: the system's route. Later: as before.
                tracing::warn!(error = %e, "cannot list the network interfaces");
                return;
            }
        };
        for n in self.lock().iter() {
            let now = found.iter().find(|i| i.id == n.id);
            let mut s = n.state();
            match now {
                Some(iface) if s.present && s.iface.as_ref() == Some(iface) => {}
                Some(iface) => {
                    // Checked when it appears: an old Linux kernel lets only root pin sockets.
                    if !s.present
                        && let Err(e) = can_pin(iface)
                    {
                        if s.iface.is_none() {
                            tracing::warn!(network = iface.name, error = %e, "connections can't be sent through this network");
                        }
                        s.iface = Some(iface.clone());
                        continue;
                    }
                    // Connections from an address it doesn't have any more are dead.
                    let moved = s.iface.as_ref().is_some_and(|old| {
                        old.index != iface.index
                            || !old.addresses.iter().any(|a| iface.addresses.contains(a))
                    });
                    if moved {
                        s.cut();
                    }
                    if moved || !s.present {
                        s.forgive();
                    }
                    s.present = true;
                    s.iface = Some(iface.clone());
                }
                None if s.present => {
                    tracing::info!(network = n.shown(&s), "the network went away");
                    s.present = false;
                    s.cut();
                }
                None => {}
            }
        }
    }

    /// Where a worker that is on `current` sends its next request.
    pub(crate) fn assign(self: &Arc<Self>, current: Option<&Lease>) -> io::Result<Assign> {
        let now = Instant::now();
        // Held throughout: two workers must not both take the last place.
        let networks = self.lock();
        let is_current = |n: &Arc<Network>| current.is_some_and(|c| Arc::ptr_eq(&c.network, n));
        let best = networks
            .iter()
            .filter(|n| !is_current(n))
            .map(|n| (n, n.state()))
            .filter(|(_, s)| s.open(now))
            .min_by_key(|(_, s)| s.workers)
            .map(|(n, s)| (n.clone(), s.workers));
        if let Some(c) = current {
            let s = c.network.state();
            let benched = s.benched_until.is_some_and(|t| now < t);
            if s.usable() {
                match &best {
                    None => return Ok(Assign::Keep),
                    Some((_, workers)) if !benched && workers + 1 >= s.workers => {
                        return Ok(Assign::Keep);
                    }
                    Some(_) => {}
                }
            }
        }
        let next = best.map(|(n, _)| n).or_else(|| {
            // All of them are benched: the one that is tried again first. Failing there is an
            // ordinary failure with ordinary retries.
            networks
                .iter()
                .filter(|n| n.state().usable())
                .min_by_key(|n| n.state().benched_until)
                .cloned()
        });
        match next {
            None if current.is_none() => Ok(Assign::Keep),
            None => Ok(Assign::Move(None)),
            Some(network) => {
                let has_other = other_open(&networks, &network, now);
                let bridge = Bridge::start(network.clone(), self.connect_timeout, has_other)?;
                network.state().workers += 1;
                Ok(Assign::Move(Some(Lease { network, bridge })))
            }
        }
    }

    /// Leaves the lease's network out for a while. Returns whether another one can take over.
    pub(crate) fn bench(&self, lease: &Lease, why: Bench) -> bool {
        let now = Instant::now();
        let networks = self.lock();
        {
            let mut s = lease.network.state();
            // Workers that fail together count once.
            if s.benched_until.is_none_or(|t| now >= t) {
                let penalty = s
                    .penalty
                    .map_or(why.first(), |p| (p * 2).max(why.first()))
                    .min(MAX_BENCH);
                s.penalty = Some(penalty);
                s.benched_until = Some(now + penalty);
                tracing::info!(
                    network = lease.network.shown(&s),
                    ?why,
                    ?penalty,
                    "network left out"
                );
            }
        }
        other_open(&networks, &lease.network, now)
    }

    /// Whether another network than the lease's can take a worker.
    pub(crate) fn has_other(&self, lease: &Lease) -> bool {
        other_open(&self.lock(), &lease.network, Instant::now())
    }

    /// How many of the chosen networks are connected.
    pub(crate) fn connected(&self) -> usize {
        self.lock().iter().filter(|n| n.state().usable()).count()
    }

    /// Progress per network: the chosen ones, and any other that delivered something.
    pub(crate) fn snapshot(&self) -> Vec<NetworkView> {
        self.lock()
            .iter()
            .filter(|n| n.state().chosen || n.down.load(Ordering::Relaxed) > 0)
            .map(|n| n.view())
            .collect()
    }

    /// The download ended: stops following the interfaces and closes what is still open.
    pub(crate) fn close(&self) {
        self.closed.cancel();
        for n in self.lock().iter() {
            n.state().cut();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::NetworkAddress;
    use super::*;

    /// A stand-in for a network: a loopback address to connect from.
    pub(crate) fn loopback(id: &str, address: &str) -> NetworkInterface {
        NetworkInterface {
            id: id.into(),
            // What sockets are pinned to has to exist.
            name: if cfg!(target_os = "linux") { "lo" } else { id }.into(),
            display_name: id.to_uppercase(),
            kind: NetworkKind::Other,
            index: 1,
            index_v6: 1,
            addresses: vec![NetworkAddress {
                address: address.parse().unwrap(),
                prefix: Some(8),
            }],
        }
    }

    pub(crate) fn pool_of(list: Vec<NetworkInterface>) -> Arc<NetworkPool> {
        let ids: Vec<String> = list.iter().map(|i| i.id.clone()).collect();
        NetworkPool::new(
            Arc::new(move || Ok(list.clone())),
            &ids,
            Duration::from_secs(5),
        )
    }

    fn two() -> Arc<NetworkPool> {
        pool_of(vec![loopback("a", "127.0.0.1"), loopback("b", "127.0.0.1")])
    }

    fn place(pool: &Arc<NetworkPool>) -> Lease {
        match pool.assign(None).unwrap() {
            Assign::Move(Some(l)) => l,
            other => panic!("{other:?}"),
        }
    }

    /// Asks again for a worker that has a place, as before each request.
    fn again(pool: &Arc<NetworkPool>, lease: &mut Option<Lease>) -> Option<String> {
        if let Assign::Move(next) = pool.assign(lease.as_ref()).unwrap() {
            *lease = next;
        }
        lease.as_ref().map(|l| l.network.id.clone())
    }

    fn workers(pool: &NetworkPool) -> Vec<u32> {
        pool.snapshot().iter().map(|n| n.connections).collect()
    }

    #[tokio::test]
    async fn workers_are_spread_evenly() {
        let pool = two();
        let mut leases: Vec<Option<Lease>> = (0..6).map(|_| Some(place(&pool))).collect();
        assert_eq!(workers(&pool), [3, 3]);
        for l in &mut leases {
            again(&pool, l);
        }
        assert_eq!(workers(&pool), [3, 3], "nobody moves without a reason");
        drop(leases);
        assert_eq!(workers(&pool), [0, 0]);
    }

    #[tokio::test]
    async fn no_networks_means_the_systems_route() {
        for pool in [
            pool_of(Vec::new()),
            // Chosen, but not connected.
            NetworkPool::new(
                Arc::new(|| Ok(Vec::new())),
                &["a".into()],
                Duration::from_secs(5),
            ),
            NetworkPool::new(
                Arc::new(|| Err(io::ErrorKind::PermissionDenied.into())),
                &["a".into()],
                Duration::from_secs(5),
            ),
        ] {
            assert!(matches!(pool.assign(None).unwrap(), Assign::Keep));
            assert_eq!(pool.connected(), 0);
        }
    }

    #[tokio::test]
    async fn workers_leave_a_dead_network_and_try_it_again_one_at_a_time() {
        let pool = two();
        let mut leases: Vec<Option<Lease>> = (0..4).map(|_| Some(place(&pool))).collect();
        let dead = leases[0].as_ref().unwrap();
        assert!(pool.has_other(dead));
        assert!(pool.bench(dead, Bench::Unreachable));
        for l in &mut leases {
            assert_eq!(again(&pool, l).as_deref(), Some("b"));
        }
        assert_eq!(pool.snapshot()[0].state, NetworkState::NotResponding);

        // The bench is over: one worker tries it.
        let a = pool.lock()[0].clone();
        a.state().benched_until = Some(Instant::now());
        for l in &mut leases {
            again(&pool, l);
        }
        assert_eq!(workers(&pool), [1, 3]);

        // It works again, so the others follow.
        let on_a = leases
            .iter()
            .flatten()
            .find(|l| l.network.id == "a")
            .unwrap();
        on_a.worked();
        for l in &mut leases {
            again(&pool, l);
        }
        assert_eq!(workers(&pool), [2, 2]);
        assert_eq!(pool.snapshot()[0].state, NetworkState::Ready);
    }

    #[tokio::test]
    async fn a_network_that_keeps_failing_is_left_out_longer() {
        let pool = two();
        let l = place(&pool);
        let left = |pool: &NetworkPool| pool.lock()[0].state().penalty.unwrap().as_secs();
        pool.bench(&l, Bench::Unreachable);
        pool.bench(&l, Bench::Unreachable);
        assert_eq!(left(&pool), 10, "failing together counts once");
        for expected in [20, 40, 80, 160, 300, 300] {
            l.network.state().benched_until = Some(Instant::now());
            pool.bench(&l, Bench::Unreachable);
            assert_eq!(left(&pool), expected);
        }
    }

    #[tokio::test]
    async fn the_only_network_is_kept_when_it_fails() {
        let pool = pool_of(vec![loopback("a", "127.0.0.1")]);
        let mut l = Some(place(&pool));
        assert!(!pool.bench(l.as_ref().unwrap(), Bench::Unreachable));
        assert_eq!(again(&pool, &mut l).as_deref(), Some("a"));
        // A new worker has nowhere else to go either.
        assert_eq!(place(&pool).network.id, "a");
    }

    #[tokio::test]
    async fn networks_come_and_go_during_a_download() {
        let pool = pool_of(vec![loopback("a", "127.0.0.1")]);
        pool.choose(&["a".into(), "phone".into()]);
        let mut leases: Vec<Option<Lease>> = (0..4).map(|_| Some(place(&pool))).collect();
        assert_eq!(workers(&pool), [4, 0]);
        assert_eq!(pool.snapshot()[1].state, NetworkState::NotConnected);

        // The phone is plugged in.
        let both = vec![loopback("a", "127.0.0.1"), loopback("phone", "127.0.0.1")];
        pool.look(Ok(both));
        for l in &mut leases {
            again(&pool, l);
        }
        assert_eq!(workers(&pool), [2, 2]);

        // And pulled out: its connections are cut and its workers move back.
        let (_, cut) = pool.lock()[1].link();
        pool.look(Ok(vec![loopback("a", "127.0.0.1")]));
        assert!(cut.is_cancelled());
        for l in &mut leases {
            again(&pool, l);
        }
        assert_eq!(workers(&pool), [4, 0]);

        // Nothing is chosen any more: the system's route.
        let (_, cut) = pool.lock()[0].link();
        pool.choose(&[]);
        assert!(cut.is_cancelled());
        for l in &mut leases {
            assert_eq!(again(&pool, l), None);
        }
    }

    #[tokio::test]
    async fn a_new_address_cuts_the_old_connections() {
        let pool = pool_of(vec![loopback("a", "127.0.0.1")]);
        let (_, cut) = pool.lock()[0].link();
        pool.look(Ok(vec![loopback("a", "127.0.0.1")]));
        assert!(!cut.is_cancelled());
        pool.look(Ok(vec![loopback("a", "127.0.0.9")]));
        assert!(cut.is_cancelled());
        let (iface, cut) = pool.lock()[0].link();
        assert_eq!(iface.unwrap().addresses[0].address.to_string(), "127.0.0.9");
        assert!(!cut.is_cancelled());
    }
}
