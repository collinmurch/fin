//! The database key lives in the macOS login Keychain, one item per environment.
//! The item's ACL trusts the binary that created it, so other programs (including the
//! `security` CLI) trigger a password prompt. A rebuilt binary has a new code hash, so the
//! first run after a rebuild prompts once; "Always Allow" restores silent access.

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

    fn from_hex(hex: Vec<u8>) -> Result<Key> {
        if hex.len() != 64 || !hex.iter().all(u8::is_ascii_hexdigit) {
            return Err(Error::msg(
                "the Keychain item is not a 64-character hex key",
            ));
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

pub fn load(env: Env) -> Result<Option<Key>> {
    match passwords::get_generic_password(SERVICE, &account(env)) {
        Ok(bytes) => Key::from_hex(bytes).map(Some),
        Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(e) => Err(Error::msg(format!("Keychain: {e}"))),
    }
}

pub fn store(env: Env, key: &Key) -> Result<()> {
    passwords::set_generic_password(SERVICE, &account(env), &key.0)
        .map_err(|e| Error::msg(format!("Keychain: {e}")))
}
