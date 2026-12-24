use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use futures::{pin_mut, select};
use futures_timer::Delay;
use futures_util::FutureExt;
use log::{debug, error, trace, warn};
use prometheus::{
    Histogram, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Registry as PromReg,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::SendError;
use tokio::time::Duration;

const CHANNEL_SIZE: usize = 10_000;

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

pub struct Registry {
    ch: mpsc::Sender<Request>,
    _join: tokio::task::JoinHandle<()>,
}

impl Registry {
    pub fn new() -> Registry {
        let (tx, rx) = mpsc::channel(CHANNEL_SIZE);
        Registry {
            ch: tx.clone(),
            _join: tokio::spawn(async move { Self::main(tx.clone(), rx).await }),
        }
    }

    fn set_page_active(key: &str, count: usize) {
        match i64::try_from(count) {
            Ok(v) => PAGE_ACTIVE.with_label_values(&[key]).set(v),
            Err(e) => error!("Failed to convert {count} to i64 for page_active: {e}"),
        }
    }

    async fn publish(txm: &HashMap<u64, mpsc::Sender<u64>>, set: &HashSet<u64>, v: u64) {
        for id in set {
            if false {
                trace!("Sending to id {}", id);
            }
            let Some(e) = txm.get(id) else {
                warn!("Wanted to publish to channel ID {id}, but missing");
                continue;
            };
            if let Err(err) = e.try_send(v) {
                warn!("Failed to publish to channel ID {}: {}", id, err);
                continue;
            }
        }
        debug!("Sent to all");
    }

    async fn main(tx: mpsc::Sender<Request>, mut rx: mpsc::Receiver<Request>) {
        let mut tx_map: HashMap<u64, mpsc::Sender<u64>> = HashMap::new();
        let mut key_map: HashMap<String, HashSet<u64>> = HashMap::new();
        let mut current_id = 0;
        loop {
            match rx.recv().await {
                Some(Request::Register(key, ch)) => {
                    debug!("Registering");
                    REGISTRATIONS.inc();
                    let (ctx, crx) = mpsc::channel(CHANNEL_SIZE);

                    let entry = key_map.entry(key.to_owned()).or_default();
                    current_id += 1;
                    let id = current_id;
                    entry.insert(id);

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

                    // Confirm that all this key's subscribers are all there.
                    let removed: Vec<_> = entry
                        .extract_if(|id| tx_map.get(id).map(|s| s.is_closed()).unwrap_or(true))
                        .collect();
                    for removed in removed {
                        tx_map.remove(&removed);
                    }

                    let count = entry.len();
                    TOTAL_ACTIVE.set(i64::try_from(tx_map.len()).unwrap());
                    Self::set_page_active(&key, count);
                    Self::publish(&tx_map, entry, u64::try_from(count).unwrap()).await;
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
                    entry.remove(&handle.id);
                    let remaining = entry.len();
                    if remaining == 0 {
                        key_map.remove(&key);
                        if let Err(err) = PAGE_ACTIVE.remove_label_values(&[&key]) {
                            warn!("Failed to remove page_active for {key}: {err}");
                        }
                    } else {
                        Self::set_page_active(&key, remaining);
                        Self::publish(&tx_map, entry, u64::try_from(remaining).unwrap()).await;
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

    #[tokio::test]
    async fn removes_and_recreates_page_gauge() {
        let reg = Registry::new();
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
        let reg = Registry::new();
        let mut h1 = reg.register("foo").await.unwrap();
        assert_eq!(1, h1.next().await.unwrap());
        reg.stop().await.unwrap();
    }

    #[tokio::test]
    async fn can_create_multiple_registries() {
        let reg1 = Registry::new();
        let reg2 = Registry::new();

        reg1.stop().await.unwrap();
        reg2.stop().await.unwrap();
    }
}
