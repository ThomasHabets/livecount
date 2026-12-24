use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use log::{debug, error, info, trace, warn};
use tokio::time::Duration;
use warp::http::header::HeaderMap;
use warp::http::StatusCode;
use warp::reply::Response;
use warp::ws::{Message, WebSocket};
use warp::Filter;
use warp::Reply;

use crate::registry::Registry;
use crate::registry::{PING_LATENCY, TIMEOUTS, UPDATES_SENT, WS_RX_TYPE};

static THE_PAST: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

mod static_assert {
    /// This asserts that ping life is at least `MIN_PING_SECS` seconds before end of
    /// websocket life.
    const _MUST_WORK: u64 = super::MAX_WS_LIFE_PING_SECS - super::_MIN_PING_SECS;
}

const _MIN_PING_SECS: u64 = 10;

/// Max lifetime of an idle websocket.
const MAX_WS_LIFE_SECS: u64 = 600; // 10 minutes.
const MAX_WS_LIFE: Duration = Duration::from_secs(MAX_WS_LIFE_SECS);

/// Websocket lifetime after which a ping is sent.
const MAX_WS_LIFE_PING_SECS: u64 = MAX_WS_LIFE_SECS - 60;
const MAX_WS_LIFE_PING: Duration = Duration::from_secs(MAX_WS_LIFE_PING_SECS);

/// Timeout for sending websocket message.
const MAX_WS_SEND_TIME: Duration = Duration::from_secs(5);

#[derive(Debug)]
enum WsRequestError {
    MissingLocation,
    InvalidLocation(url::ParseError),
    MissingOrigin,
    InvalidOrigin(url::ParseError),
    OriginMismatch { origin: String, url: String },
}

impl WsRequestError {
    fn status(&self) -> StatusCode {
        match self {
            Self::MissingLocation | Self::InvalidLocation(_) => StatusCode::BAD_REQUEST,
            Self::MissingOrigin | Self::InvalidOrigin(_) | Self::OriginMismatch { .. } => {
                StatusCode::FORBIDDEN
            }
        }
    }

    fn client_message(&self) -> &'static str {
        match self {
            Self::MissingLocation => "missing livecount page URL",
            Self::InvalidLocation(_) => "invalid livecount page URL",
            Self::MissingOrigin => "missing websocket origin",
            Self::InvalidOrigin(_) => "invalid websocket origin",
            Self::OriginMismatch { .. } => "websocket origin does not match page URL",
        }
    }
}

impl std::fmt::Display for WsRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingLocation => write!(f, "missing l query parameter"),
            Self::InvalidLocation(err) => write!(f, "invalid l query parameter: {err}"),
            Self::MissingOrigin => write!(f, "missing Origin header"),
            Self::InvalidOrigin(err) => write!(f, "invalid Origin header: {err}"),
            Self::OriginMismatch { origin, url } => {
                write!(f, "Origin {origin:?} does not match page URL {url:?}")
            }
        }
    }
}

fn websocket_error_response(err: &WsRequestError) -> Response {
    warp::reply::with_status(err.client_message(), err.status()).into_response()
}

fn livecount_url_from_query(
    querymap: &HashMap<String, String>,
) -> Result<url::Url, WsRequestError> {
    let location = querymap.get("l").ok_or(WsRequestError::MissingLocation)?;
    let mut url = url::Url::parse(location).map_err(WsRequestError::InvalidLocation)?;
    url.set_query(None);
    Ok(url)
}

fn validate_origin(url: &url::Url, origin: Option<&str>) -> Result<(), WsRequestError> {
    let origin = origin.ok_or(WsRequestError::MissingOrigin)?;
    let origin_url = url::Url::parse(origin).map_err(WsRequestError::InvalidOrigin)?;

    if url.scheme() == origin_url.scheme()
        && url.host_str() == origin_url.host_str()
        && url.port_or_known_default() == origin_url.port_or_known_default()
    {
        return Ok(());
    }

    Err(WsRequestError::OriginMismatch {
        origin: origin.to_owned(),
        url: url.as_str().to_owned(),
    })
}

pub fn livecount(
    reg: Arc<Registry>,
) -> impl Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    debug!("livecount()");
    livecount_index()
        .or(livecount_ws(reg))
        .with(warp::cors().allow_any_origin())
}

