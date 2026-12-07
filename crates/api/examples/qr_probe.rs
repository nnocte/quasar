use quasar_api::client::BoosteroidClient;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let client = BoosteroidClient::new();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let tx2 = tx.clone();
    let flag = cancel_flag.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        flag.store(true, Ordering::Relaxed);
        let _ = tx2.send(true);
    });
    let result = client.qr_login(|url| println!("VALIDATION_URL {url}"), rx).await;
    match result {
        Ok(session) => println!("LOGIN_OK user={:?}", session.user.as_ref().and_then(|u| u.email.clone())),
        Err(e) => println!("LOGIN_CANCELLED_OR_TIMEOUT {e}"),
    }
}
