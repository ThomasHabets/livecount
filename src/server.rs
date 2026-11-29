use std::io;
use std::net::SocketAddr;

use futures_util::{Stream, StreamExt};
use hyper::service::{service_fn, Service};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use log::warn;
use tokio::net::TcpListener;
use warp::{Filter, Reply};

use crate::handoff::{PrefixedIo, PrefixedTcpStream};

#[derive(Clone, Copy)]
pub struct PeerAddr(pub SocketAddr);

pub fn tcp_incoming(listener: TcpListener) -> impl Stream<Item = io::Result<PrefixedTcpStream>> {
    futures_util::stream::unfold(listener, |listener| async move {
        let connection = listener
            .accept()
            .await
            .map(|(stream, _)| PrefixedIo::new(stream, Vec::new()));
        Some((connection, listener))
    })
}

/// Serve Warp routes on TCP connections, including sockets handed off by sni-router.
pub async fn run<F>(filter: F, incoming: impl Stream<Item = io::Result<PrefixedTcpStream>>)
where
    F: Filter<Error = warp::Rejection> + Clone + Send + Sync + 'static,
    F::Extract: Reply,
{
    futures_util::pin_mut!(incoming);
    while let Some(connection) = incoming.next().await {
        let stream = match connection {
            Ok(stream) => stream,
            Err(err) => {
                warn!("failed to accept connection: {err}");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        let remote = stream.peer_addr().ok();
        let service = TowerToHyperService::new(warp::service(filter.clone()));
        tokio::spawn(async move {
            let service = service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
                if let Some(remote) = remote {
                    request.extensions_mut().insert(PeerAddr(remote));
                }
                service.call(request)
            });
            if let Err(err) = Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .await
            {
                warn!("HTTP connection failed: {err}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn serves_tcp_with_peer_address() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let route = warp::ext::get::<PeerAddr>().map(|peer: PeerAddr| peer.0.to_string());
        let task = tokio::spawn(run(route, tcp_incoming(listener)));
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
            let peer = client.local_addr().unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
            assert!(response.ends_with(&peer.to_string()), "{response}");
        })
        .await;
        task.abort();
        result.expect("TCP HTTP request timed out");
    }
}
