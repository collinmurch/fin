//! The database key lives in the macOS login Keychain, one item per environment.
//! The item's ACL and partition list trust the binary that created it, by its code signature,
//! and other programs (including the `security` CLI) get a password prompt. "Always Allow" on
//! that prompt doesn't reliably stick for a binary signed differently from the creator, so
//! `fin init` recreates the item from the running fin (see `reclaim`).

use security_framework::passwords;
use security_framework::random::SecRandom;

use crate::config::Env;
use crate::error::{Error, Result};

pub const SERVICE: &str = "finance";
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// A 256-bit SQLCipher raw key, held as 64 hex characters. Raw keys skip SQLCipher's
/// PBKDF2 step, which would otherwise add a noticeable delay to every command.
pub struct Key(Vec<u8>);

impl Key {
    pub fn generate() -> Result<Key> {
        let mut bytes = [0u8; 32];
        SecRandom::default()
            .copy_bytes(&mut bytes)
            .map_err(|e| Error::msg(format!("random key: {e}")))?;
        let hex = bytes
            .iter()
            .flat_map(|b| format!("{b:02x}").into_bytes())
            .collect();
        bytes.fill(0);
        Ok(Key(hex))
    }

    pub fn from_hex(hex: Vec<u8>) -> Result<Key> {
        if hex.len() != 64 || !hex.iter().all(u8::is_ascii_hexdigit) {
            return Err(Error::msg("the database key is not 64 hex characters"));
        }
        Ok(Key(hex))
    }

    #[cfg(test)]
    pub fn for_test(fill: char) -> Key {
        Key(fill.to_string().repeat(64).into_bytes())
    }

    pub fn hex(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated hex")
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

pub fn account(env: Env) -> String {
    format!("db.{}", env.name())
}

/// The copy `reclaim` keeps while it replaces the item, so the key is never only in memory.
fn moving(env: Env) -> String {
    format!("{}.moving", account(env))
}

pub fn load(env: Env) -> Result<Option<Key>> {
    match get(&account(env))? {
        None => get(&moving(env)),
        found => Ok(found),
    }
}

fn get(account: &str) -> Result<Option<Key>> {
    match passwords::get_generic_password(SERVICE, account) {
        Ok(bytes) => Key::from_hex(bytes).map(Some),
        Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(e) => Err(Error::msg(format!("Keychain: {e}"))),
    }
}

/// Recreates the item so the running fin is its creator and later reads don't ask for the
/// password. Only for a key that just opened the database.
pub fn reclaim(env: Env, key: &Key) -> Result<()> {
    let keychain = |e: security_framework::base::Error| Error::msg(format!("Keychain: {e}"));
    passwords::set_generic_password(SERVICE, &moving(env), &key.0).map_err(keychain)?;
    match passwords::delete_generic_password(SERVICE, &account(env)) {
        Err(e) if e.code() != ERR_SEC_ITEM_NOT_FOUND => return Err(keychain(e)),
        _ => {}
    }
    store(env, key)?;
    passwords::delete_generic_password(SERVICE, &moving(env)).map_err(keychain)
}

pub fn store(env: Env, key: &Key) -> Result<()> {
    passwords::set_generic_password(SERVICE, &account(env), &key.0)
        .map_err(|e| Error::msg(format!("Keychain: {e}")))
}