/// Send a message on a websocket, with a timeout.
///
/// On error, return a one-word string suitable for putting in the prometheus
/// metric.
async fn websocket_send(
    tx: &mut SplitSink<WebSocket, Message>,
    msg: Message,
) -> std::result::Result<(), String> {
    let timeout = tokio::time::sleep(MAX_WS_SEND_TIME);
    tokio::pin!(timeout);
    tokio::select! {
        _ = timeout => {
            Err("timeout".to_string())
        },
        r = tx.send(msg) => {
            match r {
                Ok(_) => Ok(()),
                Err(e) => {
                    info!("Failed to send websocket message: {e}");
                    Err(e.to_string())
                }
            }
        }
    }
}

async fn livecount_ws_map_upgrade(
    websocket: WebSocket,
    remote: String,
    url: &url::Url,
    reg: Arc<Registry>,
) {
    debug!("livecount_ws_map_upgrade()");
    debug!("WS upgrade on {url} by {remote}");

    // Split the websocket so that we can give it to separate futures.
    let (mut tx, mut rx) = websocket.split();

    // See https://biriukov.dev/docs/async-rust-tokio-io/3-tokio-io-patterns/ pattern.
    let mut handle = reg.register(url.as_str()).await.unwrap();

    // Sleep until connection times out. Gets reset on every incoming activity.
    let new_sleep: Arc<tokio::sync::Mutex<Option<tokio::time::Instant>>> = Default::default();
    let new_sleep_renew = || async {
        (*new_sleep.lock().await) = Some(tokio::time::Instant::now() + MAX_WS_LIFE);
    };
    new_sleep_renew().await;

    // Sleep until it's time to send a ping. Also gets reset on activity.
    let new_sleep_ping: Arc<tokio::sync::Mutex<Option<tokio::time::Instant>>> = Default::default();
    let new_sleep_ping_renew = || async {
        (*new_sleep_ping.lock().await) = Some(tokio::time::Instant::now() + MAX_WS_LIFE_PING);
    };
    new_sleep_ping_renew().await;

    // TODO: why 10? Once it's more in flight, we terminate the connection.
    let (to_client_tx, mut to_client_rx) = tokio::sync::mpsc::channel(10);

    // Async that gets updates from the registry.
    let from_registry = async {
        while let Some(msg) = handle.next().await {
            // If client has become unresponsive, we'll close the connection
            // after 10 in flight messages.
            //
            // We don't want to block here since it can deadlock the register,
            // as we're then no longer reading from the handle in the loop.
            if let Err(e) = to_client_tx.try_send(Message::text(format!("{msg}"))) {
                error!("Failed to send to client-sender: {e:?}");
                return Err("failed to send to client-sender".to_owned());
            }
        }
        debug!("Registry closing");
        Ok(())
    };

    // Async that actually sends on websocket.
    let to_client = async {
        while let Some(msg) = to_client_rx.recv().await {
            match websocket_send(&mut tx, msg).await {
                Err(e) => {
                    warn!("Error sending on websocket: {e}");
                    UPDATES_SENT.with_label_values(&["data", &e]).inc();
                    return Err("sending on websocket".to_owned());
                }
                Ok(_) => {
                    UPDATES_SENT.with_label_values(&["data", "ok"]).inc();
                }
            }
        }
        debug!("Nothing left to send to client");
        Ok(())
    };

    // Async that reads from client.
    let from_client = async {
        loop {
            let wsmsg = rx.next().await;
            let now = (std::time::Instant::now() - *THE_PAST).as_nanos();
            match wsmsg {
                None => {
                    debug!("Got None message, disconnecting");
                    WS_RX_TYPE.with_label_values(&["none"]).inc();
                    return Err::<(), _>("got None message".to_owned());
                }
                Some(Ok(ref m)) => {
                    debug!("Got a message: {m:?}");
                    new_sleep_ping_renew().await;
                    if m.is_close() {
                        debug!("WS Disconnection: {:?}", wsmsg);
                        WS_RX_TYPE.with_label_values(&["away"]).inc();
                        return Err("WS disconnection".to_owned());
                    } else if m.is_ping() {
                        WS_RX_TYPE.with_label_values(&["ping"]).inc();
                        new_sleep_renew().await;
                    } else if m.is_text() {
                        WS_RX_TYPE.with_label_values(&["text"]).inc();
                        new_sleep_renew().await;
                    } else if m.is_binary() {
                        WS_RX_TYPE.with_label_values(&["binary"]).inc();
                        new_sleep_renew().await;
                    } else if m.is_pong() {
                        WS_RX_TYPE.with_label_values(&["pong"]).inc();
                        let txt = String::from_utf8_lossy(m.as_bytes());
                        let stxt: Vec<_> = txt.split(' ').collect();
                        if stxt.len() != 2 || stxt[0] != "livecount" {
                            error!("Got pong with bad data: {txt}");
                        } else {
                            match stxt[1].parse::<u128>() {
                                Ok(nanos) if now >= nanos => {
                                    let rtt = std::time::Duration::from_nanos(
                                        (now - nanos).try_into().unwrap_or(0),
                                    );
                                    let rtt_ms = rtt.as_nanos() as f64 / 1_000_000f64;
                                    PING_LATENCY.observe(rtt_ms);
                                    trace!("Ping RTT {rtt:?}");
                                }
                                Ok(nanos) => {
                                    error!("Ping time underflow: {now} < {nanos}");
                                }
                                Err(_e) => error!("Got pong with bad data: {txt}"),
                            }
                        }
                        new_sleep_renew().await;
                    } else {
                        WS_RX_TYPE.with_label_values(&["unknown"]).inc();
                        error!("Unknown message type: {wsmsg:?}");
                    }
                }
                Some(Err(e)) => {
                    WS_RX_TYPE.with_label_values(&[format!("{e}")]).inc();
                    error!("Error receiving message? {e}");
                    return Err("error receiving message".to_owned());
                }
            };
        }
    };

    // Async that triggers a total timeout since last activity.
    // Any async returning Err will terminate all of them.
    let f_timeout = async {
        // Sleep as long as deadline keeps being updated.
        loop {
            let deadline = {
                let mut s = new_sleep.lock().await;
                match s.take() {
                    None => break,
                    Some(news) => news,
                }
            };
            tokio::time::sleep_until(deadline).await;
        }
        debug!("Max websocket time exceeded");
        TIMEOUTS.with_label_values(&["final"]).inc();
        Err::<(), _>("timeout".to_owned())
    };

    // Async that triggers sending a ping.
    let f_timeout_ping = async {
        loop {
            // Sleep as long as the deadline keeps getting updated.
            loop {
                let deadline = {
                    let mut s = new_sleep_ping.lock().await;
                    match s.take() {
                        None => break,
                        Some(news) => news,
                    }
                };
                tokio::time::sleep_until(deadline).await;
            }

            // Send a ping.
            debug!("Max websocket ping time exceeded. Sending ping.");
            TIMEOUTS.with_label_values(&["ping"]).inc();
            let nanos = (std::time::Instant::now() - *THE_PAST).as_nanos();
            match to_client_tx
                .send(Message::ping(format!("livecount {nanos}")))
                .await
            {
                Err(e) => {
                    warn!("Error sending ping on websocket: {e}");
                    UPDATES_SENT
                        .with_label_values(&["ping", &format!("{e:?}")])
                        .inc();
                    return Err::<(), _>("error sending on websocket".to_owned());
                }
                Ok(_) => {
                    UPDATES_SENT.with_label_values(&["ping", "ok"]).inc();
                }
            }

            // We may not need another ping; if the first one is not replied to, why would a second
            // one? But we don't want to busyloop nor exit the async.
            new_sleep_ping_renew().await;
        }
    };

    // Run all asyncs. If any of them return error, terminate them all.
    if let Err(e) = tokio::try_join!(
        from_registry,
        to_client,
        from_client,
        f_timeout,
        f_timeout_ping
    ) {
        debug!("WS asyncs ended with: {e:?}");
    }

    debug!("WS Terminating");
    handle.close().await;
}

