use std::{borrow::Cow, collections::HashMap, path::Path, sync::LazyLock, time::Duration};

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, AeadCore, OsRng, Payload},
};
use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::{Result, anyhow, ensure};
use regex::{Captures, Regex};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::scrubber::{self, Hit, RuleSource, Scrubbed};

static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[(?:P[1-9][0-9]*|PROJ_[1-9][0-9]*|SECRET)\]").unwrap());
const KEY_CHECK: &[u8] = b"typeriary privacy vault v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Person,
    Project,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VaultEntity {
    pub token: String,
    pub kind: EntityKind,
    pub canonical: String,
    pub aliases: Vec<String>,
}

impl EntityKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Person => "P",
            Self::Project => "PROJ_",
        }
    }

    fn rule(self) -> RuleSource {
        match self {
            Self::Person => RuleSource::EntityPerson,
            Self::Project => RuleSource::EntityProject,
        }
    }
}

type Sealed = (Vec<u8>, Vec<u8>);

#[derive(Deserialize, Serialize, Zeroize, ZeroizeOnDrop)]
struct Names {
    canonical: String,
    aliases: Vec<String>,
}

impl Names {
    fn all(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.canonical.as_str()).chain(self.aliases.iter().map(String::as_str))
    }
}

struct Entity {
    token: String,
    names: Names,
}

impl Entity {
    fn kind(&self) -> EntityKind {
        if self.token.starts_with("[PROJ_") {
            EntityKind::Project
        } else {
            EntityKind::Person
        }
    }

    fn rule(&self) -> RuleSource {
        self.kind().rule()
    }
}

pub struct Vault {
    db: Connection,
    cipher: Aes256Gcm,
}

impl Vault {
    /// Generate an independent master key. Retain it separately from the databases.
    pub fn generate_key() -> Zeroizing<[u8; 32]> {
        Zeroizing::new(Aes256Gcm::generate_key(OsRng).into())
    }

    pub fn open(path: impl AsRef<Path>, key: &[u8; 32]) -> Result<Self> {
        Self::initialize(Connection::open(path)?, key)
    }

