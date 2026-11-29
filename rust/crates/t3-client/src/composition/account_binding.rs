//! The T3 Connect account the saved relay routes belong to.
//!
//! A route is saved for the account that was signed in. When the app starts under another
//! account (the user switched while it was closed), the follower needs that earlier account to
//! see a switch rather than a first sign-in, so the routes are cleaned up. TypeScript keeps no
//! such record; this one is secure storage, and the account is never logged.
use crate::persistence::{Record, load_record, save_record};
use crate::platform::{Storage, StorageArea, StorageKey};
use serde::{Deserialize, Serialize};

const KIND: &str = "cloud-account-binding";
const RECORD: &str = "current";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Binding {
    account_id: Option<String>,
}

fn key() -> StorageKey {
    StorageKey::new(KIND, None, RECORD)
}

/// The account the relay routes were last bound to: `None` when nothing was recorded, and
/// `Some(None)` when the last record is a sign-out.
pub(super) async fn load(storage: &(impl Storage + ?Sized)) -> Option<Option<String>> {
    load_record::<Binding>(storage, StorageArea::Secure, &key(), 1)
        .await
        .ok()
        .flatten()
        .map(|record| record.payload.account_id)
}

/// Records the account the relay routes now belong to, or `None` once they are gone. A record
/// that cannot be written is not an error: the next start sees no switch, as TypeScript does.
pub(super) async fn store(storage: &(impl Storage + ?Sized), account: Option<&str>) {
    let record = Record::new(
        KIND,
        None,
        RECORD,
        1,
        Binding {
            account_id: account.map(str::to_owned),
        },
    );
    let _ = save_record(storage, StorageArea::Secure, &record).await;
}
