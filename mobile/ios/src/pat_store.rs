//! Keychain storage for gateway credentials on iOS.

use chan_mobile::StoredPat;
use keyring::Entry;

const KEYCHAIN_SERVICE: &str = "chan-desktop";

fn entry(account: &str) -> Result<Entry, String> {
    Entry::new(KEYCHAIN_SERVICE, account).map_err(|error| format!("keychain entry: {error}"))
}

pub(crate) fn load(account: &str) -> Result<Option<StoredPat>, String> {
    match entry(account)?.get_password() {
        Ok(value) => serde_json::from_str(&value)
            .map(Some)
            .map_err(|error| format!("decoding stored gateway PAT: {error}")),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(format!("reading gateway keychain: {error}")),
    }
}

pub(crate) fn store(account: &str, pat: &StoredPat) -> Result<(), String> {
    let value = serde_json::to_string(pat).map_err(|error| format!("encoding PAT: {error}"))?;
    entry(account)?
        .set_password(&value)
        .map_err(|error| format!("writing keychain: {error}"))
}

pub(crate) fn clear(account: &str) -> Result<(), String> {
    match entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(format!("clearing gateway keychain: {error}")),
    }
}
