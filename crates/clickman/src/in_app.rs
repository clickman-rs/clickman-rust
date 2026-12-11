//! Session-authenticated message releases. Each subscription belongs to one
//! account and API origin. Dropping it cancels network and presentation waits.
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{runtime::Handle, sync::oneshot};
use url::Url;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize)]
pub struct Release {
    pub id: Uuid,
    pub data: Message,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Message {
    pub text: String,
    /// Rich body rendered with scripts and external requests disabled.
    pub html: Option<String>,
    #[serde(default)]
    pub presentation: Presentation,
    pub title: Option<String>,
    pub button: Option<Button>,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Presentation {
    Modal,
    /// Older releases and unrecognized future presentations use a notification.
    #[default]
    #[serde(other)]
    Notification,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Button {
    pub label: String,
    pub action: String,
}

#[derive(Clone)]
struct Receipts {
    path: PathBuf,
    scope: String,
}
impl Receipts {
    fn open(&self) -> rusqlite::Result<Connection> {
        let db = Connection::open(&self.path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        Ok(db)
    }
    fn pending(&self) -> rusqlite::Result<Vec<String>> {
        let db = self.open()?;
        db.prepare("SELECT id FROM shown WHERE scope=? ORDER BY id LIMIT 64")?
            .query_map([&self.scope], |row| row.get(0))?
            .collect()
    }
    fn contains(&self, id: Uuid) -> rusqlite::Result<bool> {
        Ok(self
            .open()?
            .query_row(
                "SELECT 1 FROM shown WHERE scope=? AND id=?",
                params![self.scope, id.to_string()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }
}

/// The host calls shown() only after presenting this release in the current
/// account's window. Dropping the receipt leaves the release on the server.
pub struct Delivery {
    pub release: Release,
    receipts: Receipts,
    done: oneshot::Sender<()>,
}
impl Delivery {
    pub fn shown(self) -> rusqlite::Result<()> {
        self.receipts.open()?.execute(
            "INSERT OR IGNORE INTO shown(scope,id) VALUES(?,?)",
            params![self.receipts.scope, self.release.id.to_string()],
        )?;
        let _ = self.done.send(());
        Ok(())
    }
}

pub struct Subscription(tokio::task::JoinHandle<()>);
impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("in-app requires an HTTPS origin (or HTTP loopback), account and session")]
    Session,
    #[error(transparent)]
    Store(#[from] rusqlite::Error),
    #[error("in-app client unavailable")]
    Client,
}
impl Subscription {
    /// `endpoint` is the full releases URL. Tokens stay in memory. Receipt
    /// storage must be in the host's private profile and survive app restarts.
    /// Use the immutable account ID as `account` so a reused email has a separate receipt history.
    pub fn start(
        runtime: &Handle,
        endpoint: Url,
        account: &str,
        token: String,
        path: &Path,
        present: impl Fn(Delivery) -> bool + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let loopback = matches!(endpoint.host(),Some(url::Host::Ipv4(a)) if a.is_loopback())
            || matches!(endpoint.host(),Some(url::Host::Ipv6(a)) if a.is_loopback())
            || endpoint.host_str() == Some("localhost");
        if (endpoint.scheme() != "https" && !(endpoint.scheme() == "http" && loopback))
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || account.is_empty()
            || token.is_empty()
        {
            return Err(Error::Session);
        }
        let receipts = Receipts {
            path: path.into(),
            scope: format!("{endpoint}\n{account}"),
        };
        receipts.open()?.execute_batch("CREATE TABLE IF NOT EXISTS shown(scope TEXT NOT NULL,id TEXT NOT NULL,PRIMARY KEY(scope,id))")?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| Error::Client)?;
        let session = Reader {
            client,
            endpoint,
            token,
            receipts,
            present: Arc::new(present),
        };
        Ok(Self(runtime.spawn(async move { session.run().await })))
    }
}
struct Reader {
    client: reqwest::Client,
    endpoint: Url,
    token: String,
    receipts: Receipts,
    present: Arc<dyn Fn(Delivery) -> bool + Send + Sync>,
}
impl Reader {
    async fn acknowledge(&self, id: &str) -> Result<(), Progress> {
        let url = format!(
            "{}/{id}/shown",
            self.endpoint.as_str().trim_end_matches('/')
        );
        let Ok(response) = self
            .client
            .post(url)
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        else {
            return Err(Progress::Disconnected);
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(Progress::Expired);
        }
        if response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND {
            return self
                .receipts
                .open()
                .and_then(|db| {
                    db.execute(
                        "DELETE FROM shown WHERE scope=? AND id=?",
                        params![self.receipts.scope, id],
                    )
                })
                .map(|_| ())
                .map_err(|_| Progress::Disconnected);
        }
        Err(Progress::Disconnected)
    }
    async fn run(self) {
        let mut delay = 1;
        loop {
            match self.read().await {
                Progress::Expired => return,
                Progress::Healthy => delay = 1,
                Progress::Disconnected => {}
            }
            tokio::time::sleep(Duration::from_millis(delay * 1000 + fastrand::u64(0..500))).await;
            delay = (delay * 2).min(30);
        }
    }
    async fn read(&self) -> Progress {
        loop {
            let Ok(pending) = self.receipts.pending() else {
                return Progress::Disconnected;
            };
            let count = pending.len();
            for id in pending {
                if let Err(progress) = self.acknowledge(&id).await {
                    return progress;
                }
            }
            if count < 64 {
                break;
            }
        }
        let request = self
            .client
            .get(self.endpoint.clone())
            .bearer_auth(&self.token)
            .header("accept", "text/event-stream")
            .send();
        let Ok(Ok(response)) = tokio::time::timeout(Duration::from_secs(12), request).await else {
            return Progress::Disconnected;
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Progress::Expired;
        }
        if !response.status().is_success() {
            return Progress::Disconnected;
        }
        let mut stream = response.bytes_stream().eventsource();
        let connected_at = tokio::time::Instant::now();
        let mut displayed = false;
        let mut confirmed = std::collections::BTreeSet::new();
        while let Ok(Some(Ok(event))) =
            tokio::time::timeout(Duration::from_secs(85), stream.next()).await
        {
            // The server rotates an idle stream to revalidate the session.
            if event.event == "reconnect" {
                return Progress::Healthy;
            }
            if event.event != "release" {
                continue;
            }
            let Ok(release) = serde_json::from_str::<Release>(&event.data) else {
                break;
            };
            let id = release.id;
            if confirmed.contains(&id) {
                continue;
            }
            match self.receipts.contains(id) {
                Ok(false) => {
                    let (done, wait) = oneshot::channel();
                    if !(self.present)(Delivery {
                        release,
                        receipts: self.receipts.clone(),
                        done,
                    }) {
                        return Progress::Expired;
                    }
                    if wait.await.is_err() {
                        break;
                    }
                }
                Ok(true) => (),
                Err(_) => break,
            }
            if let Err(progress) = self.acknowledge(&id.to_string()).await {
                return progress;
            }
            confirmed.insert(id);
            displayed = true;
            if confirmed.len() >= 256 {
                break;
            }
        }
        // Older servers rotate after a minute without a reconnect event.
        if displayed || connected_at.elapsed() >= Duration::from_secs(45) {
            Progress::Healthy
        } else {
            Progress::Disconnected
        }
    }
}
enum Progress {
    Disconnected,
    Healthy,
    Expired,
}

#[cfg(test)]
mod presentation_tests {
    use super::*;
    #[test]
    fn legacy_and_unknown_presentations_are_notifications() {
        for raw in [
            r#"{"text":"old"}"#,
            r#"{"text":"new","presentation":"future"}"#,
        ] {
            let message: Message = serde_json::from_str(raw).unwrap();
            assert_eq!(message.presentation, Presentation::Notification);
            assert!(message.html.is_none());
        }
        let modal: Message =
            serde_json::from_str(r#"{"text":"plain","presentation":"modal","html":"<b>Rich</b>"}"#)
                .unwrap();
        assert_eq!(modal.presentation, Presentation::Modal);
        assert_eq!(modal.html.as_deref(), Some("<b>Rich</b>"));
    }
}
