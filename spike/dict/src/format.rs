use crate::{Dictionary, Result, check_cancel, dictionary, events, json::JsonValue};
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt,
    io::{BufRead, Write},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Json,
    JsonLines,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoadStrategy {
    Append,
    Overwrite,
}

/// A private export sink whose publication is atomic at the destination.
pub trait StagedOutput: Write {
    type Published;

    /// Called only after the full export was written and flushed successfully.
    /// Dropping an unpublished sink should discard its staged output.
    fn publish(self) -> std::io::Result<Self::Published>;
}

#[derive(Deserialize, Serialize)]
#[serde(try_from = "BTreeMap<String, JsonValue>")]
struct Item {
    key: String,
    value: Value,
}

impl TryFrom<BTreeMap<String, JsonValue>> for Item {
    type Error = &'static str;

    fn try_from(mut fields: BTreeMap<String, JsonValue>) -> std::result::Result<Self, Self::Error> {
        let Some(JsonValue(Value::String(key))) = fields.remove("key") else {
            return Err("dictionary entry requires a string key");
        };
        let JsonValue(value) = fields
            .remove("value")
            .ok_or("dictionary entry requires a value")?;
        Ok(Self { key, value })
    }
}

impl Dictionary {
    /// Export one database snapshot to an owned sink, flushed on success.
    /// For an atomic destination, stage the sink and publish it after success.
    pub async fn export<W: Write + Send + 'static>(
        &self,
        format: Format,
        mut output: W,
    ) -> Result<W> {
        self.operate(false, move |c, name, credential, flag| {
            if format == Format::Json {
                output.write_all(b"{\"metadata\":")?;
                serde_json::to_writer(
                    &mut output,
                    &json!({
                        "type": "Dict",
                        "name": name,
                        "count": dictionary::count(c, name)?,
                        "encrypted": credential.is_some(),
                    }),
                )?;
                output.write_all(b",\"items\":[")?;
            }
            let mut first = true;
            dictionary::scan(c, name, credential, None, -1, flag, |key, value| {
                if format == Format::Json && !first {
                    output.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut output, &Item { key, value })?;
                if format == Format::JsonLines {
                    output.write_all(b"\n")?;
                }
                Ok(())
            })?;
            if format == Format::Json {
                output.write_all(b"]}")?;
            }
            output.flush()?;
            Ok(output)
        })
        .await
    }

    /// Export to a private sink and publish only after a complete snapshot.
    pub async fn export_staged<S>(&self, format: Format, output: S) -> Result<S::Published>
    where
        S: StagedOutput + Send + 'static,
        S::Published: Send + 'static,
    {
        let output = self.export(format, output).await?;
        publish(output).await
    }

    /// Stream into a sibling temporary file and atomically replace the destination.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn export_file(&self, format: Format, path: std::path::PathBuf) -> Result<()> {
        self.export_staged(format, file_output(path).await?).await
    }

    /// Stream entries through a single savepoint. Any parse, I/O, or SQL error
    /// rolls back the entire import, including an overwrite's initial clear.
    /// 2.5 called the decorated `clear` and `set` per item, so a successful
    /// import publishes `clear` (on overwrite) then one `set` per entry. The
    /// rows stay in this transaction: a rejected import publishes none.
    pub async fn import<R: BufRead + Send + 'static>(
        &self,
        format: Format,
        strategy: LoadStrategy,
        input: R,
    ) -> Result<()> {
        self.operate_with_topic(move |c, name, credential, flag, topic| {
            if strategy == LoadStrategy::Overwrite {
                dictionary::clear(c, name)?;
                events::write(c, topic.event("clear", || Some(json!({}))).as_ref())?;
            }
            let mut apply = |item: Item| {
                check_cancel(flag)?;
                dictionary::set(c, name, credential, &item.key, &item.value, None)?;
                events::write(c, topic.event("set", || Some(json!({"key": &item.key}))).as_ref())
            };
            read_items(format, input, flag, &mut apply)
        })
        .await
    }
}