fn livecount_ws_map(
    ws: warp::ws::Ws,
    remote: Option<std::net::SocketAddr>,
    origin: Option<String>,
    _heads: HeaderMap,
    querymap: HashMap<String, String>,
    inreg: Arc<Registry>,
) -> Response {
    debug!("livecount_ws_map()");
    let reg = inreg.clone();
    // TODO: smarter x-forwarded-for parsing.
    let remote = match remote {
        Some(ra) => format!("{:?}", ra),
        None => "unknown".to_string(),
    };

    let url = match livecount_url_from_query(&querymap) {
        Ok(url) => url,
        Err(err) => {
            warn!("Rejecting websocket request: {err}");
            return websocket_error_response(&err);
        }
    };

    if let Err(err) = validate_origin(&url, origin.as_deref()) {
        warn!("Rejecting websocket request: {err}");
        return websocket_error_response(&err);
    }

    // The URL comes from the handshake. Only control frames need payloads.
    ws.max_message_size(0)
        .max_frame_size(125)
        .on_upgrade(move |websocket| async move {
            livecount_ws_map_upgrade(websocket, remote, &url, reg).await;
        })
        .into_response()
}

fn livecount_ws(
    inreg: Arc<Registry>,
) -> impl Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone {
    debug!("livecount_ws()");
    warp::path!("livecount" / "ws")
        .and(warp::ws())
        .and(warp::ext::optional::<crate::server::PeerAddr>())
        .and(warp::header::optional::<String>("origin"))
        .and(warp::filters::header::headers_cloned())
        .and(warp::query::<HashMap<String, String>>())
        .map(
            move |ws: warp::ws::Ws,
                  remote: Option<crate::server::PeerAddr>,
                  origin: Option<String>,
                  heads,
                  querymap: HashMap<String, String>| {
                livecount_ws_map(
                    ws,
                    remote.map(|addr| addr.0),
                    origin,
                    heads,
                    querymap,
                    inreg.clone(),
                )
            },
        )
}

