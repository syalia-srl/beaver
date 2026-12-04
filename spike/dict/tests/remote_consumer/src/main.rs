use beaver_db::Client;
use serde_json::json;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args().nth(1).expect("server URL");
    let client = Client::new(url)?;
    let dict = client.dict("remote-consumer");
    dict.set("value", json!(42), None).await?;
    assert_eq!(dict.get("value").await?, json!(42));

    let blobs = client.blob("bytes")?;
    let payload: Vec<u8> = (0..=255).collect();
    blobs.set("sample", &payload).await?;
    assert_eq!(blobs.get("sample").await?, payload);
    Ok(())
}
