//! Per-device consent to send audio to a transcription destination, and to send transcripts to
//! cleanup (`apps/web/src/speech/voiceConsent.ts`). Each grant lives in its own record, apart from
//! client settings, so saving ordinary preferences can never restore or replace one.

use crate::{
    ClientError,
    persistence::{Record, decode_record},
    platform::{Platform, StorageArea, StorageKey, StorageWrite},
    services::resources::LocalLimiter,
};
use futures::{FutureExt, channel::mpsc, future::LocalBoxFuture, stream::LocalBoxStream};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, rc::Rc};
use t3_contracts::settings::VoiceTranscriptionDestination;

const NAMESPACE: &str = "voice-consent";
const AUDIO_KEY: &str = "t3code:voice-audio-grant:v1";
const CLEANUP_KEY: &str = "t3code:voice-cleanup-grant:v1";

/// One act of consent: a fresh `id` each time, even for the same destination.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioGrant {
    pub id: String,
    pub destination: VoiceTranscriptionDestination,
}

/// `null` (never chosen), `"off"`, or a grant.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum AudioChoice {
    #[default]
    Unset,
    Off,
    Granted(AudioGrant),
}

/// The stored shape, identical to the web's local storage value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum SavedChoice {
    Off(OffLiteral),
    Grant(AudioGrant),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum OffLiteral {
    #[serde(rename = "off")]
    Off,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredChoice {
    Pending {
        pending: AudioGrant,
        previous: Option<SavedChoice>,
    },
    Saved(SavedChoice),
}

fn saved(choice: &AudioChoice) -> Option<SavedChoice> {
    match choice {
        AudioChoice::Unset => None,
        AudioChoice::Off => Some(SavedChoice::Off(OffLiteral::Off)),
        AudioChoice::Granted(grant) => Some(SavedChoice::Grant(grant.clone())),
    }
}

fn active(saved: Option<&SavedChoice>) -> AudioChoice {
    match saved {
        None => AudioChoice::Unset,
        Some(SavedChoice::Off(_)) => AudioChoice::Off,
        Some(SavedChoice::Grant(grant)) => AudioChoice::Granted(grant.clone()),
    }
}

/// `activeChoice`: a pending cloud choice applies only once its save marker exists; a missing
/// marker means the previous choice still applies, and an unreadable one means off.
fn resolve(stored: Option<&StoredChoice>, marker: Result<bool, ()>) -> AudioChoice {
    match stored {
        None => AudioChoice::Unset,
        Some(StoredChoice::Saved(choice)) => active(Some(choice)),
        Some(StoredChoice::Pending { pending, previous }) => match marker {
            Ok(false) => active(previous.as_ref()),
            Ok(true) => AudioChoice::Granted(pending.clone()),
            Err(()) => AudioChoice::Off,
        },
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VoiceConsent {
    pub hydrated: bool,
    pub audio: AudioChoice,
    /// The cleanup grant's id while transcript cleanup is on.
    pub cleanup: Option<String>,
}

impl VoiceConsent {
    pub fn grant(&self) -> Option<&AudioGrant> {
        match &self.audio {
            AudioChoice::Granted(grant) => Some(grant),
            _ => None,
        }
    }
}

fn key(record: impl Into<String>) -> StorageKey {
    StorageKey::new(NAMESPACE, None, record)
}

fn marker_key(id: &str) -> StorageKey {
    key(format!("{AUDIO_KEY}:saved:{id}"))
}

fn encode<T: Serialize>(record: &str, payload: &T) -> Result<Vec<u8>, ClientError> {
    Ok(serde_json::to_vec(&Record::new(
        NAMESPACE, None, record, 1, payload,
    ))?)
}

fn decode<T: serde::de::DeserializeOwned>(record: &str, bytes: &[u8]) -> Option<T> {
    decode_record::<T>(bytes, &key(record), 1)
        .ok()
        .map(|record| record.payload)
}

fn new_id(platform: &dyn Platform) -> Result<String, ClientError> {
    let mut bytes: [u8; 16] = platform
        .random_bytes(16)?
        .try_into()
        .map_err(|_| ClientError::InvalidPayload("random id".into()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// A stored value; `Ok(None)` only when it is truly missing.
async fn read(
    platform: &dyn Platform,
    area: StorageArea,
    key: StorageKey,
) -> Result<Option<Vec<u8>>, ClientError> {
    Ok(platform.get(area, key).await?)
}

/// A pending choice's save marker, as `activeChoice` reads it: missing is `Ok(false)`, the
/// literal `true` is `Ok(true)`, and anything else, or a marker that cannot be read, is `Err`.
async fn read_marker(platform: &dyn Platform, key: StorageKey) -> Result<bool, ()> {
    match platform.get(StorageArea::Ordinary, key.clone()).await {
        Ok(None) => Ok(false),
        Ok(Some(bytes)) => decode_record::<serde_json::Value>(&bytes, &key, 1)
            .ok()
            .filter(|record| record.payload == serde_json::Value::Bool(true))
            .map(|_| true)
            .ok_or(()),
        Err(_) => Err(()),
    }
}

/// Consent the persistence import copied from the web app's local storage (`preferences.web`,
/// under the original keys) or from the mobile app (`voiceGrantStorage.ts`).
mod imported {
    use super::{AUDIO_KEY, AudioGrant, CLEANUP_KEY, SavedChoice, StoredChoice, read, read_marker};
    use crate::{
        ClientError,
        persistence::decode_record,
        platform::{Platform, StorageArea, StorageKey},
    };
    use serde::de::DeserializeOwned;

    const WEB: &str = "preferences.web";

    /// A record's payload, `None` when it is missing or cannot be decoded.
    async fn payload<T: DeserializeOwned>(
        platform: &dyn Platform,
        area: StorageArea,
        key: StorageKey,
    ) -> Result<Option<T>, ClientError> {
        let Some(bytes) = read(platform, area, key.clone()).await? else {
            return Ok(None);
        };
        Ok(decode_record::<T>(&bytes, &key, 1)
            .ok()
            .map(|record| record.payload))
    }

    /// The web choice and its save marker, when the web app stored one.
    pub(super) async fn web_audio(
        platform: &dyn Platform,
    ) -> Result<Option<(Option<StoredChoice>, Result<bool, ()>)>, ClientError> {
        let key = StorageKey::new(WEB, None, AUDIO_KEY);
        let Some(bytes) = read(platform, StorageArea::Ordinary, key.clone()).await? else {
            return Ok(None);
        };
        let stored = decode_record::<Option<StoredChoice>>(&bytes, &key, 1)
            .ok()
            .and_then(|record| record.payload);
        let marker = match &stored {
            Some(StoredChoice::Pending { pending, .. }) => {
                let marker =
                    StorageKey::new(WEB, None, format!("{AUDIO_KEY}:saved:{}", pending.id));
                read_marker(platform, marker).await
            }
            _ => Ok(false),
        };
        Ok(Some((stored, marker)))
    }

    /// `readVoiceGrant`: the grant applies only while the marker file names it. The marker is
    /// read first, so hosts that never imported a mobile app, or cleared its marker, leave the
    /// secure store alone.
    pub(super) async fn mobile_audio(
        platform: &dyn Platform,
    ) -> Result<Option<StoredChoice>, ClientError> {
        let marker: Option<String> = payload(
            platform,
            StorageArea::Ordinary,
            StorageKey::new("voice-grant-marker", None, "mobile"),
        )
        .await?;
        let Some(marker) = marker.filter(|marker| !marker.is_empty()) else {
            return Ok(None);
        };
        let grant = payload::<Option<AudioGrant>>(
            platform,
            StorageArea::Secure,
            StorageKey::new("legacy.mobile-secure", None, "t3code.voice.audio-grant.v1"),
        )
        .await?
        .flatten();
        Ok(grant
            .filter(|grant| grant.id == marker)
            .map(|grant| StoredChoice::Saved(SavedChoice::Grant(grant))))
    }

    pub(super) async fn web_cleanup(
        platform: &dyn Platform,
    ) -> Result<Option<String>, ClientError> {
        Ok(payload::<Option<String>>(
            platform,
            StorageArea::Ordinary,
            StorageKey::new(WEB, None, CLEANUP_KEY),
        )
        .await?
        .flatten())
    }
}

/// The device's voice consent, loaded once and written through this owner only.
pub struct VoiceConsentState {
    current: RefCell<VoiceConsent>,
    stored: RefCell<Option<StoredChoice>>,
    writes: LocalLimiter,
    listeners: RefCell<Vec<mpsc::UnboundedSender<()>>>,
}

impl Default for VoiceConsentState {
    fn default() -> Self {
        Self {
            current: RefCell::default(),
            stored: RefCell::default(),
            writes: LocalLimiter::new(1),
            listeners: RefCell::default(),
        }
    }
}

/// Acknowledges one pending cloud choice once its environment saved the key.
pub struct PendingCloudChoice {
    state: Rc<VoiceConsentState>,
    id: String,
}

impl PendingCloudChoice {
    /// A late answer acknowledges only its own choice, never one made after it.
    pub async fn commit(self, platform: &dyn Platform) -> Result<(), ClientError> {
        let _write = self.state.writes.acquire().await;
        let still_pending = matches!(
            &*self.state.stored.borrow(),
            Some(StoredChoice::Pending { pending, .. }) if pending.id == self.id
        );
        if !still_pending {
            return Ok(());
        }
        platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: marker_key(&self.id),
                    value: Some(encode(&format!("{AUDIO_KEY}:saved:{}", self.id), &true)?),
                }],
            )
            .await?;
        let audio = resolve(self.state.stored.borrow().as_ref(), Ok(true));
        self.state.publish(|consent| consent.audio = audio);
        Ok(())
    }
}

impl VoiceConsentState {
    pub fn snapshot(&self) -> VoiceConsent {
        self.current.borrow().clone()
    }

    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        let (sender, receiver) = mpsc::unbounded();
        self.listeners.borrow_mut().push(sender);
        Box::pin(receiver)
    }

    fn publish(&self, change: impl FnOnce(&mut VoiceConsent)) {
        let changed = {
            let mut current = self.current.borrow_mut();
            let before = current.clone();
            change(&mut current);
            *current != before
        };
        if changed {
            self.listeners
                .borrow_mut()
                .retain(|listener| listener.unbounded_send(()).is_ok());
        }
    }

    /// The audio choice and its save marker. Only a record that is truly missing here lets the
    /// one imported from the web or mobile app apply.
    async fn read_audio(
        platform: &dyn Platform,
    ) -> Result<(Option<StoredChoice>, Result<bool, ()>), ClientError> {
        let Some(bytes) = read(platform, StorageArea::Ordinary, key(AUDIO_KEY)).await? else {
            return match imported::web_audio(platform).await? {
                Some(imported) => Ok(imported),
                None => Ok((imported::mobile_audio(platform).await?, Ok(false))),
            };
        };
        // `readLocalStorageValue`: a value that cannot be decoded counts as never chosen.
        let stored = decode::<StoredChoice>(AUDIO_KEY, &bytes);
        let marker = match &stored {
            Some(StoredChoice::Pending { pending, .. }) => {
                read_marker(platform, marker_key(&pending.id)).await
            }
            _ => Ok(false),
        };
        Ok((stored, marker))
    }

    async fn read_cleanup(platform: &dyn Platform) -> Result<Option<String>, ClientError> {
        match read(platform, StorageArea::Ordinary, key(CLEANUP_KEY)).await? {
            Some(bytes) => Ok(decode::<Option<String>>(CLEANUP_KEY, &bytes).flatten()),
            None => imported::web_cleanup(platform).await,
        }
    }

    /// Reads both grants. Choices stay unset until this finishes. A grant whose storage cannot
    /// be read fails safe: audio is off and cleanup is off until chosen again, no imported grant
    /// applies, and the error is returned.
    pub fn load(
        self: &Rc<Self>,
        platform: Rc<dyn Platform>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let state = self.clone();
        async move {
            let _write = state.writes.acquire().await;
            let platform = platform.as_ref();
            let (stored, audio, audio_read) = match Self::read_audio(platform).await {
                Ok((stored, marker)) => {
                    let audio = resolve(stored.as_ref(), marker);
                    (stored, audio, Ok(()))
                }
                Err(error) => (None, AudioChoice::Off, Err(error)),
            };
            let (cleanup, cleanup_read) = match Self::read_cleanup(platform).await {
                Ok(cleanup) => (cleanup, Ok(())),
                Err(error) => (None, Err(error)),
            };
            *state.stored.borrow_mut() = stored;
            state.publish(|consent| {
                consent.hydrated = true;
                consent.audio = audio;
                consent.cleanup = cleanup;
            });
            audio_read.and(cleanup_read)
        }
        .boxed_local()
    }

    async fn replace(
        &self,
        platform: &dyn Platform,
        next: StoredChoice,
    ) -> Result<(), ClientError> {
        let old_pending = match &*self.stored.borrow() {
            Some(StoredChoice::Pending { pending, .. }) => Some(pending.id.clone()),
            _ => None,
        };
        let mut writes = vec![StorageWrite {
            key: key(AUDIO_KEY),
            value: Some(encode(AUDIO_KEY, &next)?),
        }];
        if let Some(old) = old_pending {
            writes.push(StorageWrite {
                key: marker_key(&old),
                value: None,
            });
        }
        platform.write(StorageArea::Ordinary, writes).await?;
        let audio = resolve(Some(&next), Ok(false));
        *self.stored.borrow_mut() = Some(next);
        self.publish(|consent| consent.audio = audio);
        Ok(())
    }

    /// `chooseAudioDestination`: a new grant for `destination`, or off.
    pub async fn choose_audio_destination(
        &self,
        platform: &dyn Platform,
        destination: Option<VoiceTranscriptionDestination>,
    ) -> Result<(), ClientError> {
        let _write = self.writes.acquire().await;
        let next = match destination {
            Some(destination) => SavedChoice::Grant(AudioGrant {
                id: new_id(platform)?,
                destination,
            }),
            None => SavedChoice::Off(OffLiteral::Off),
        };
        self.replace(platform, StoredChoice::Saved(next)).await
    }

    /// `pendingCloudAudioChoice`: records the choice now, applied only once committed.
    pub async fn pending_cloud(
        self: &Rc<Self>,
        platform: &dyn Platform,
        destination: VoiceTranscriptionDestination,
    ) -> Result<PendingCloudChoice, ClientError> {
        let _write = self.writes.acquire().await;
        let pending = AudioGrant {
            id: new_id(platform)?,
            destination,
        };
        let id = pending.id.clone();
        let previous = saved(&self.current.borrow().audio);
        self.replace(platform, StoredChoice::Pending { pending, previous })
            .await?;
        Ok(PendingCloudChoice {
            state: self.clone(),
            id,
        })
    }

    /// `chooseTranscriptCleanup`.
    pub async fn choose_transcript_cleanup(
        &self,
        platform: &dyn Platform,
        enabled: bool,
    ) -> Result<(), ClientError> {
        let _write = self.writes.acquire().await;
        let grant = if enabled {
            Some(new_id(platform)?)
        } else {
            None
        };
        platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: key(CLEANUP_KEY),
                    value: Some(encode(CLEANUP_KEY, &grant)?),
                }],
            )
            .await?;
        self.publish(|consent| consent.cleanup = grant);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(id: &str) -> AudioGrant {
        AudioGrant {
            id: id.into(),
            destination: serde_json::from_value(
                serde_json::json!({"kind":"environment","environmentId":"env"}),
            )
            .unwrap(),
        }
    }

    #[test]
    fn stored_choice_matches_the_web_shape() {
        let off = StoredChoice::Saved(SavedChoice::Off(OffLiteral::Off));
        assert_eq!(serde_json::to_value(&off).unwrap(), "off");
        let pending = StoredChoice::Pending {
            pending: grant("b"),
            previous: Some(SavedChoice::Grant(grant("a"))),
        };
        let json = serde_json::to_value(&pending).unwrap();
        assert_eq!(json["pending"]["id"], "b");
        assert_eq!(json["previous"]["id"], "a");
        let back: StoredChoice = serde_json::from_value(json).unwrap();
        assert_eq!(back, pending);
        let unset: StoredChoice = serde_json::from_value(serde_json::json!({
            "pending": grant("c"), "previous": null
        }))
        .unwrap();
        assert!(matches!(
            unset,
            StoredChoice::Pending { previous: None, .. }
        ));
    }

    #[test]
    fn a_pending_choice_applies_only_with_its_marker() {
        let pending = StoredChoice::Pending {
            pending: grant("b"),
            previous: Some(SavedChoice::Grant(grant("a"))),
        };
        assert_eq!(
            resolve(Some(&pending), Ok(false)),
            AudioChoice::Granted(grant("a"))
        );
        assert_eq!(
            resolve(Some(&pending), Ok(true)),
            AudioChoice::Granted(grant("b"))
        );
        assert_eq!(resolve(Some(&pending), Err(())), AudioChoice::Off);
        assert_eq!(resolve(None, Ok(false)), AudioChoice::Unset);
    }

    /// `replaceChoice`: replacing a pending choice removes its save marker, so a stale marker can
    /// never apply that grant again.
    #[test]
    fn replacing_a_pending_choice_removes_its_save_marker() {
        use crate::{
            testing::FakePlatform, types::EnvironmentId, voice::settings::fixed_cloud_destination,
        };
        use t3_contracts::settings::VoiceTranscriptionDestinationMember2Provider as Fixed;
        futures::executor::block_on(async {
            use crate::platform::Storage;
            let platform = FakePlatform::default();
            let state = Rc::new(VoiceConsentState::default());
            state.load(Rc::new(platform.clone())).await.unwrap();
            let env = EnvironmentId("env".into());
            let pending = state
                .pending_cloud(&platform, fixed_cloud_destination(env, Fixed::Openai))
                .await
                .unwrap();
            let id = pending.id.clone();
            pending.commit(&platform).await.unwrap();
            let marker = || platform.get(StorageArea::Ordinary, marker_key(&id));
            assert!(marker().await.unwrap().is_some());
            state
                .choose_audio_destination(&platform, None)
                .await
                .unwrap();
            assert_eq!(marker().await.unwrap(), None);
        });
    }

    /// `pendingCloudAudioChoice`'s commit: a late answer never acknowledges a newer choice.
    #[test]
    fn a_late_answer_acknowledges_only_its_own_choice() {
        use crate::{
            testing::FakePlatform, types::EnvironmentId, voice::settings::fixed_cloud_destination,
        };
        use t3_contracts::settings::VoiceTranscriptionDestinationMember2Provider as Fixed;
        futures::executor::block_on(async {
            let platform = FakePlatform::default();
            let state = Rc::new(VoiceConsentState::default());
            state.load(Rc::new(platform.clone())).await.unwrap();
            let env = || EnvironmentId("env".into());
            let older = state
                .pending_cloud(&platform, fixed_cloud_destination(env(), Fixed::Openai))
                .await
                .unwrap();
            let newer_destination = fixed_cloud_destination(env(), Fixed::Xai);
            let newer = state
                .pending_cloud(&platform, newer_destination.clone())
                .await
                .unwrap();
            older.commit(&platform).await.unwrap();
            assert_eq!(state.snapshot().audio, AudioChoice::Unset);
            let reread = Rc::new(VoiceConsentState::default());
            reread.load(Rc::new(platform.clone())).await.unwrap();
            assert_eq!(reread.snapshot().audio, AudioChoice::Unset, "nothing saved");

            newer.commit(&platform).await.unwrap();
            let applied = state.snapshot();
            assert_eq!(
                applied.grant().map(|grant| &grant.destination),
                Some(&newer_destination)
            );
        });
    }
}
