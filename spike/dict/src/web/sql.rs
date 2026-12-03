use super::*;
use js_sys::{Array, BigInt, Object, Uint8Array};

fn parameter(value: JsValue) -> Result<SqlParam> {
    if value.is_null() {
        return Ok(SqlParam::Null);
    }
    if let Some(value) = value.as_bool() {
        return Ok(SqlParam::Integer(value.into()));
    }
    if let Some(value) = value.as_f64() {
        return Ok(
            if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
                SqlParam::Integer(value as i64)
            } else {
                SqlParam::Real(value)
            },
        );
    }
    if let Some(value) = value.as_string() {
        return Ok(SqlParam::Text(value));
    }
    if value.is_bigint() {
        return i64::try_from(value)
            .map(SqlParam::Integer)
            .map_err(|_| Error::Invalid("SQL integer is outside the signed 64-bit range".into()));
    }
    if let Some(blob) = value.dyn_ref::<Uint8Array>() {
        return Ok(SqlParam::Blob(blob.to_vec()));
    }
    Err(Error::Invalid("unsupported SQL parameter".into()))
}

fn arguments(value: JsValue) -> Result<SqlArguments> {
    if value.is_null() || value.is_undefined() {
        return Ok(SqlArguments::default());
    }
    if let Some(array) = value.dyn_ref::<Array>() {
        let values = array.iter().map(parameter).collect::<Result<Vec<_>>>()?;
        return Ok(SqlArguments::from(values));
    }
    let object = value
        .dyn_ref::<Object>()
        .ok_or_else(|| Error::Invalid("SQL parameters must be an array or record".into()))?;
    let entries = Object::entries(object);
    let values = entries
        .iter()
        .map(|value| {
            let pair = Array::from(&value);
            let key = pair
                .get(0)
                .as_string()
                .ok_or_else(|| Error::Invalid("SQL parameter names must be strings".into()))?;
            Ok((key, parameter(pair.get(1))?))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(SqlArguments::named(values))
}

fn row_value(value: SqlParam) -> JsValue {
    match value {
        SqlParam::Null => JsValue::NULL,
        SqlParam::Integer(value) if value.unsigned_abs() <= 9_007_199_254_740_991 => {
            JsValue::from_f64(value as f64)
        }
        SqlParam::Integer(value) => BigInt::from(value).into(),
        SqlParam::Real(value) => JsValue::from_f64(value),
        SqlParam::Text(value) => value.into(),
        SqlParam::Blob(value) => Uint8Array::from(value.as_slice()).into(),
    }
}

fn result(rows: SqlRows) -> Array {
    let output = Array::new();
    output.push(
        &rows
            .columns
            .into_iter()
            .map(JsValue::from)
            .collect::<Array>(),
    );
    output.push(
        &rows
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(row_value).collect::<Array>())
            .collect::<Array>(),
    );
    output.push(&row_value(SqlParam::Integer(rows.changes as i64)));
    output.push(&row_value(SqlParam::Integer(rows.last_insert_rowid)));
    output.push(&rows.rowcount.map_or(JsValue::NULL, |count| {
        row_value(SqlParam::Integer(count as i64))
    }));
    output
}

#[wasm_bindgen]
pub struct WebSqlCursor {
    cursor: SqlCursor,
    metadata: Array,
}

#[wasm_bindgen]
impl WebSqlCursor {
    pub fn metadata(&self) -> Array {
        self.metadata.clone()
    }

    pub fn has_rows(&self) -> bool {
        self.cursor.needs_cleanup()
    }

    pub async fn close(&self) -> WebResult<()> {
        super::storage::sqlite(self.cursor.close())
            .await
            .map_err(error)
    }

    pub async fn fetch(
        &self,
        size: usize,
        cancel: js_sys::Promise,
        signal: JsValue,
    ) -> WebResult<Array> {
        cancellable(cancel, signal, self.cursor.fetch(size))
            .await
            .map(result)
    }
}

macro_rules! sql_methods {
    ($owner:ident) => {
        #[wasm_bindgen]
        impl $owner {
            pub async fn sql_cursor(
                &self,
                sql: String,
                parameters: JsValue,
                cancel: js_sys::Promise,
                signal: JsValue,
            ) -> WebResult<WebSqlCursor> {
                let arguments = arguments(parameters).map_err(error)?;
                let (cursor, metadata) =
                    cancellable(cancel, signal, self.0.sql_cursor(&sql, arguments)).await?;
                Ok(WebSqlCursor {
                    cursor,
                    metadata: result(metadata),
                })
            }

            pub async fn sql_executemany(
                &self,
                sql: String,
                parameters: JsValue,
                cancel: js_sys::Promise,
                signal: JsValue,
            ) -> WebResult<Array> {
                let mut iterator = js_sys::try_iter(&parameters)?.ok_or_else(|| {
                    error(Error::Invalid("expected iterable SQL parameters".into()))
                })?;
                // The core requires an owned iterator. Save the original JS
                // exception in shared state when next() throws.
                let failure = std::sync::Arc::new(std::sync::Mutex::new(None));
                let error_slot = failure.clone();
                let rows = cancellable(
                    cancel,
                    signal,
                    self.0.sql_executemany_iter(
                        &sql,
                        std::iter::from_fn(move || {
                            iterator.next().map(|value| match value {
                                Ok(value) => arguments(value),
                                Err(cause) => {
                                    *error_slot.lock().unwrap() = Some(cause);
                                    Err(Error::Cancelled)
                                }
                            })
                        }),
                    ),
                )
                .await;
                if let Some(cause) = failure.lock().unwrap().take() {
                    return Err(cause);
                }
                rows.map(result)
            }

            pub async fn sql_executescript(
                &self,
                sql: String,
                cancel: js_sys::Promise,
                signal: JsValue,
            ) -> WebResult<Array> {
                cancellable(cancel, signal, self.0.sql_executescript(&sql))
                    .await
                    .map(result)
            }
        }
    };
}

sql_methods!(Db);
sql_methods!(Tx);

#[wasm_bindgen]
pub fn check_sql_spool_recovery() -> WebResult<()> {
    crate::sql::check_spool_recovery().map_err(error)
}