    pub fn in_memory(key: &[u8; 32]) -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?, key)
    }

    fn cipher(key: &[u8; 32]) -> Aes256Gcm {
        let mut hash = Sha256::new();
        hash.update(b"typeriary/privacy-gateway/aes-256-gcm/v1\0");
        hash.update(key);
        let key = Zeroizing::new(<[u8; 32]>::from(hash.finalize()));
        Aes256Gcm::new_from_slice(key.as_ref()).expect("SHA-256 produces a 256-bit key")
    }

    fn authenticate(db: &Connection, cipher: &Aes256Gcm) -> Result<bool> {
        let check: Option<Sealed> = db
            .query_row(
                "SELECT nonce, ciphertext FROM vault_key_check WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((nonce, ciphertext)) = check else {
            return Ok(false);
        };
        let opened = decrypt(cipher, KEY_CHECK, &nonce, &ciphertext)?;
        ensure!(opened.as_slice() == KEY_CHECK, "invalid vault key check");
        Ok(true)
    }

    /// Checks an existing vault's key without initializing or repairing its database.
    pub fn verify_key(path: impl AsRef<Path>, key: &[u8; 32]) -> Result<()> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        ensure!(
            Self::authenticate(&db, &Self::cipher(key))?,
            "missing vault key check"
        );
        Ok(())
    }

    fn initialize(mut db: Connection, key: &[u8; 32]) -> Result<Self> {
        let cipher = Self::cipher(key);
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA secure_delete = ON;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS vault_key_check (
                id INTEGER PRIMARY KEY CHECK (id = 1), nonce BLOB NOT NULL, ciphertext BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS entity_counters (
                prefix TEXT PRIMARY KEY, serial INTEGER NOT NULL CHECK (serial > 0)
            );
            CREATE TABLE IF NOT EXISTS entities (
                token TEXT PRIMARY KEY, nonce BLOB NOT NULL, ciphertext BLOB NOT NULL
            );",
        )?;
        if !Self::authenticate(&tx, &cipher)? {
            let (nonce, ciphertext) = encrypt(&cipher, KEY_CHECK, KEY_CHECK)?;
            tx.execute(
                "INSERT INTO vault_key_check VALUES (1, ?1, ?2)",
                params![nonce, ciphertext],
            )?;
        }
        tx.commit()?;
        Ok(Self { db, cipher })
    }

    /// Registers a canonical name, or adds aliases to its existing mapping.
    pub fn register(
        &mut self,
        kind: EntityKind,
        canonical: &str,
        aliases: &[&str],
    ) -> Result<String> {
        for name in std::iter::once(canonical).chain(aliases.iter().copied()) {
            ensure!(
                !name.trim().is_empty(),
                "entity names and aliases must be nonempty"
            );
            ensure!(
                !TOKEN.is_match(name),
                "entity names cannot contain reserved tokens"
            );
            ensure!(
                scrubber::secret_hits(name).is_empty(),
                "credentials cannot be registered as entities"
            );
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut entities = read_entities(&tx, &self.cipher)?;
        let existing = entities
            .iter()
            .position(|entity| entity.names.canonical == canonical);
        for (index, entity) in entities.iter().enumerate() {
            if Some(index) != existing {
                ensure!(
                    !entity
                        .names
                        .all()
                        .any(|name| name == canonical || aliases.contains(&name)),
                    "entity name or alias already belongs to another mapping"
                );
            }
        }
        let (token, mut names) = if let Some(index) = existing {
            let entity = entities.swap_remove(index);
            ensure!(
                entity.rule() == kind.rule(),
                "entity kind cannot be changed"
            );
            (entity.token, entity.names)
        } else {
            let serial: i64 = tx.query_row(
                "INSERT INTO entity_counters VALUES (?1, 1)
                 ON CONFLICT(prefix) DO UPDATE SET serial = serial + 1 RETURNING serial",
                [kind.prefix()],
                |row| row.get(0),
            )?;
            (
                format!("[{}{serial}]", kind.prefix()),
                Names {
                    canonical: canonical.to_owned(),
                    aliases: Vec::new(),
                },
            )
        };
        for &alias in aliases {
            if !names.all().any(|name| name == alias) {
                names.aliases.push(alias.to_owned());
            }
        }
        let plaintext = Zeroizing::new(serde_json::to_vec(&names)?);
        let (nonce, ciphertext) = encrypt(&self.cipher, token.as_bytes(), &plaintext)?;
        tx.execute(
            "INSERT INTO entities VALUES (?1, ?2, ?3)
             ON CONFLICT(token) DO UPDATE SET nonce = excluded.nonce, ciphertext = excluded.ciphertext",
            params![token, nonce, ciphertext],
        )?;
        tx.commit()?;
        Ok(token)
    }

    pub fn list_entities(&self) -> Result<Vec<VaultEntity>> {
        Ok(read_entities(&self.db, &self.cipher)?
            .into_iter()
            .map(|mut entity| VaultEntity {
                kind: entity.kind(),
                token: entity.token,
                canonical: std::mem::take(&mut entity.names.canonical),
                aliases: std::mem::take(&mut entity.names.aliases),
            })
            .collect())
    }

    /// Deletes a whole mapping by token, canonical name, or any alias.
    pub fn forget(&mut self, selector: &str) -> Result<bool> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let entities = read_entities(&tx, &self.cipher)?;
        let entity = entities.iter().find(|entity| {
            entity.token == selector || entity.names.all().any(|name| name == selector)
        });
        let Some(entity) = entity else {
            return Ok(false);
        };
        tx.execute("DELETE FROM entities WHERE token = ?1", [&entity.token])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn protect(&self, input: &str) -> Result<Scrubbed> {
        Ok(self.redactor()?.protect(input))
    }

    pub fn rehydrate(&self, masked: &str) -> Result<String> {
        Ok(self.rehydrator()?(masked))
    }

    pub(crate) fn redactor(&self) -> Result<Redactor> {
        let entities = read_entities(&self.db, &self.cipher)?;
        let mut patterns = Vec::new();
        let mut replacements = Vec::new();
        for entity in &entities {
            for name in entity.names.all() {
                patterns.push(name);
                replacements.push((entity.token.clone(), entity.rule()));
            }
        }
        let matcher = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(patterns)?;
        Ok(Redactor {
            matcher,
            replacements,
        })
    }

    pub(crate) fn rehydrator(&self) -> Result<impl Fn(&str) -> String + use<>> {
        let entities: HashMap<_, _> = read_entities(&self.db, &self.cipher)?
            .into_iter()
            .map(|entity| (entity.token, entity.names))
            .collect();
        Ok(move |masked: &str| {
            TOKEN
                .replace_all(masked, |captures: &Captures<'_>| {
                    if let Some(names) = entities.get(&captures[0]) {
                        Cow::Borrowed(names.canonical.as_str())
                    } else {
                        Cow::Owned(captures[0].to_owned())
                    }
                })
                .into_owned()
        })
    }
}

