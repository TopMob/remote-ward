//! User-scoped DPAPI storage for host and per-target credentials.
//! Only the config boundary accepts the old unprotected JSON representation.
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::{fs, io::Write, path::Path};
use windows::Win32::{
    Foundation::{LocalFree, HLOCAL},
    Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    },
};

const FIELD: &str = "dpapi_v1";

fn transform(bytes: &mut [u8], protect: bool) -> Result<Vec<u8>> {
    ensure!(!bytes.is_empty(), "Empty DPAPI input");
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_mut_ptr(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: input is live for this call. DPAPI allocates a separate output
    // with LocalAlloc, copied and freed here. User settings always use user scope.
    unsafe {
        if protect {
            CryptProtectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )?;
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )?;
        }
        ensure!(!out.pbData.is_null(), "DPAPI returned no data");
        let data = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let copy = data.to_vec();
        if !protect {
            data.fill(0);
        }
        let _ = LocalFree(HLOCAL(out.pbData.cast()));
        Ok(copy)
    }
}

pub(crate) fn service_access(path: &Path) -> Result<u64> {
    let mut blob = fs::read(path)?;
    ensure!(blob.len() <= 4096);
    let mut plain = transform(&mut blob, false)?;
    let token = <[u8; 8]>::try_from(plain.as_slice()).map(u64::from_le_bytes);
    plain.fill(0);
    let token = token?;
    ensure!(token != 0);
    Ok(token)
}

fn protected<T: Serialize>(value: &T) -> Result<Value> {
    let mut plain = serde_json::to_vec(value)?;
    let result = transform(&mut plain, true);
    plain.fill(0);
    Ok(serde_json::json!({(FIELD):result?}))
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T> {
    if let Some(data) = value.get(FIELD).filter(|v| v.is_array()) {
        let mut bytes: Vec<u8> = serde_json::from_value(data.clone())?;
        let mut plain = transform(&mut bytes, false)
            .context("Windows не удалось прочитать токены текущего пользователя")?;
        let result = serde_json::from_slice(&plain);
        plain.fill(0);
        return Ok(result?);
    }
    Ok(serde_json::from_value(value)?)
}

pub fn serialize<T: Serialize, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    protected(value)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}
pub fn deserialize<'de, T: DeserializeOwned, D: Deserializer<'de>>(d: D) -> Result<T, D::Error> {
    decode(Value::deserialize(d)?).map_err(serde::de::Error::custom)
}

/// Replace only after encryption, writing and synchronization have all succeeded.
pub fn write_config(path: &Path, json: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing config directory")?;
    fs::create_dir_all(parent)?;
    let mut nonce = [0; 8];
    getrandom::getrandom(&mut nonce)
        .map_err(|_| anyhow::anyhow!("Cannot allocate a config file name"))?;
    let tmp = path.with_extension(format!("json.{:016x}.tmp", u64::from_ne_bytes(nonce)));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(json)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    Ok(result?)
}

/// Migrate only the personal config, never an old file in the install directory.
/// Validate the full set before replacing anything.
pub fn migrate(path: &Path, text: &str) -> Result<()> {
    let mut fields: serde_json::Map<String, Value> = serde_json::from_str(text)?;
    let old = fields.remove("auth_token");
    let mut changed = old.is_some();
    if let Some(v) = old {
        fields.entry("host_auth_token").or_insert(v);
    }
    if let Some(value) = fields.get_mut("host_auth_token") {
        let token = if let Some(s) = value.as_str() {
            crate::HostConfig::parse_auth_token_str(s).context("invalid host token")?
        } else {
            decode::<u64>(value.clone())?
        };
        if !value.is_object() {
            *value = protected(&token)?;
            changed = true;
        }
    }
    if let Some(value) = fields.get_mut("client_tokens") {
        let targets = decode::<std::collections::BTreeMap<String, u64>>(value.clone())?;
        if !value.get(FIELD).is_some_and(Value::is_array) {
            *value = protected(&targets)?;
            changed = true;
        }
    }
    if changed {
        write_config(path, &serde_json::to_vec_pretty(&fields)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn service_access_reads_only_a_nonzero_protected_u64() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.bin");
        assert!(service_access(&path).is_err());
        fs::write(&path, [1; 8]).unwrap();
        assert!(service_access(&path).is_err());
        for mut bytes in [vec![0; 8], vec![1; 7], vec![1; 9]] {
            fs::write(&path, transform(&mut bytes, true).unwrap()).unwrap();
            assert!(service_access(&path).is_err());
        }
        let mut bytes = 42u64.to_le_bytes();
        fs::write(&path, transform(&mut bytes, true).unwrap()).unwrap();
        assert_eq!(service_access(&path).unwrap(), 42);
    }

    #[test]
    fn migrate_legacy_user_file_and_reject_corruption_without_rewriting() {
        let path =
            std::env::temp_dir().join(format!("remote-ward-dpapi-{}.json", std::process::id()));
        let raw = r#"{"host_auth_token":654321789,"client_tokens":{"peer:48001":987654321},"target_fps":30}"#;
        fs::write(&path, raw).unwrap();
        migrate(&path, raw).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("654321789")
                && !text.contains("987654321")
                && !text.contains("peer:48001")
        );
        let mut data: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            decode::<u64>(data["host_auth_token"].clone()).unwrap(),
            654321789
        );
        assert_eq!(data["target_fps"], 30);
        migrate(&path, &text).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        data["host_auth_token"][FIELD] = serde_json::json!([1, 2, 3]);
        let bad = data.to_string();
        fs::write(&path, &bad).unwrap();
        assert!(migrate(&path, &bad).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        fs::remove_file(path).unwrap();
    }
}
