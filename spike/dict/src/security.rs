use crate::{Error, Result};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE},
};
use fernet::Fernet;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
struct Metadata {
    salt: String,
    verifier: String,
    created_at: f64,
}

pub(crate) struct Credential {
    metadata: String,
    cipher: Fernet,
}

fn metadata(c: &Connection, name: &str) -> Result<Option<String>> {
    Ok(c.prepare_cached(
        "SELECT value FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY='__security__' AND key COLLATE BINARY=?",
    )?.query_row([name], |row| row.get(0)).optional()?)
}

fn derive(secret: &str, salt: &[u8]) -> Result<Fernet> {
    let mut key = Zeroizing::new([0; 32]);
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(secret.as_bytes(), salt, 100_000, &mut *key);
    let encoded = Zeroizing::new(URL_SAFE.encode(&key[..]));
    Fernet::new(&encoded).ok_or(Error::SecurityMetadata)
}

pub(crate) fn now() -> f64 {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map_or(0., |elapsed| elapsed.as_secs_f64())
}

fn encrypt(cipher: &Fernet, data: &[u8]) -> String {
    cipher.encrypt_at_time(data, now() as u64)
}

fn decrypt(cipher: &Fernet, data: &[u8]) -> Result<Vec<u8>> {
    let token = std::str::from_utf8(data).map_err(|_| Error::Ciphertext)?;
    cipher
        .decrypt_at_time(token, None, now() as u64)
        .map_err(|_| Error::Ciphertext)
}

impl Credential {
    pub(crate) fn open(c: &Connection, name: &str, secret: &str) -> Result<Self> {
        if let Some(raw) = metadata(c, name)? {
            return Self::authenticate(raw, secret);
        }
        if secret.is_empty() {
            return Err(Error::CredentialsRequired);
        }
        let exists: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM __beaver_dicts__ WHERE dict_name COLLATE BINARY=?)",
            [name],
            |row| row.get(0),
        )?;
        if exists {
            return Err(Error::PlaintextDictionary);
        }
        let mut salt = [0; 16];
        getrandom::getrandom(&mut salt).map_err(|_| Error::Randomness)?;
        let cipher = derive(secret, &salt)?;
        let raw = serde_json::to_string(&Metadata {
            salt: STANDARD.encode(salt),
            verifier: STANDARD.encode(encrypt(&cipher, b"beaver-secure")),
            created_at: now(),
        })?;
        c.execute(
            "INSERT INTO __beaver_dicts__ (dict_name,key,value,expires_at)
             VALUES ('__security__',?,?,NULL)",
            params![name, raw],
        )?;
        Ok(Self {
            metadata: raw,
            cipher,
        })
    }

    /// Authenticate only security metadata that already exists. Used by a
    /// read-only open: an absent metadata row is not created, and a missing or
    /// wrong secret keeps its own typed error.
    pub(crate) fn open_existing(c: &Connection, name: &str, secret: &str) -> Result<Self> {
        if secret.is_empty() {
            return Err(Error::CredentialsRequired);
        }
        let Some(raw) = metadata(c, name)? else {
            return Err(Error::ReadOnly);
        };
        Self::authenticate(raw, secret)
    }

    fn authenticate(raw: String, secret: &str) -> Result<Self> {
        if secret.is_empty() {
            return Err(Error::CredentialsRequired);
        }
        let parsed: Metadata = serde_json::from_str(&raw).map_err(|_| Error::SecurityMetadata)?;
        let salt = STANDARD
            .decode(parsed.salt)
            .map_err(|_| Error::SecurityMetadata)?;
        if salt.len() != 16 {
            return Err(Error::SecurityMetadata);
        }
        let verifier = STANDARD
            .decode(parsed.verifier)
            .map_err(|_| Error::SecurityMetadata)?;
        let cipher = derive(secret, &salt)?;
        if decrypt(&cipher, &verifier).as_deref().ok() != Some(b"beaver-secure") {
            return Err(Error::IncorrectCredentials);
        }
        Ok(Self {
            metadata: raw,
            cipher,
        })
    }

    pub(crate) fn authorize(c: &Connection, name: &str, credential: Option<&Self>) -> Result<()> {
        Self::authorize_metadata(metadata(c, name)?.as_deref(), credential)
    }

    pub(crate) fn authorize_metadata(
        current: Option<&str>,
        credential: Option<&Self>,
    ) -> Result<()> {
        match (current, credential) {
            (None, None) => Ok(()),
            (Some(_), None) => Err(Error::CredentialsRequired),
            (Some(current), Some(credential)) if current == credential.metadata => Ok(()),
            _ => Err(Error::SecurityMetadata),
        }
    }

    pub(crate) fn encode(credential: Option<&Self>, value: &Value) -> Result<String> {
        let json = serde_json::to_string(value)?;
        Ok(match credential {
            Some(credential) => URL_SAFE.encode(encrypt(&credential.cipher, json.as_bytes())),
            None => json,
        })
    }

    pub(crate) fn decode(credential: Option<&Self>, raw: &str) -> Result<Value> {
        match credential {
            Some(credential) => {
                let token = URL_SAFE.decode(raw).map_err(|_| Error::Ciphertext)?;
                Ok(crate::parse_json_slice(&decrypt(
                    &credential.cipher,
                    &token,
                )?)?)
            }
            None => Ok(crate::parse_json(raw)?),
        }
    }
}
