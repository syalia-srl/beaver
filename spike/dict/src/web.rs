use super::*;
use sqlite_wasm_vfs::sahpool::{OpfsSAHPoolCfg, install};
use wasm_bindgen::prelude::*;
fn error(e: Error) -> JsError {
    JsError::new(&e.to_string())
}

#[wasm_bindgen]
pub struct Db(Database);
#[wasm_bindgen]
pub async fn open_db(path: String) -> std::result::Result<Db, JsError> {
    install::<sqlite_wasm_rs::WasmOsCallback>(&OpfsSAHPoolCfg::default(), true)
        .await
        .map_err(|e| JsError::new(&e.to_string()))?;
    Ok(Db(Database::open(path).await.map_err(error)?))
}
#[wasm_bindgen]
impl Db {
    pub async fn session(&self, write: Option<bool>) -> std::result::Result<Tx, JsError> {
        Ok(Tx(self.0.session(write).await.map_err(error)?))
    }
}
#[wasm_bindgen]
pub struct Tx(Session);
#[wasm_bindgen]
impl Tx {
    pub async fn call(
        &self,
        op: String,
        name: String,
        key: String,
        value: String,
        ttl: Option<f64>,
    ) -> std::result::Result<String, JsError> {
        Ok(self
            .0
            .call(op, name, key, serde_json::from_str(&value)?, ttl)
            .await
            .map_err(error)?
            .to_string())
    }
    pub async fn finish(&self, commit: bool) -> std::result::Result<(), JsError> {
        self.0.finish(commit).await.map_err(error)
    }
}
