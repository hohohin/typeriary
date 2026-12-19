use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, anyhow};
use typeriary_poc_privacy_gateway::vault::Vault;
use zeroize::Zeroizing;

pub fn load_or_create_vault_key(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    env_vault_key()?.map_or_else(|| load_or_create_key_file(data_dir), Ok)
}

fn env_vault_key() -> Result<Option<Zeroizing<[u8; 32]>>> {
    match env::var("TYPERIARY_VAULT_KEY") {
        Ok(encoded) => {
            decode_key(Zeroizing::new(encoded).as_bytes(), "TYPERIARY_VAULT_KEY").map(Some)
        }
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(anyhow!("TYPERIARY_VAULT_KEY must contain 64 hex digits"))
        }
    }
}

pub(crate) fn existing_vault_key(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    env_vault_key()?.map_or_else(
        || decode_key_file(Zeroizing::new(fs::read(data_dir.join("vault.key"))?)),
        Ok,
    )
}

pub fn vault_key_storage_status(data_dir: &Path) -> &'static str {
    if env::var_os("TYPERIARY_VAULT_KEY").is_some() {
        return "env";
    }
    match fs::read(data_dir.join("vault.key")).map(Zeroizing::new) {
        Ok(bytes) if bytes.trim_ascii_start().starts_with(b"dpapi:") => "dpapi_file",
        Err(error) if error.kind() == io::ErrorKind::NotFound => "missing",
        _ => "plaintext_file",
    }
}

pub fn open_vault(data_dir: &Path) -> Result<Vault> {
    fs::create_dir_all(data_dir)?;
    let key = load_or_create_vault_key(data_dir)?;
    Vault::open(data_dir.join("vault.sqlite3"), &key).context("open local vault")
}

fn decode_key(encoded: &[u8], source: &str) -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0; 32]);
    hex::decode_to_slice(encoded, key.as_mut())
        .map_err(|_| anyhow!("{source} must contain 64 hex digits"))?;
    Ok(key)
}

pub(crate) fn load_or_create_key_file(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let path = data_dir.join("vault.key");
    match fs::read(&path) {
        Ok(encoded) => return decode_key_file(Zeroizing::new(encoded)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read vault.key"),
    }
    let key = Vault::generate_key();
    let encoded = Zeroizing::new(hex::encode(key.as_ref()));
    #[cfg(windows)]
    let encoded = Zeroizing::new(format!(
        "dpapi:{}",
        hex::encode(
            protected_api_key::transform(encoded.as_bytes(), true).context("protect vault.key")?
        )
    ));
    match atomic_write(&path, encoded.as_bytes(), false) {
        Ok(()) => Ok(key),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let encoded =
                Zeroizing::new(fs::read(&path).context("read concurrently created vault.key")?);
            decode_key_file(encoded)
        }
        Err(error) => Err(error).context("save vault.key"),
    }
}

fn decode_key_file(bytes: Zeroizing<Vec<u8>>) -> Result<Zeroizing<[u8; 32]>> {
    let encoded = bytes.trim_ascii();
    #[cfg(windows)]
    if let Some(blob) = encoded.strip_prefix(b"dpapi:") {
        let encrypted = hex::decode(blob).map_err(|_| anyhow!("invalid protected vault.key"))?;
        let plain = Zeroizing::new(
            protected_api_key::transform(&encrypted, false).context("unlock vault.key")?,
        );
        if plain.len() == 32 {
            let mut key = Zeroizing::new([0; 32]);
            key.copy_from_slice(&plain);
            return Ok(key);
        }
        return decode_key(plain.trim_ascii(), "vault.key");
    }
    decode_key(encoded, "vault.key")
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .expect("config and vault key always have a parent");
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.tmp",
        hex::encode(Vault::generate_key().as_ref())
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| {
        if replace {
            fs::rename(&temp, path)
        } else {
            // Publish the complete key without replacing a key another process already chose.
            publish_new_file(&temp, path)
        }
    });
    if !replace || result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(not(windows))]
fn publish_new_file(temp: &Path, path: &Path) -> io::Result<()> {
    fs::hard_link(temp, path)
}

#[cfg(windows)]
fn publish_new_file(temp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW},
        core::PCWSTR,
    };

    let from: Vec<_> = temp.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // With no replace flag, an existing destination wins even across processes.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|error| io::Error::from_raw_os_error(i32::from(error.code().0 as u16)))
}

#[cfg(windows)]
pub(crate) mod protected_api_key {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use windows::{
        Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
            },
        },
        core::PCWSTR,
    };
    use zeroize::Zeroize;

    const PREFIX: &str = "dpapi:";

    pub fn serialize<S: Serializer>(
        key: &Option<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let Some(key) = key else {
            return serializer.serialize_none();
        };
        let protected = transform(key.as_bytes(), true)
            .map_err(|_| serde::ser::Error::custom("Windows could not protect the API key"))?;
        Some(format!("{PREFIX}{}", hex::encode(protected))).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        let key = Option::<String>::deserialize(deserializer)?;
        let Some(encoded) = key.as_deref().and_then(|key| key.strip_prefix(PREFIX)) else {
            return Ok(key);
        };
        let encrypted = hex::decode(encoded).map_err(serde::de::Error::custom)?;
        let plain = transform(&encrypted, false)
            .map_err(|_| serde::de::Error::custom("Windows could not unlock the API key"))?;
        String::from_utf8(plain)
            .map(Some)
            .map_err(serde::de::Error::custom)
    }

    pub(crate) fn transform(bytes: &[u8], encrypt: bool) -> anyhow::Result<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: bytes.len().try_into()?,
            pbData: bytes.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        // DPAPI reads the input and allocates the output, which is freed with LocalFree.
        unsafe {
            if encrypt {
                CryptProtectData(
                    &input,
                    PCWSTR::null(),
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )?;
            } else {
                CryptUnprotectData(
                    &input,
                    None,
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )?;
            }
            let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let result = buffer.to_vec();
            buffer.zeroize();
            let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
            Ok(result)
        }
    }
}
