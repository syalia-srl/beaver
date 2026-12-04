//! Minimal user of the optional `remote` feature.
//!
//! ```text
//! BEAVER_URL=http://127.0.0.1:8000 BEAVER_API_KEY=change-me \
//!   cargo run --example remote_client --features remote
//! ```

use beaver_db::{Client, Error};
use serde_json::json;
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("BEAVER_URL").unwrap_or_else(|_| "http://127.0.0.1:8000".to_owned());
    let client = match std::env::var("BEAVER_API_KEY") {
        Ok(key) => Client::with_api_key(url, key)?,
        Err(_) => Client::new(url)?,
    };

    let settings = client.dict("settings");
    settings.set("theme", json!("dark"), None).await?;
    assert_eq!(settings.get("theme").await?, json!("dark"));

    match settings.get("missing").await {
        Ok(value) => println!("server value: {value}"),
        Err(Error::Remote {
            status,
            error,
            message,
            ..
        }) => eprintln!("server refused the read: {status} {error}: {message}"),
        Err(Error::LocalOnly(message)) => eprintln!("local-only: {message}"),
        Err(error) => return Err(error.into()),
    }

    // Dropping this future cancels the request; the client and its pool stay
    // usable for the next call.
    let queue = client.queue("jobs")?;
    let mut pending = Box::pin(queue.get(true, Some(Duration::from_secs(30))));
    tokio::select! {
        item = &mut pending => { item?; }
        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    drop(pending);
    let _ = settings.count().await?;
    Ok(())
}
