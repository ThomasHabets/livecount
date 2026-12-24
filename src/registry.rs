use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZero;
use std::sync::LazyLock;

use futures::{pin_mut, select};
use futures_timer::Delay;
use futures_util::FutureExt;
use log::{debug, error, info, warn};
use prometheus::{
    Histogram, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Registry as PromReg,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::SendError;
use tokio::time::{Duration, Instant};

const OVERFLOW: &str = "overflow";
const CHANNEL_SIZE: usize = 10_000;
const THROTTLE_PERIOD: Duration = Duration::from_secs(1);

pub static REGISTRY: LazyLock<PromReg> = LazyLock::new(PromReg::new);

pub static PING_LATENCY: LazyLock<Histogram> = LazyLock::new(|| {
    use prometheus::HistogramOpts;
    let metric = Histogram::with_opts(
        HistogramOpts::new("ping_latency_ms", "Ping latency")
            .buckets(prometheus::exponential_buckets(1.0, 2.0f64.sqrt(), 20).unwrap()),
    )
    .unwrap();
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

pub static TOTAL_ACTIVE: LazyLock<IntGauge> = LazyLock::new(|| {
    let metric =
        IntGauge::new("total_active", "Total active sessions").expect("metric can't be created");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

pub static PAGE_ACTIVE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let metric = IntGaugeVec::new(
        prometheus::Opts::new("page_active", "Active sessions per page"),
        &["page"],
    )
    .expect("failed to create page_active metric");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

static THROTTLE_TRANSITIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let metric = IntCounterVec::new(
        prometheus::Opts::new(
            "page_throttle_transitions_total",
            "Times pages entered or left update throttling.",
        ),
        &["transition"],
    )
    .expect("failed to create throttle transition counter");
    for transition in ["entered", "left"] {
        metric.with_label_values(&[transition]);
    }
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

static PUBLISHES_PREVENTED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let metric = IntCounterVec::new(
        prometheus::Opts::new(
            "page_publishes_prevented_total",
            "Pending page broadcasts superseded by newer counts.",
        ),
        &["page"],
    )
    .expect("failed to create prevented publish counter");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

static UPDATES_PREVENTED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let metric = IntCounterVec::new(
        prometheus::Opts::new(
            "page_updates_prevented_total",
            "Individual subscriber updates avoided by superseding pending broadcasts.",
        ),
        &["page"],
    )
    .expect("failed to create prevented update counter");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

pub static TIMEOUTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let metric = IntCounterVec::new(
        prometheus::Opts::new("timeouts", "Websocket timeout counter"),
        &["type"],
    )
    .expect("failed to create timeouts metric");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

pub static UPDATES_SENT: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let metric = IntCounterVec::new(
        prometheus::Opts::new(
            "updates_sent",
            "Total updates sent across all websockets to all clients.",
        ),
        &["type", "status"],
    )
    .expect("failed to create metric");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

pub static REGISTRATIONS: LazyLock<IntCounter> = LazyLock::new(|| {
    let metric = IntCounter::new("registrations", "Total websocket registrations.")
        .expect("failed to create metric");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

pub static WS_RX_TYPE: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let metric = IntCounterVec::new(
        prometheus::Opts::new("websocket_rx", "Received websocket messages, by type."),
        &["type"],
    )
    .expect("failed to create metric");
    REGISTRY.register(Box::new(metric.clone())).unwrap();
    metric
});

#[derive(Debug)]
pub struct Handle {
    id: u64,

    // TODO: optimize this so that not all handles keep a
    // copy of the key.
    key: String,

    ch: mpsc::Receiver<u64>,
    control: mpsc::Sender<Request>,
}

impl Handle {
    pub async fn next(&mut self) -> Option<u64> {
        self.ch.recv().await
    }

    pub async fn close(self) {
        let ch = self.control.clone();
        ch.send(Request::Unregister(self))
            .await
            .expect("failed to send unregister");
    }
}

#[derive(Debug)]
pub enum Request {
    Register(String, mpsc::Sender<Handle>),
    Unregister(Handle),
    #[cfg(test)]
    Stop,
}

type Deadlines = BTreeSet<(Instant, String)>;

/// Pending and Recovering form one throttling episode. A busy page can
/// alternate between them without logging another entry or exit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ThrottleState {
    /// No timer is scheduled. Spending credit alone does not start throttling.
    #[default]
    Normal,
    /// Send the latest count at the earliest time the budget permits.
    /// Further changes can move this deadline as the audience changes.
    Pending {
        at: Instant,
        // Preserve the original fanout before the next join or departure.
        recipients: usize,
    },
    /// The batch was sent. Return to Normal at Page::full_at unless a
    /// new update spends more credit or requires another pending batch.
    Recovering,
}

#[derive(Default)]
struct Page {
    subscribers: HashSet<u64>,
    // When the token bucket will next be completely full.
    full_at: Option<Instant>,
    throttle: ThrottleState,
    // The last joiner already received the current count.
    initial_recipient: Option<u64>,
}

impl Page {
    /// Log only when crossing the boundary between normal and throttled.
    fn set_throttle(&mut self, key: &str, next: ThrottleState) {
        let previous = std::mem::replace(&mut self.throttle, next);
        let action = match (previous, next) {
            (ThrottleState::Normal, ThrottleState::Normal) => return,
            (ThrottleState::Normal, _) => "entered",
            (_, ThrottleState::Normal) => "left",
            _ => return,
        };
        THROTTLE_TRANSITIONS.with_label_values(&[action]).inc();
        info!(
            "Page {key} {action} throttling ({} subscribers)",
            self.subscribers.len()
        );
    }

    /// Remove the current timer before rescheduling or dropping the page.
    /// Keep the state until we know whether the throttling episode ends.
    fn cancel(&self, key: &str, deadlines: &mut Deadlines) {
        let at = match self.throttle {
            ThrottleState::Normal => return,
            ThrottleState::Pending { at, .. } => at,
            ThrottleState::Recovering => self.full_at.expect("recovery requires a refill time"),
        };
        deadlines.remove(&(at, key.to_owned()));
    }

    /// Only a membership change can supersede a pending broadcast.
    /// A timer retry delivers that broadcast and does not prevent one.
    fn publish_change(
        &mut self,
        key: &str,
        senders: &HashMap<u64, mpsc::Sender<u64>>,
        rate: Option<NonZero<usize>>,
        deadlines: &mut Deadlines,
    ) {
        if let ThrottleState::Pending { recipients, .. } = self.throttle {
            PUBLISHES_PREVENTED.with_label_values(&[key]).inc();
            UPDATES_PREVENTED
                .with_label_values(&[key])
                .inc_by(recipients as u64);
        }
        self.publish(key, senders, rate, deadlines);
    }

    /// Queue the current count for each recipient or schedule one retry.
    /// Each change replaces the pending deadline, so the retry uses the
    /// latest subscriber count and skips intermediate counts.
    ///
    /// Charge one update per recipient, excluding the new subscriber who
    /// already received this count on registration.
    fn publish(
        &mut self,
        key: &str,
        senders: &HashMap<u64, mpsc::Sender<u64>>,
        rate: Option<NonZero<usize>>,
        deadlines: &mut Deadlines,
    ) {
        self.cancel(key, deadlines);
        let count = self.subscribers.len();
        let recipients = count - usize::from(self.initial_recipient.is_some());
        if recipients == 0 {
            self.set_throttle(key, ThrottleState::Normal);
            return;
        }
        if let Some(rate) = rate {
            let now = Instant::now();
            let full = self.full_at.unwrap_or(now).max(now);
            // A request can win the select just as the recovery timer fires.
            if self.throttle == ThrottleState::Recovering && full == now {
                self.set_throttle(key, ThrottleState::Normal);
            }
            let cost = THROTTLE_PERIOD.mul_f64(recipients as f64 / rate.get() as f64);
            // Oversized broadcasts require a full bucket and borrow against
            // future periods. Smaller broadcasts can use partial credit.
            let credit = THROTTLE_PERIOD.saturating_sub(cost);
            if full - now > credit {
                let at = full - credit;
                deadlines.insert((at, key.to_owned()));
                self.set_throttle(key, ThrottleState::Pending { at, recipients });
                return;
            }
            self.full_at = Some(full + cost);
            if self.throttle != ThrottleState::Normal {
                self.set_throttle(key, ThrottleState::Recovering);
                deadlines.insert((full + cost, key.to_owned()));
            }
        }

        for id in &self.subscribers {
            if Some(*id) != self.initial_recipient {
                if let Err(err) = senders[id].try_send(count as u64) {
                    warn!("Failed to publish to channel ID {id}: {err}");
                }
            }
        }
    }
}

pub struct Registry {
    ch: mpsc::Sender<Request>,
    _join: tokio::task::JoinHandle<()>,
}

impl Registry {
    /// Start the registry with up to `max_pages` individually tracked pages.
    /// Each page has its own budget of `rate` updates per `THROTTLE_PERIOD`
    /// shared across subscribers. Passing `None` disables the corresponding limit.
    pub fn new(max_pages: Option<NonZero<usize>>, rate: Option<NonZero<usize>>) -> Registry {
        LazyLock::force(&THROTTLE_TRANSITIONS);
        let (tx, rx) = mpsc::channel(CHANNEL_SIZE);
        Registry {
            ch: tx.clone(),
            _join: tokio::spawn(async move { Self::main(tx.clone(), rx, max_pages, rate).await }),
        }
    }

    fn set_page_active(key: &str, count: usize) {
        match i64::try_from(count) {
            Ok(v) => PAGE_ACTIVE.with_label_values(&[key]).set(v),
            Err(e) => error!("Failed to convert {count} to i64 for page_active: {e}"),
        }
    }

    /// Process membership changes and deferred broadcasts in the same task.
    /// Waiting on the earliest deadline lets a quiet page deliver its final
    /// count without polling every page or waiting for another request.
    async fn main(
        tx: mpsc::Sender<Request>,
        mut rx: mpsc::Receiver<Request>,
        max_pages: Option<NonZero<usize>>,
        rate: Option<NonZero<usize>>,
    ) {
        let mut tx_map: HashMap<u64, mpsc::Sender<u64>> = HashMap::new();
        let mut key_map: HashMap<String, Page> = HashMap::new();
        let mut deadlines = Deadlines::new();
        let mut current_id = 0;
        loop {
            let request = if let Some((at, _)) = deadlines.first() {
                tokio::select! {
                    _ = tokio::time::sleep_until(*at) => {
                        let key = deadlines.first().unwrap().1.clone();
                        let page = key_map.get_mut(&key).unwrap();
                        match page.throttle {
                            ThrottleState::Pending { .. } => page.publish(&key, &tx_map, rate, &mut deadlines),
                            ThrottleState::Recovering => {
                                deadlines.pop_first();
                                page.set_throttle(&key, ThrottleState::Normal);
                            }
                            ThrottleState::Normal => unreachable!("normal pages have no timer"),
                        }
                        continue;
                    }
                    request = rx.recv() => request,
                }
            } else {
                rx.recv().await
            };
            match request {
                Some(Request::Register(key, ch)) => {
                    debug!("Registering");
                    REGISTRATIONS.inc();
                    let (ctx, crx) = mpsc::channel(CHANNEL_SIZE);

                    // Page keys are URLs, so the overflow label is distinct.
                    let overflow = max_pages.is_some_and(|limit| {
                        let tracked = key_map.len() - usize::from(key_map.contains_key(OVERFLOW));
                        key == OVERFLOW || (tracked >= limit.get() && !key_map.contains_key(&key))
                    });
                    let key = if overflow { OVERFLOW.to_owned() } else { key };
                    if overflow {
                        ctx.try_send(0).expect("new subscriber channel is empty");
                    }
                    let entry = key_map.entry(key.to_owned()).or_default();
                    current_id += 1;
                    let id = current_id;
                    entry.subscribers.insert(id);

                    let handle = Handle {
                        id,
                        key: key.clone(),
                        ch: crx,
                        control: tx.clone(),
                    };

                    tx_map.insert(id, ctx);
                    debug!(
                        "After register: {} active connections (key {key})",
                        tx_map.len()
                    );

                    // Overflow sessions never broadcast, so avoid scanning the whole group.
                    if !overflow {
                        entry.subscribers.retain(|id| {
                            if tx_map.get(id).is_some_and(|sender| !sender.is_closed()) {
                                true
                            } else {
                                tx_map.remove(id);
                                false
                            }
                        });
                    }

                    TOTAL_ACTIVE.set(i64::try_from(tx_map.len()).unwrap());
                    let count = entry.subscribers.len();
                    Self::set_page_active(&key, count);
                    if !overflow {
                        if count == 1 {
                            PUBLISHES_PREVENTED.with_label_values(&[&key]);
                            UPDATES_PREVENTED.with_label_values(&[&key]);
                        }
                        tx_map[&id]
                            .try_send(count as u64)
                            .expect("new subscriber channel is empty");
                        entry.initial_recipient = Some(id);
                        entry.publish_change(&key, &tx_map, rate, &mut deadlines);
                    }
                    if let Err(err) = ch.send(handle).await {
                        warn!("Failed to send handle back during register(): {}", err);
                    };
                }
                Some(Request::Unregister(handle)) => {
                    debug!("Unregistering {}", handle.id);
                    let key = handle.key;
                    tx_map.remove(&handle.id);
                    let Some(entry) = key_map.get_mut(&key) else {
                        warn!("Missing page during unregister: {key}");
                        continue;
                    };
                    entry.subscribers.remove(&handle.id);
                    let remaining = entry.subscribers.len();
                    if remaining == 0 {
                        entry.cancel(&key, &mut deadlines);
                        entry.set_throttle(&key, ThrottleState::Normal);
                        key_map.remove(&key);
                        if max_pages.is_none() || key != OVERFLOW {
                            for counter in [&*PUBLISHES_PREVENTED, &*UPDATES_PREVENTED] {
                                if let Err(err) = counter.remove_label_values(&[&key]) {
                                    warn!("Failed to remove throttling counter for {key}: {err}");
                                }
                            }
                        }
                        if let Err(err) = PAGE_ACTIVE.remove_label_values(&[&key]) {
                            warn!("Failed to remove page_active for {key}: {err}");
                        }
                    } else {
                        Self::set_page_active(&key, remaining);
                        if max_pages.is_none() || key != OVERFLOW {
                            entry.initial_recipient = None;
                            entry.publish_change(&key, &tx_map, rate, &mut deadlines);
                        }
                    }
                    debug!("After unregister: {} active connections", tx_map.len());
                    TOTAL_ACTIVE.set(i64::try_from(tx_map.len()).unwrap());
                }
                #[cfg(test)]
                Some(Request::Stop) => break,
                None => {
                    warn!("control channel shutting down?");
                    break;
                }
            };
        }
    }

    pub async fn register(&self, key: &str) -> Option<Handle> {
        let (tx, mut rx) = mpsc::channel(CHANNEL_SIZE);
        if let Err(err) = self.send(Request::Register(key.to_string(), tx)).await {
            warn!("Failed to register: {}", err);
            return None;
        }
        let rfut = rx.recv().fuse();
        let tfut = Delay::new(Duration::from_secs(60)).fuse();
        pin_mut!(rfut, tfut);
        select! {
            ret = rfut => ret,
            _ = tfut => {
                error!("Register timeout");
                std::process::exit(1);
            }
        }
    }

    async fn send(&self, req: Request) -> Result<(), SendError<Request>> {
        self.ch.send(req).await
    }

    #[cfg(test)]
    pub async fn stop(self) -> Result<(), tokio::task::JoinError> {
        self.send(Request::Stop).await.expect("TODO");
        self._join.await
    }
}

#[cfg(test)]
mod tests {
    use crate::Registry;

    fn page_active(page: &str) -> Option<f64> {
        let families = super::REGISTRY.gather();
        families
            .iter()
            .find(|family| family.name() == "page_active")?
            .get_metric()
            .iter()
            .find(|metric| {
                metric
                    .get_label()
                    .iter()
                    .any(|label| label.name() == "page" && label.value() == page)
            })
            .map(|metric| metric.get_gauge().value())
    }

    #[tokio::test(start_paused = true)]
    async fn successive_batches_share_one_throttling_episode() {
        use super::{Deadlines, Page, ThrottleState, THROTTLE_PERIOD};
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let senders = std::collections::HashMap::from([(1, tx)]);
        let entered = super::THROTTLE_TRANSITIONS.with_label_values(&["entered"]);
        let left = super::THROTTLE_TRANSITIONS.with_label_values(&["left"]);
        let before = (entered.get(), left.get());
        let mut page = Page::default();
        page.subscribers.insert(1);
        let mut deadlines = Deadlines::new();
        let rate = super::NonZero::new(1);
        page.publish("batch", &senders, rate, &mut deadlines);
        assert_eq!(page.throttle, ThrottleState::Normal);
        assert_eq!(rx.try_recv(), Ok(1));

        for _ in 0..2 {
            page.publish("batch", &senders, rate, &mut deadlines);
            assert_eq!(
                page.throttle,
                ThrottleState::Pending {
                    at: page.full_at.unwrap(),
                    recipients: 1
                }
            );
            assert_eq!(deadlines.len(), 1);
            assert!(rx.is_empty());
            tokio::time::advance(THROTTLE_PERIOD).await;
            page.publish("batch", &senders, rate, &mut deadlines);
            assert_eq!(page.throttle, ThrottleState::Recovering);
            assert_eq!(deadlines.len(), 1);
            assert_eq!(rx.try_recv(), Ok(1));
        }

        // A request arriving at the recovery deadline can win the select.
        tokio::time::advance(THROTTLE_PERIOD).await;
        page.publish("batch", &senders, rate, &mut deadlines);
        assert_eq!(page.throttle, ThrottleState::Normal);
        assert!(deadlines.is_empty());
        // Other registry tests may share these process-wide counters.
        assert!(entered.get() > before.0);
        assert!(left.get() > before.1);
    }

    #[tokio::test(start_paused = true)]
    async fn batches_by_recipient_count_and_flushes_without_more_events() {
        use tokio::time::{advance, timeout, Duration, Instant};
        let reg = Registry::new(None, super::NonZero::new(2));
        let start = Instant::now();
        let mut a = reg.register("busy").await.unwrap();
        let mut b = reg.register("busy").await.unwrap();
        let mut c = reg.register("busy").await.unwrap();
        let mut d = reg.register("busy").await.unwrap();
        assert_eq!(a.ch.try_recv(), Ok(1));
        assert_eq!(a.ch.try_recv(), Ok(2));
        assert_eq!(b.ch.try_recv(), Ok(2));
        assert_eq!(c.ch.try_recv(), Ok(3));
        assert_eq!(d.ch.try_recv(), Ok(4));
        assert_eq!(page_active("busy"), Some(4.0));
        let prevented = super::PUBLISHES_PREVENTED.with_label_values(&["busy"]);
        assert_eq!(prevented.get(), 1);
        assert_eq!(
            super::UPDATES_PREVENTED.with_label_values(&["busy"]).get(),
            2
        );

        let mut other = reg.register("quiet").await.unwrap();
        let other2 = reg.register("quiet").await.unwrap();
        assert_eq!(other.ch.try_recv(), Ok(1));
        assert_eq!(other.ch.try_recv(), Ok(2));
        assert_eq!(start.elapsed(), Duration::ZERO);

        // One of two tokens was spent on the second join. The next
        // broadcast needs a full bucket and skips the intermediate 3.
        advance(Duration::from_millis(499)).await;
        assert!(a.ch.is_empty());
        assert_eq!(
            timeout(Duration::from_millis(5), a.next()).await,
            Ok(Some(4))
        );
        assert_eq!(b.ch.try_recv(), Ok(4));
        assert_eq!(c.ch.try_recv(), Ok(4));
        assert!(d.ch.is_empty());

        // The three recipients cost 1.5 seconds at two updates/second.
        d.close().await;
        tokio::task::yield_now().await;
        assert_eq!(page_active("busy"), Some(3.0));
        advance(Duration::from_millis(1499)).await;
        assert!(a.ch.is_empty());
        assert_eq!(
            timeout(Duration::from_millis(5), a.next()).await,
            Ok(Some(3))
        );
        assert_eq!(b.ch.try_recv(), Ok(3));
        assert_eq!(c.ch.try_recv(), Ok(3));
        advance(Duration::from_secs(10)).await;
        assert!(a.ch.is_empty());
        assert_eq!(prevented.get(), 1);
        assert_eq!(
            super::UPDATES_PREVENTED.with_label_values(&["busy"]).get(),
            2
        );
        assert_eq!(
            super::PUBLISHES_PREVENTED
                .with_label_values(&["quiet"])
                .get(),
            0
        );
        for handle in [a, b, c, other, other2] {
            handle.close().await;
        }
        reg.stop().await.unwrap();
        assert!(!super::REGISTRY
            .gather()
            .iter()
            .filter(|family| matches!(
                family.name(),
                "page_publishes_prevented_total" | "page_updates_prevented_total"
            ))
            .flat_map(|family| family.get_metric())
            .flat_map(|metric| metric.get_label())
            .any(|label| label.value() == "busy"));
    }

    #[tokio::test(start_paused = true)]
    async fn prevented_updates_use_the_superseded_audience() {
        let reg = Registry::new(None, super::NonZero::new(1));
        let key = "fanout";
        let a = reg.register(key).await.unwrap();
        let b = reg.register(key).await.unwrap();
        let c = reg.register(key).await.unwrap();
        let d = reg.register(key).await.unwrap();
        // The third and fourth joins targeted two and three existing clients.
        d.close().await;
        // The departure targeted all three remaining clients.
        let e = reg.register(key).await.unwrap();
        assert_eq!(
            super::PUBLISHES_PREVENTED.with_label_values(&[key]).get(),
            3
        );
        assert_eq!(
            super::UPDATES_PREVENTED.with_label_values(&[key]).get(),
            2 + 3 + 3
        );
        for handle in [a, b, c, e] {
            handle.close().await;
        }
        reg.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn empty_page_discards_pending_broadcast_and_debt() {
        let reg = Registry::new(None, super::NonZero::new(1));
        let page = "batch-reuse";
        let a = reg.register(page).await.unwrap();
        let b = reg.register(page).await.unwrap();
        b.close().await;
        a.close().await;

        let mut fresh = reg.register(page).await.unwrap();
        let second = reg.register(page).await.unwrap();
        assert_eq!(fresh.ch.try_recv(), Ok(1));
        assert_eq!(fresh.ch.try_recv(), Ok(2));
        tokio::time::advance(super::Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(fresh.ch.is_empty());
        fresh.close().await;
        second.close().await;
        reg.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_pages_send_every_change_immediately() {
        let reg = Registry::new(None, None);
        let mut a = reg.register("unbatched").await.unwrap();
        let b = reg.register("unbatched").await.unwrap();
        b.close().await;
        let c = reg.register("unbatched").await.unwrap();
        for expected in [1, 2, 1, 2] {
            assert_eq!(a.ch.try_recv(), Ok(expected));
        }
        a.close().await;
        c.close().await;
        reg.stop().await.unwrap();
    }

    #[tokio::test]
    async fn limits_pages_and_sends_overflow_clients_only_zero() {
        use tokio::sync::mpsc::error::TryRecvError;

        let reg = Registry::new(super::NonZero::new(1), super::NonZero::new(1));
        let mut tracked = reg.register("tracked").await.unwrap();
        assert_eq!(tracked.next().await, Some(1));
        let mut first = reg.register("extra").await.unwrap();
        assert_eq!(first.ch.try_recv(), Ok(0));
        let mut second = reg.register("another").await.unwrap();
        assert_eq!(second.ch.try_recv(), Ok(0));
        assert_eq!(page_active("extra"), None);
        assert_eq!(page_active("another"), None);
        assert_eq!(page_active("overflow"), Some(2.0));
        assert_eq!(first.ch.try_recv(), Err(TryRecvError::Empty));

        second.close().await;
        let same = reg.register("tracked").await.unwrap();
        assert_eq!(tracked.next().await, Some(2));
        assert_eq!(page_active("overflow"), Some(1.0));
        assert_eq!(first.ch.try_recv(), Err(TryRecvError::Empty));

        same.close().await;
        tracked.close().await;
        let mut replacement = reg.register("replacement").await.unwrap();
        assert_eq!(replacement.ch.try_recv(), Ok(1));
        assert_eq!(page_active("tracked"), None);
        assert_eq!(first.ch.try_recv(), Err(TryRecvError::Empty));
        first.close().await;
        replacement.close().await;
        reg.stop().await.unwrap();
        assert_eq!(page_active("overflow"), None);

        let reg = Registry::new(None, None);
        let mut first = reg.register("unlimited-first").await.unwrap();
        let mut second = reg.register("unlimited-second").await.unwrap();
        assert_eq!(first.ch.try_recv(), Ok(1));
        assert_eq!(second.ch.try_recv(), Ok(1));
        first.close().await;
        second.close().await;
        reg.stop().await.unwrap();
    }

    #[tokio::test]
    async fn removes_and_recreates_page_gauge() {
        let reg = Registry::new(None, None);
        let page = "gauge-lifecycle";
        let mut first = reg.register(page).await.unwrap();
        assert_eq!(first.next().await, Some(1));
        let second = reg.register(page).await.unwrap();
        assert_eq!(first.next().await, Some(2));
        assert_eq!(page_active(page), Some(2.0));

        second.close().await;
        assert_eq!(first.next().await, Some(1));
        assert_eq!(page_active(page), Some(1.0));

        first.close().await;
        // A subsequent registration ensures the queued close has been processed.
        let other = reg.register("gauge-other").await.unwrap();
        assert_eq!(page_active(page), None);

        let returning = reg.register(page).await.unwrap();
        assert_eq!(page_active(page), Some(1.0));
        returning.close().await;
        other.close().await;
        reg.stop().await.unwrap();
    }

    #[tokio::test]
    async fn it_works() {
        let reg = Registry::new(None, None);
        let mut h1 = reg.register("foo").await.unwrap();
        assert_eq!(1, h1.next().await.unwrap());
        reg.stop().await.unwrap();
    }

    #[tokio::test]
    async fn can_create_multiple_registries() {
        let reg1 = Registry::new(None, None);
        let reg2 = Registry::new(None, None);

        reg1.stop().await.unwrap();
        reg2.stop().await.unwrap();
    }
}
