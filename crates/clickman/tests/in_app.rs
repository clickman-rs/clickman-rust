use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use clickman::in_app::Subscription;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc},
    time::timeout,
};
use uuid::Uuid;

#[derive(Clone)]
struct Inbox {
    id: Uuid,
    lost: Arc<Notify>,
    recovered: Arc<Notify>,
    accepted: Arc<AtomicBool>,
}
async fn releases(
    State(s): State<Inbox>,
    h: HeaderMap,
) -> (StatusCode, [(&'static str, &'static str); 1], String) {
    let auth = h.get("authorization").and_then(|v| v.to_str().ok());
    let status = if matches!(auth, Some("Bearer alice" | "Bearer bob")) {
        StatusCode::OK
    } else {
        StatusCode::UNAUTHORIZED
    };
    let payload = serde_json::json!({"id":s.id,"data":{"text":"receipt"}});
    let body = if auth == Some("Bearer alice") && !s.accepted.load(Ordering::Acquire) {
        format!("event: release\ndata: {payload}\n\n")
    } else {
        String::new()
    };
    (status, [("content-type", "text/event-stream")], body)
}
async fn ack(State(s): State<Inbox>, Path(id): Path<Uuid>, h: HeaderMap) -> StatusCode {
    assert_eq!(id, s.id);
    assert_eq!(h["authorization"], "Bearer alice");
    if !s.accepted.swap(true, Ordering::AcqRel) {
        s.lost.notify_one();
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        s.recovered.notify_one();
        StatusCode::NO_CONTENT
    }
}
#[tokio::test]
async fn a_lost_shown_receipt_survives_restart_and_account_switch_without_presenting_again() {
    let s = Inbox {
        id: Uuid::new_v4(),
        lost: Default::default(),
        recovered: Default::default(),
        accepted: Default::default(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url::Url::parse(&format!(
        "http://{}/releases",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let router = Router::new()
        .route("/releases", get(releases))
        .route("/releases/{id}/shown", post(ack))
        .with_state(s.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shown.db");
    let (tx, mut rx) = mpsc::unbounded_channel();
    let subscribe = |account: &str| {
        let tx = tx.clone();
        Subscription::start(
            &tokio::runtime::Handle::current(),
            url.clone(),
            account,
            account.into(),
            &path,
            move |delivery| tx.send(delivery).is_ok(),
        )
        .unwrap()
    };
    let alice = subscribe("alice");
    let d = timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.release.id, s.id);
    d.shown().unwrap();
    timeout(Duration::from_secs(2), s.lost.notified())
        .await
        .unwrap();
    drop(alice);
    let bob = subscribe("bob");
    assert!(
        timeout(Duration::from_millis(150), rx.recv())
            .await
            .is_err()
    );
    drop(bob);
    let _alice = subscribe("alice");
    timeout(Duration::from_secs(3), s.recovered.notified())
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn scheduled_rotations_reset_backoff_after_failed_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/releases", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let (requests, mut times) = mpsc::unbounded_channel();
    let attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let router = Router::new().route(
        "/releases",
        get(move || {
            let n = attempt.fetch_add(1, Ordering::Relaxed);
            requests.send(tokio::time::Instant::now()).unwrap();
            async move {
                let (status, body) = match n {
                    0 => (StatusCode::SERVICE_UNAVAILABLE, ""),
                    1 => (StatusCode::OK, ""),
                    _ => (StatusCode::OK, "event: reconnect\ndata: {}\n\n"),
                };
                (status, [("content-type", "text/event-stream")], body)
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let _sub = Subscription::start(
        &tokio::runtime::Handle::current(),
        endpoint,
        "test",
        "session".into(),
        &dir.path().join("shown.db"),
        |_| panic!("a rotation is not a release"),
    )
    .unwrap();
    let mut previous = timeout(Duration::from_secs(3), times.recv())
        .await
        .unwrap()
        .unwrap();
    for expected in [1, 2, 1, 1] {
        let next = timeout(Duration::from_millis(expected * 1000 + 950), times.recv())
            .await
            .expect("the client should reconnect within the scheduled delay")
            .unwrap();
        assert!(next.duration_since(previous) >= Duration::from_secs(expected));
        previous = next;
    }
    server.abort();
}
