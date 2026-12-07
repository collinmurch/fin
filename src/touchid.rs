use std::sync::mpsc;

use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_foundation::{NSError, NSString};
use objc2_local_authentication::{LAContext, LAPolicy};

use crate::error::{Error, Result};

/// Asks for Touch ID, or the Mac's password when Touch ID isn't available (a closed lid, say).
/// This is a check fin makes before it reads the key, not a lock on the key itself: tying the
/// Keychain item to Touch ID needs an Apple-issued entitlement.
pub fn confirm(reason: &str) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let reply = RcBlock::new(move |ok: Bool, err: *mut NSError| {
        let outcome = match unsafe { err.as_ref() } {
            _ if ok.as_bool() => Ok(()),
            Some(err) => Err(err
                .localizedDescription()
                .to_string()
                .trim_end_matches('.')
                .into()),
            None => Err("not confirmed".to_string()),
        };
        let _ = tx.send(outcome);
    });
    unsafe {
        LAContext::new().evaluatePolicy_localizedReason_reply(
            LAPolicy::DeviceOwnerAuthentication,
            &NSString::from_str(reason),
            &reply,
        );
    }
    rx.recv()
        .unwrap_or_else(|_| Err("no answer".to_string()))
        .map_err(|e| Error::msg(format!("Touch ID: {e}")))
}