fn livecount_index() -> impl Filter<Extract = (impl warp::Reply,), Error = warp::Rejection> + Clone
{
    debug!("livecount_index()");
    warp::path!("livecount" / "health")
        .and(warp::get())
        .map(|| {
            warp::reply::html(
                r#"
<html>
<head>
</head>
<body>
Live counter: <span id="counter"></span>
</body>
<script>
var socket;
function reconnect() {
  let loc = window.location;
  let scheme = "wss";
  if (loc.protocol == "http:") {
    scheme = "ws";
  }
  let path = `${scheme}://${loc.host}/livecount/ws?l=${loc}`;
  socket = new WebSocket(path);
  socket.addEventListener('open', (event) => {
    console.log('ws opened');
  });
  socket.addEventListener('close', (event) => {
      console.log('ws closed');
      reconnect();
  });
  socket.addEventListener('message', (event) => {
    console.log('Message from server ', event.data);
    document.getElementById("counter").innerHTML = event.data;
  });
}
reconnect();
//setInterval(() => {  socket.ping();}, 10000);
</script>
</html>
"#,
            )
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{livecount_url_from_query, validate_origin, WsRequestError};

    #[tokio::test]
    async fn websocket_accepts_control_frames_but_rejects_data_payloads() {
        use tokio::time::{timeout, Duration};
        use warp::ws::Message;

        let registry = std::sync::Arc::new(super::Registry::new(None, None));
        for payload in [Message::text("x"), Message::binary(vec![1])] {
            let mut client = warp::test::ws()
                .path("/livecount/ws?l=https://example.org/limits")
                .header("origin", "https://example.org")
                .handshake(super::livecount_ws(registry.clone()))
                .await
                .unwrap();
            assert_eq!(client.recv().await.unwrap().to_str(), Ok("1"));
            client.send(Message::pong(b"livecount 0".to_vec())).await;
            client.send(Message::ping(vec![1; 125])).await;
            let pong = timeout(Duration::from_secs(2), client.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(pong.is_pong());
            assert_eq!(pong.as_bytes(), &[1; 125]);

            client.send(payload).await;
            assert!(timeout(Duration::from_secs(2), client.recv())
                .await
                .unwrap()
                .is_err());
        }
    }

    #[test]
    fn rejects_missing_or_invalid_livecount_url() {
        let querymap = HashMap::new();
        assert!(matches!(
            livecount_url_from_query(&querymap),
            Err(WsRequestError::MissingLocation)
        ));

        let querymap = HashMap::from([("l".to_string(), "not a url".to_string())]);
        assert!(matches!(
            livecount_url_from_query(&querymap),
            Err(WsRequestError::InvalidLocation(_))
        ));
    }

    #[test]
    fn strips_query_from_livecount_url() {
        let querymap = HashMap::from([(
            "l".to_string(),
            "https://example.test/page?cachebust=1".to_string(),
        )]);

        let url = livecount_url_from_query(&querymap).unwrap();
        assert_eq!(url.as_str(), "https://example.test/page");
    }

    #[test]
    fn validates_origin_against_livecount_url() {
        let url = url::Url::parse("https://example.test:443/page").unwrap();

        assert!(validate_origin(&url, Some("https://example.test")).is_ok());
        assert!(matches!(
            validate_origin(&url, None),
            Err(WsRequestError::MissingOrigin)
        ));
        assert!(matches!(
            validate_origin(&url, Some("https://evil.test")),
            Err(WsRequestError::OriginMismatch { .. })
        ));
        assert!(matches!(
            validate_origin(&url, Some("not a url")),
            Err(WsRequestError::InvalidOrigin(_))
        ));
    }
}