pub(crate) struct Redactor {
    matcher: AhoCorasick,
    replacements: Vec<(String, RuleSource)>,
}

impl Redactor {
    pub(crate) fn protect(&self, input: &str) -> Scrubbed {
        let mut hits = scrubber::secret_hits(input);
        let mut offset = 0;
        let gaps = TOKEN
            .find_iter(input)
            .map(|token| (token.start(), token.end()));
        for (end, next_offset) in gaps.chain(std::iter::once((input.len(), input.len()))) {
            for found in self.matcher.find_iter(&input[offset..end]) {
                let (token, rule) = &self.replacements[found.pattern().as_usize()];
                hits.push(Hit {
                    range: offset + found.start()..offset + found.end(),
                    token: token.clone(),
                    rule: *rule,
                });
            }
            offset = next_offset;
        }
        scrubber::apply(input, hits)
    }
}

fn read_entities(db: &Connection, cipher: &Aes256Gcm) -> Result<Vec<Entity>> {
    let mut query = db.prepare("SELECT token, nonce, ciphertext FROM entities ORDER BY token")?;
    let mut rows = query.query([])?;
    let mut entities = Vec::new();
    while let Some(row) = rows.next()? {
        let token: String = row.get(0)?;
        let nonce: Vec<u8> = row.get(1)?;
        let ciphertext: Vec<u8> = row.get(2)?;
        let plaintext = decrypt(cipher, token.as_bytes(), &nonce, &ciphertext)?;
        entities.push(Entity {
            token,
            names: serde_json::from_slice(&plaintext)?,
        });
    }
    Ok(entities)
}

fn encrypt(cipher: &Aes256Gcm, aad: &[u8], plaintext: &[u8]) -> Result<Sealed> {
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| anyhow!("vault encryption failed"))?;
    Ok((nonce.to_vec(), ciphertext))
}

fn decrypt(
    cipher: &Aes256Gcm,
    aad: &[u8],
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(nonce.len() == 12, "invalid vault nonce");
    let nonce = Nonce::from(<[u8; 12]>::try_from(nonce)?);
    let plaintext = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| anyhow!("vault authentication failed (wrong key or damaged data)"))?;
    Ok(Zeroizing::new(plaintext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_decrypted_entities_by_token() -> Result<()> {
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        assert!(vault.list_entities()?.is_empty());
        vault.register(EntityKind::Project, "Atlas", &["Map", "A"])?;
        vault.register(EntityKind::Person, "Alice", &["Al"])?;
        assert_eq!(
            serde_json::to_value(vault.list_entities()?)?,
            serde_json::json!([
                {"token":"[P1]","kind":"person","canonical":"Alice","aliases":["Al"]},
                {"token":"[PROJ_1]","kind":"project","canonical":"Atlas","aliases":["Map","A"]}
            ])
        );
        Ok(())
    }
}