pub(crate) async fn publish<S>(output: S) -> Result<S::Published>
where
    S: StagedOutput + Send + 'static,
    S::Published: Send + 'static,
{
    let cancellation = crate::Cancellation::new();
    let flag = cancellation.flag();
    crate::work(move || {
        check_cancel(&flag)?;
        Ok(output.publish()?)
    })
    .await
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn file_output(
    path: std::path::PathBuf,
) -> Result<impl StagedOutput<Published = ()> + Send + 'static> {
    crate::work(move || {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let file = std::io::BufWriter::new(tempfile::NamedTempFile::new_in(directory)?);
        Ok(FileOutput { file, path })
    })
    .await
}

pub(crate) fn read_items<T: serde::de::DeserializeOwned>(
    format: Format,
    input: impl BufRead,
    flag: &std::sync::atomic::AtomicBool,
    apply: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    read_items_inner(format, input, flag, apply, true)
}

pub(crate) fn read_queue_items<T: serde::de::DeserializeOwned>(
    format: Format,
    input: impl BufRead,
    flag: &std::sync::atomic::AtomicBool,
    apply: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    read_items_inner(format, input, flag, apply, false)
}

fn read_items_inner<T: serde::de::DeserializeOwned>(
    format: Format,
    mut input: impl BufRead,
    flag: &std::sync::atomic::AtomicBool,
    mut apply: impl FnMut(T) -> Result<()>,
    require_items: bool,
) -> Result<()> {
    match format {
        Format::Json => parse_document(input, &mut apply, require_items),
        Format::JsonLines => {
            let mut line = String::new();
            loop {
                check_cancel(flag)?;
                line.clear();
                if input.read_line(&mut line)? == 0 {
                    return Ok(());
                }
                if !line.trim().is_empty() {
                    apply(serde_json::from_str::<T>(&line)?)?;
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct FileOutput {
    file: std::io::BufWriter<tempfile::NamedTempFile>,
    path: std::path::PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl Write for FileOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.file.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl StagedOutput for FileOutput {
    type Published = ();

    fn publish(self) -> std::io::Result<()> {
        let file = self.file.into_inner().map_err(|error| error.into_error())?;
        file.as_file().sync_all()?;
        file.persist(self.path).map_err(|error| error.error)?;
        Ok(())
    }
}

fn parse_document<T: serde::de::DeserializeOwned>(
    input: impl BufRead,
    apply: &mut impl FnMut(T) -> Result<()>,
    require_items: bool,
) -> Result<()> {
    let mut apply_error = None;
    let mut visit = |item| match apply(item) {
        Ok(()) => Ok(()),
        Err(error) => {
            apply_error = Some(error);
            Err(())
        }
    };
    let mut de = serde_json::Deserializer::from_reader(input);
    let parsed = de::Deserializer::deserialize_map(&mut de, Document(&mut visit, require_items));
    if let Some(error) = apply_error {
        return Err(error);
    }
    parsed?;
    de.end()?;
    Ok(())
}

struct Document<'a, T>(&'a mut dyn FnMut(T) -> std::result::Result<(), ()>, bool);

impl<'de, T: Deserialize<'de>> Visitor<'de> for Document<'_, T> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Beaver dump object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let mut has_items = false;
        while let Some(key) = map.next_key::<String>()? {
            if key == "items" {
                if has_items {
                    return Err(de::Error::duplicate_field("items"));
                }
                map.next_value_seed(Items(self.0))?;
                has_items = true;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        if !has_items && self.1 {
            return Err(de::Error::missing_field("items"));
        }
        Ok(())
    }
}

struct Items<'a, T>(&'a mut dyn FnMut(T) -> std::result::Result<(), ()>);

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for Items<'_, T> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> std::result::Result<(), D::Error> {
        de.deserialize_seq(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for Items<'_, T> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array of dump items")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while let Some(item) = seq.next_element()? {
            (self.0)(item).map_err(|()| de::Error::custom("import stopped"))?;
        }
        Ok(())
    }
}
