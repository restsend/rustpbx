use serde::Serialize;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tracing::{info, warn};

#[derive(Clone, Debug)]
pub struct AmiPeer {
    pub addr: String,
    pub ami_port: u16,
    pub ami_path: String,
    pub sip_addr: String,
}

impl AmiPeer {
    pub fn ami_url(&self, event_type: &str) -> String {
        format!(
            "http://{}:{}{}/cluster/event/{}",
            self.addr, self.ami_port, self.ami_path, event_type
        )
    }
    pub fn sip_socket_addr(&self) -> String {
        format!("{}:{}", self.addr, self.sip_addr)
    }
}

impl fmt::Display for AmiPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.addr, self.ami_port)
    }
}

#[derive(Clone)]
pub struct ClusterSync {
    client: reqwest::Client,
    peers: Vec<AmiPeer>,
    budgets: Vec<Arc<tokio::sync::Semaphore>>,
}

impl ClusterSync {
    pub fn new(client: reqwest::Client, peers: Vec<AmiPeer>) -> Self {
        // Shared across broadcasts and clones. A slow peer must not consume
        // the connection budget of healthy peers.
        let budgets = peers
            .iter()
            .map(|_| Arc::new(tokio::sync::Semaphore::new(16)))
            .collect();
        Self {
            client,
            peers,
            budgets,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    pub fn peers(&self) -> &[AmiPeer] {
        &self.peers
    }

    /// Parallel fire-and-forget HTTP POST to all peers.
    /// `subject` identifies who/what the event is about (AOR, agent id, …).
    pub fn broadcast<T: Serialize + Send + 'static>(
        &self,
        event_type: &str,
        subject: &str,
        body: &T,
    ) {
        if self.peers.is_empty() {
            return;
        }
        let client = self.client.clone();
        let peers = self.peers.clone();
        let budgets = self.budgets.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let et = event_type.to_string();
        let who = subject.to_string();
        let payload = match serde_json::to_value(body) {
            Ok(v) => v,
            Err(e) => {
                warn!("cluster_sync: serialize failed for {}: {}", et, e);
                return;
            }
        };
        let peer_count = peers.len();
        let peer_list = peers
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        tokio::spawn(async move {
            let start = std::time::Instant::now();
            let mut set = JoinSet::new();
            for (p, budget) in peers.into_iter().zip(budgets) {
                let url = p.ami_url(&et);
                let c = client.clone();
                let b = payload.clone();
                let etag = et.clone();
                let subj = who.clone();
                set.spawn(async move {
                    let Ok(Ok(_permit)) = tokio::time::timeout_at(deadline, budget.acquire()).await else {
                        warn!(timeout = true, "cluster_sync: {} {} -> {} peer budget exhausted", etag, subj, p);
                        return false;
                    };
                    match c
                        .post(&url)
                        .json(&b)
                        .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
                        .send()
                        .await
                    {
                        Ok(response) if response.status().is_success() => true,
                        Ok(response) => {
                            warn!(
                                "cluster_sync: {} {} -> {} failed: HTTP {}",
                                etag,
                                subj,
                                p,
                                response.status()
                            );
                            false
                        }
                        Err(e) => {
                            warn!(
                                timeout = e.is_timeout(),
                                "cluster_sync: {} {} -> {} failed: {}", etag, subj, p, e
                            );
                            false
                        }
                    }
                });
            }
            let mut http_succeeded = 0;
            while let Some(result) = set.join_next().await {
                match result {
                    Ok(true) => http_succeeded += 1,
                    Ok(false) => {}
                    Err(error) => warn!(%error, "cluster_sync: {} {} task failed", et, who),
                }
            }
            info!(
                succeeded = http_succeeded,
                failed = peer_count - http_succeeded,
                ack = "http",
                "cluster_sync: {} {} broadcast to {} peers [{}] in {:?}",
                et,
                who,
                peer_count,
                peer_list,
                start.elapsed()
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn broadcast_burst_bounds_peer_concurrency_without_losing_events() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let measured = peak.clone();
        let app = axum::Router::new().fallback(move || {
            let (active, peak, tx) = (active.clone(), measured.clone(), tx.clone());
            async move {
                peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(());
                axum::http::StatusCode::OK
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let peer = AmiPeer {
            addr: "127.0.0.1".into(),
            ami_port: port,
            ami_path: String::new(),
            sip_addr: "5060".into(),
        };
        let sync = ClusterSync::new(reqwest::Client::new(), vec![peer]);
        for n in 0..32 {
            sync.clone().broadcast("presence", "peer", &n);
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            for _ in 0..32 {
                rx.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
        server.abort();
        assert!(peak.load(Ordering::SeqCst) <= 16);
    }
}
