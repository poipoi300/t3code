//! The voice settings page's client service (`VoiceSettingsPanel.tsx`,
//! `CloudVoiceConfiguration.tsx`, `MicrophoneTest.tsx`, `browserMicrophones.ts`,
//! `useVoiceTranscriptionDestination`, and the `voice-input` HTTP calls they make).

use super::{
    VoiceOperation,
    consent::{AudioChoice, PendingCloudChoice, VoiceConsent, VoiceConsentState},
    settings::{
        LoopbackRecorder, LoopbackRecording, configured_secret_sources, destination_cloud_provider,
        destination_environment_id, destination_openrouter_model, microphone_order,
        remember_microphones,
    },
};
use crate::{
    ClientError,
    authorization::AuthorizationError,
    composition::ClientRuntime,
    permissions::{EnvironmentHttpClient, OneShotError},
    platform::{HostMicrophone, MicrophoneError, MimeData, Platform, PlatformEvent},
    services::sessions::SessionBoundAction,
    thread_views::composer::preferences::SettingsHydration,
    types::EnvironmentId,
};
use futures::{
    FutureExt, StreamExt,
    channel::oneshot,
    future::{Either, LocalBoxFuture, select},
    stream::LocalBoxStream,
};
use std::{cell::RefCell, rc::Rc};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    settings::{VoiceMicrophoneEntry, VoiceTranscriptionDestination},
    settings_secret_value::SettingsSecretValue,
    speech::{
        CloudSpeechKeys, CloudSpeechModels, CloudSpeechProvider, EnvironmentSpeechModels,
        EnvironmentSpeechStatus, SpeechAcceleration, SpeechModelUnloadTimeout,
    },
};

/// `MICROPHONE_PERMISSION_ERROR` (`client-runtime/voice-input/controller.ts`).
pub const MICROPHONE_PERMISSION_ERROR: &str = "Microphone access is required for voice input. Allow access in your browser or system settings and try again.";
pub const MICROPHONE_TEST_UNAVAILABLE: &str =
    "Microphone testing is unavailable in this browser. Use HTTPS or the desktop app.";
pub const MICROPHONE_NOT_FOUND: &str = "No microphone found.";
pub const MICROPHONE_ACCESS_FAILED: &str = "Could not access the microphone.";
pub const MICROPHONE_RECORDING_FAILED: &str = "Could not record microphone audio. Try again.";
pub const MICROPHONE_DISCONNECTED: &str = "The microphone disconnected.";
pub const MICROPHONE_NO_AUDIO: &str = "No audio was recorded. Try again.";
pub const MICROPHONE_PLAYBACK_FAILED: &str = "Could not play this recording. Try recording again.";

/// One environment as the voice page sees it (`useEnvironments` plus its scopes).
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceEnvironment {
    pub id: EnvironmentId,
    pub label: String,
    /// Its server config arrived, so its capabilities are known.
    pub configured: bool,
    pub voice_transcription: bool,
    pub cloud_voice_transcription: bool,
    /// A live, authorized session with an HTTP route.
    pub connected: bool,
    pub can_operate: bool,
    pub can_manage: bool,
    pub can_read_files: bool,
    /// The environment's 1Password sources, when it accepts secret references.
    pub secret_sources: Vec<(String, String)>,
    /// The saved credential per provider: references are shown, literal keys never are.
    pub saved_references: Vec<(
        CloudSpeechProvider,
        t3_contracts::secret_reference::SecretReference,
    )>,
}

/// `useVoiceTranscriptionDestination`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VoiceDestination {
    pub hydrated: bool,
    pub environment_id: Option<EnvironmentId>,
    pub cloud_provider: Option<CloudSpeechProvider>,
    pub cloud_model: Option<String>,
    pub grant_id: Option<String>,
    /// Transcribes on the environment itself, which can do it and allows this device to.
    pub prepared: bool,
}

/// A write bound to the session that was live when the user opened the control.
#[derive(Clone)]
pub struct VoiceBinding {
    action: SessionBoundAction<()>,
    environment: EnvironmentId,
}

impl VoiceBinding {
    pub fn environment(&self) -> &EnvironmentId {
        &self.environment
    }
}

/// The answer a one-shot voice route declares on success.
enum Declared {
    NoContent,
    Models,
    Status,
}

/// The environment-side model changes on the Models and Advanced rows.
#[derive(Clone, Debug, PartialEq)]
pub enum SpeechModelChange {
    Download(String),
    Select(String),
    CancelDownload(String),
    Remove(String),
    Link(String),
    Acceleration(SpeechAcceleration),
    UnloadTimeout(SpeechModelUnloadTimeout),
}

/// Why the microphone test stopped without a recording, worded as `MicrophoneTest.tsx` words it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrophoneTestError(pub &'static str);

/// How the microphone test ended.
#[derive(Clone, Debug, PartialEq)]
pub struct MicrophoneTestResult {
    pub recording: Option<LoopbackRecording>,
    /// Shown even when a recording exists (the input ended on its own).
    pub error: Option<&'static str>,
}

#[derive(Clone)]
pub struct VoiceSettingsService<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    consent: Rc<VoiceConsentState>,
    microphones: Rc<Microphones>,
}

fn query_error(error: AuthorizationError) -> ClientError {
    match error {
        AuthorizationError::SessionChanged | AuthorizationError::SessionPending => {
            ClientError::SessionChanged
        }
        AuthorizationError::Remote { details, status } => ClientError::Rejected {
            message: serde_json::to_value(details.expose().as_ref())
                .ok()
                .and_then(|value| value.get("message")?.as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("environment rejected the request (HTTP {status})")),
            detail: None,
        },
        error => ClientError::Rejected {
            message: error.to_string(),
            detail: None,
        },
    }
}

fn write_error(error: OneShotError) -> ClientError {
    match error {
        OneShotError::NotSent => ClientError::SessionChanged,
        OneShotError::DeliveryUnknown => ClientError::DeliveryUnknown,
        OneShotError::Rejected { status, message } => ClientError::Rejected {
            message: message
                .unwrap_or_else(|| format!("environment rejected the request (HTTP {status})")),
            detail: None,
        },
    }
}

fn open_error(error: MicrophoneError) -> MicrophoneTestError {
    MicrophoneTestError(match error {
        MicrophoneError::Unsupported => MICROPHONE_TEST_UNAVAILABLE,
        MicrophoneError::Denied => MICROPHONE_PERMISSION_ERROR,
        MicrophoneError::NotFound => MICROPHONE_NOT_FOUND,
        // Host messages can name devices; the page shows the generic sentence.
        MicrophoneError::Failed(_) => MICROPHONE_ACCESS_FAILED,
    })
}

fn credential_reference(
    value: &SettingsSecretValue,
) -> Option<t3_contracts::secret_reference::SecretReference> {
    match value {
        SettingsSecretValue::Reference(reference) => Some(reference.clone()),
        SettingsSecretValue::Literal(_) => None,
    }
}

/// The audio inputs from the last enumeration, and who hears when that list changes.
#[derive(Default)]
pub struct Microphones {
    devices: RefCell<Vec<HostMicrophone>>,
    listeners: RefCell<Vec<futures::channel::mpsc::UnboundedSender<()>>>,
}

impl Microphones {
    fn changes(&self) -> LocalBoxStream<'static, ()> {
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        self.listeners.borrow_mut().push(sender);
        receiver.boxed_local()
    }

    /// Stores a new enumeration and announces it when it differs, even if the saved order
    /// stays the same (an unplugged input changes only "Not connected").
    fn replace(&self, devices: Vec<HostMicrophone>) {
        if *self.devices.borrow() == devices {
            return;
        }
        *self.devices.borrow_mut() = devices;
        self.listeners
            .borrow_mut()
            .retain(|listener| listener.unbounded_send(()).is_ok());
    }
}

impl<P: Platform + Clone + 'static> VoiceSettingsService<P> {
    pub(crate) fn new(
        runtime: ClientRuntime<P>,
        consent: Rc<VoiceConsentState>,
        microphones: Rc<Microphones>,
    ) -> Self {
        Self {
            runtime,
            consent,
            microphones,
        }
    }

    /// Environments, consent, client settings or audio inputs may have changed.
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        let devices = self
            .runtime
            .platform()
            .events()
            .filter_map(|event| async move {
                matches!(event, PlatformEvent::AudioDevicesChanged).then_some(())
            });
        futures::stream::select_all([
            self.consent.changes(),
            self.runtime.changes(),
            self.runtime.composer_preferences().changes(),
            devices.boxed_local(),
            self.microphones.changes(),
        ])
        .boxed_local()
    }

    /// Audio input changes alone, to enumerate again (`devicechange`).
    pub fn device_changes(&self) -> LocalBoxStream<'static, ()> {
        self.runtime
            .platform()
            .events()
            .filter_map(|event| async move {
                matches!(event, PlatformEvent::AudioDevicesChanged).then_some(())
            })
            .boxed_local()
    }

    pub fn load_consent(&self) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        if self.consent.snapshot().hydrated {
            return async { Ok(()) }.boxed_local();
        }
        self.consent
            .load(Rc::new(self.runtime.platform().clone()) as Rc<dyn Platform>)
    }

    pub fn consent(&self) -> VoiceConsent {
        self.consent.snapshot()
    }

    pub fn environments(&self) -> Vec<VoiceEnvironment> {
        let snapshot = self.runtime.store().snapshot();
        self.runtime
            .environments()
            .into_iter()
            .map(|entry| {
                let config = snapshot
                    .environments
                    .get(&entry.id)
                    .and_then(|state| state.config.clone());
                let client = self.runtime.client(&entry.id);
                let session = client
                    .as_ref()
                    .and_then(|client| client.session())
                    .filter(|session| session.is_active());
                let connected =
                    session.is_some() && client.as_ref().is_some_and(|c| c.voice_http().is_some());
                let grants = |scope| {
                    session
                        .as_ref()
                        .is_some_and(|session| session.grants_scope(scope) == Some(true))
                };
                let capabilities = config.as_ref().map(|c| &c.environment.capabilities);
                let credentials = config
                    .as_ref()
                    .map(|c| &c.settings.cloud_speech_credentials);
                VoiceEnvironment {
                    configured: config.is_some(),
                    voice_transcription: capabilities
                        .is_some_and(|c| c.voice_transcription == Some(true)),
                    cloud_voice_transcription: capabilities
                        .is_some_and(|c| c.cloud_voice_transcription == Some(true)),
                    connected,
                    can_operate: grants(AuthEnvironmentScope::OrchestrationOperate),
                    can_manage: grants(AuthEnvironmentScope::SettingsWrite),
                    can_read_files: grants(AuthEnvironmentScope::FilesystemRead),
                    secret_sources: config
                        .as_deref()
                        .map(configured_secret_sources)
                        .unwrap_or_default(),
                    saved_references: credentials
                        .map(|credentials| {
                            [
                                (CloudSpeechProvider::Openai, &credentials.openai),
                                (CloudSpeechProvider::Xai, &credentials.xai),
                                (CloudSpeechProvider::Openrouter, &credentials.openrouter),
                            ]
                            .into_iter()
                            .filter_map(|(provider, value)| {
                                Some((provider, credential_reference(value)?))
                            })
                            .collect()
                        })
                        .unwrap_or_default(),
                    id: entry.id,
                    label: entry.label,
                }
            })
            .collect()
    }

    pub fn client_settings_hydrated(&self) -> bool {
        self.runtime.composer_preferences().hydration() == SettingsHydration::Ready
    }

    /// `useVoiceTranscriptionDestination`.
    pub fn destination(&self) -> VoiceDestination {
        let consent = self.consent.snapshot();
        let hydrated = self.client_settings_hydrated() && consent.hydrated;
        let grant = consent.grant().filter(|_| hydrated);
        let Some(grant) = grant else {
            return VoiceDestination {
                hydrated,
                ..VoiceDestination::default()
            };
        };
        let environment_id = destination_environment_id(&grant.destination).clone();
        let cloud_provider = destination_cloud_provider(&grant.destination);
        let environment = self
            .environments()
            .into_iter()
            .find(|environment| environment.id == environment_id);
        let supported = environment.as_ref().is_some_and(|environment| {
            if cloud_provider.is_some() {
                environment.cloud_voice_transcription
            } else {
                environment.voice_transcription
            }
        });
        VoiceDestination {
            hydrated,
            prepared: supported
                && environment
                    .as_ref()
                    .is_some_and(|environment| environment.connected && environment.can_operate),
            cloud_model: destination_openrouter_model(&grant.destination).map(str::to_owned),
            grant_id: Some(grant.id.clone()),
            environment_id: Some(environment_id),
            cloud_provider,
        }
    }

    /// `chooseAudioDestination`.
    pub fn choose_audio_destination(
        &self,
        destination: Option<VoiceTranscriptionDestination>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let consent = self.consent.clone();
        let platform = self.runtime.platform().clone();
        async move {
            consent
                .choose_audio_destination(&platform, destination)
                .await
        }
        .boxed_local()
    }

    /// `chooseTranscriptCleanup`.
    pub fn choose_transcript_cleanup(
        &self,
        enabled: bool,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let consent = self.consent.clone();
        let platform = self.runtime.platform().clone();
        async move { consent.choose_transcript_cleanup(&platform, enabled).await }.boxed_local()
    }

    fn read_http(
        &self,
        environment: &EnvironmentId,
        scope: AuthEnvironmentScope,
    ) -> Result<EnvironmentHttpClient, ClientError> {
        let client = self
            .runtime
            .client(environment)
            .ok_or(ClientError::Disconnected)?;
        let session = client
            .session()
            .filter(|session| session.is_active())
            .ok_or(ClientError::Disconnected)?;
        if session.grants_scope(scope) != Some(true) {
            return Err(ClientError::PermissionDenied {
                method: "voice".into(),
            });
        }
        client.voice_http().ok_or(ClientError::Disconnected)
    }

    fn get<T: serde::de::DeserializeOwned + 'static>(
        &self,
        environment: &EnvironmentId,
        scope: AuthEnvironmentScope,
        operation: VoiceOperation,
    ) -> LocalBoxFuture<'static, Result<T, ClientError>> {
        let http = self.read_http(environment, scope);
        async move {
            let plan = operation.request(false)?;
            http?
                .get_with_query::<T>(&plan.path, plan.timeout_ms)
                .await
                .map(crate::authorization::Sensitive::into_inner)
                .map_err(query_error)
        }
        .boxed_local()
    }

    /// `getCloudSpeechKeys`: which providers have a saved key, never the keys.
    pub fn cloud_keys(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxFuture<'static, Result<CloudSpeechKeys, ClientError>> {
        self.get(
            environment,
            AuthEnvironmentScope::OrchestrationOperate,
            VoiceOperation::CloudKeys,
        )
    }

    /// `getCloudSpeechModels`: OpenRouter's transcription models.
    pub fn cloud_models(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxFuture<'static, Result<CloudSpeechModels, ClientError>> {
        self.get(
            environment,
            AuthEnvironmentScope::OrchestrationOperate,
            VoiceOperation::CloudModels,
        )
    }

    /// `getEnvironmentSpeechStatus` and `getEnvironmentSpeechModels` together.
    pub fn speech_catalog(
        &self,
        environment: &EnvironmentId,
        benchmarks: bool,
    ) -> LocalBoxFuture<
        'static,
        Result<(EnvironmentSpeechStatus, EnvironmentSpeechModels), ClientError>,
    > {
        let status = self.get::<EnvironmentSpeechStatus>(
            environment,
            AuthEnvironmentScope::OrchestrationOperate,
            VoiceOperation::Status,
        );
        let models = self.get::<EnvironmentSpeechModels>(
            environment,
            AuthEnvironmentScope::OrchestrationOperate,
            VoiceOperation::Models { benchmarks },
        );
        async move {
            let (status, models) = futures::join!(status, models);
            Ok((status?, models?))
        }
        .boxed_local()
    }

    /// Binds writes to `environment`'s live session.
    pub fn bind(&self, environment: &EnvironmentId) -> Result<VoiceBinding, ClientError> {
        Ok(VoiceBinding {
            action: self.runtime.bind_action(environment, ())?,
            environment: environment.clone(),
        })
    }

    /// Sends `operation` once on the bound session, which must grant every scope in `scopes`.
    fn post(
        &self,
        binding: &VoiceBinding,
        scopes: &'static [AuthEnvironmentScope],
        operation: VoiceOperation,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let runtime = self.runtime.clone();
        let binding = binding.clone();
        async move {
            let session = binding.action.endpoint(&runtime, Some(&()))?;
            if !scopes
                .iter()
                .all(|scope| session.grants_scope(*scope) == Some(true))
            {
                return Err(ClientError::PermissionDenied {
                    method: "voice".into(),
                });
            }
            let http = runtime
                .client(&binding.environment)
                .and_then(|client| client.voice_http())
                .ok_or(ClientError::SessionChanged)?;
            // `EnvironmentVoiceHttpApi`'s declared success for each route.
            let (success, answer) = match &operation {
                VoiceOperation::SetCloudKey { .. } => (204, Declared::NoContent),
                VoiceOperation::Acceleration(_) | VoiceOperation::UnloadTimeout(_) => {
                    (200, Declared::Status)
                }
                _ => (200, Declared::Models),
            };
            let plan = operation.request(false)?;
            let still_bound = || binding.action.check(&runtime, Some(&())).is_ok();
            let (path, body, timeout) = (&plan.path, plan.body, plan.timeout_ms);
            match answer {
                Declared::NoContent => http
                    .post_once::<()>(path, body, timeout, success, still_bound)
                    .await
                    .map(drop),
                Declared::Models => http
                    .post_once::<EnvironmentSpeechModels>(path, body, timeout, success, still_bound)
                    .await
                    .map(drop),
                Declared::Status => http
                    .post_once::<EnvironmentSpeechStatus>(path, body, timeout, success, still_bound)
                    .await
                    .map(drop),
            }
            .map_err(write_error)
        }
        .boxed_local()
    }

    /// `setCloudSpeechKey`, then (`thenEnable`) the pending cloud choice it was saved for. A
    /// failed or unanswered save leaves the previous choice in effect.
    pub fn set_cloud_key(
        &self,
        binding: &VoiceBinding,
        provider: CloudSpeechProvider,
        key: Option<SettingsSecretValue>,
        then_enable: Option<VoiceTranscriptionDestination>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let consent = self.consent.clone();
        let platform = self.runtime.platform().clone();
        let post = self.post(
            binding,
            &[AuthEnvironmentScope::SettingsWrite],
            VoiceOperation::SetCloudKey { provider, key },
        );
        async move {
            let pending: Option<PendingCloudChoice> = match then_enable {
                Some(destination) => Some(consent.pending_cloud(&platform, destination).await?),
                None => None,
            };
            post.await?;
            if let Some(pending) = pending {
                pending.commit(&platform).await?;
            }
            Ok(())
        }
        .boxed_local()
    }

    pub fn change_model(
        &self,
        binding: &VoiceBinding,
        change: SpeechModelChange,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        const MANAGE: &[AuthEnvironmentScope] = &[AuthEnvironmentScope::SettingsWrite];
        const LINK: &[AuthEnvironmentScope] = &[
            AuthEnvironmentScope::SettingsWrite,
            AuthEnvironmentScope::FilesystemRead,
        ];
        let (scopes, operation) = match change {
            SpeechModelChange::Download(id) => (MANAGE, VoiceOperation::DownloadModel(id)),
            SpeechModelChange::Select(id) => (MANAGE, VoiceOperation::SelectModel(id)),
            SpeechModelChange::CancelDownload(id) => (MANAGE, VoiceOperation::CancelDownload(id)),
            SpeechModelChange::Remove(id) => (MANAGE, VoiceOperation::RemoveModel(id)),
            SpeechModelChange::Link(path) => {
                let path = t3_contracts::wire::trim_js(&path).to_owned();
                if path.is_empty() {
                    return async {
                        Err(ClientError::InvalidPayload("model path is empty".into()))
                    }
                    .boxed_local();
                }
                (LINK, VoiceOperation::LinkModels(path))
            }
            SpeechModelChange::Acceleration(value) => (MANAGE, VoiceOperation::Acceleration(value)),
            SpeechModelChange::UnloadTimeout(value) => {
                (MANAGE, VoiceOperation::UnloadTimeout(value))
            }
        };
        self.post(binding, scopes, operation)
    }

    /// The audio inputs from the last enumeration.
    pub fn microphones(&self) -> Vec<HostMicrophone> {
        self.microphones.devices.borrow().clone()
    }

    pub fn microphone_order(&self) -> Vec<VoiceMicrophoneEntry> {
        microphone_order(&self.runtime.composer_preferences().snapshot())
    }

    /// `refreshMicrophones`: lists inputs without asking for access, and remembers newly
    /// labelled ones (labels exist only after access was granted).
    pub fn refresh_microphones(&self) -> LocalBoxFuture<'static, ()> {
        let platform = self.runtime.platform().clone();
        let microphones = self.microphones.clone();
        let this = self.clone();
        async move {
            let devices = platform.enumerate_microphones().await.unwrap_or_default();
            microphones.replace(devices.clone());
            let _ = this
                .update_microphone_order(move |order| remember_microphones(order, &devices))
                .await;
        }
        .boxed_local()
    }

    /// `updateMicrophoneOrder`: skipped before client settings load, so defaults never
    /// replace a saved order.
    pub fn update_microphone_order(
        &self,
        change: impl FnOnce(&[VoiceMicrophoneEntry]) -> Vec<VoiceMicrophoneEntry> + 'static,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let preferences = self.runtime.composer_preferences();
        // Decided when asked, as the web does: a change requested before the saved settings
        // loaded never applies to defaults, even if they load before it runs.
        if preferences.hydration() != SettingsHydration::Ready {
            return async { Ok(()) }.boxed_local();
        }
        let known = microphone_order(&preferences.snapshot());
        let next = change(&known);
        async move {
            if next == known {
                return Ok(());
            }
            preferences
                .update(move |settings| settings.voice_microphones = next)
                .await
        }
        .boxed_local()
    }

    /// Records up to ten seconds from `device_id` (empty: the system default) for playback on
    /// this device; nothing is sent anywhere. Opening asks for access, so call this only from
    /// the user's Record action. `on_level` gets the meter level and recorded seconds at most
    /// once per chunk. `stop` (fired or dropped) ends the recording early, or abandons the open
    /// with an empty result before the device opens; dropping the future cancels it, and the
    /// host releases the device when the capture is dropped.
    pub fn record_microphone_test(
        &self,
        device_id: String,
        stop: oneshot::Receiver<()>,
        mut on_level: impl FnMut(f32, f64) + 'static,
    ) -> LocalBoxFuture<'static, Result<MicrophoneTestResult, MicrophoneTestError>> {
        let platform = self.runtime.platform().clone();
        let this = self.clone();
        async move {
            let mut stop = stop;
            // Cancelled while the host opens it (or the test went away): the open is dropped,
            // so the device is never opened for a test nobody watches.
            // `stop` is polled first: a stop that came with the device or a chunk wins.
            let mut capture = match select(&mut stop, platform.open_microphone(device_id)).await {
                Either::Right((opened, _)) => opened.map_err(open_error)?,
                Either::Left(_) => {
                    return Ok(MicrophoneTestResult {
                        recording: None,
                        error: None,
                    });
                }
            };
            // Labels and device ids become readable once access is granted.
            this.refresh_microphones().await;
            let Some(mut recorder) = LoopbackRecorder::new(capture.sample_rate()) else {
                capture.stop().await;
                return Err(MicrophoneTestError(MICROPHONE_RECORDING_FAILED));
            };
            let mut ended = None;
            loop {
                let next = match select(&mut stop, capture.next_chunk()).await {
                    Either::Right((next, _)) => next,
                    Either::Left(_) => break,
                };
                match next {
                    Ok(Some(chunk)) => {
                        let (level, full) = recorder.push(&chunk);
                        if let Some(level) = level {
                            on_level(level, recorder.elapsed_seconds());
                        }
                        if full {
                            break;
                        }
                    }
                    Ok(None) => {
                        ended = Some(MICROPHONE_DISCONNECTED);
                        break;
                    }
                    Err(_) => {
                        capture.stop().await;
                        return Err(MicrophoneTestError(MICROPHONE_RECORDING_FAILED));
                    }
                }
            }
            capture.stop().await;
            match recorder.finish() {
                Some(recording) => Ok(MicrophoneTestResult {
                    recording: Some(recording),
                    error: ended,
                }),
                None => Err(MicrophoneTestError(MICROPHONE_NO_AUDIO)),
            }
        }
        .boxed_local()
    }

    pub fn play_recording(&self, wav: Vec<u8>) -> LocalBoxFuture<'static, Result<(), ()>> {
        let platform = self.runtime.platform().clone();
        async move {
            platform
                .play_audio(MimeData {
                    mime: "audio/wav".into(),
                    bytes: wav,
                })
                .await
                .map_err(drop)
        }
        .boxed_local()
    }

    /// Stops this device's playback. It runs on the client, so a page that is going away
    /// can still stop what it started.
    pub fn stop_playback(&self) {
        let platform = self.runtime.platform().clone();
        let _ = self.runtime.spawn(
            async move {
                let _ = platform.stop_audio().await;
            }
            .boxed_local(),
        );
    }
}

/// Whether the active choice is a cloud provider on `environment`.
pub fn is_active_cloud(
    consent: &VoiceConsent,
    environment: &EnvironmentId,
    provider: &CloudSpeechProvider,
) -> bool {
    match &consent.audio {
        AudioChoice::Granted(grant) => {
            destination_environment_id(&grant.destination) == environment
                && destination_cloud_provider(&grant.destination).as_ref() == Some(provider)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsent_writes_read_as_a_changed_session_and_lost_ones_as_unknown() {
        assert!(matches!(
            write_error(OneShotError::NotSent),
            ClientError::SessionChanged
        ));
        assert_eq!(
            write_error(OneShotError::NotSent).to_string(),
            "Connection or selection changed. Review and try again."
        );
        assert_eq!(
            write_error(OneShotError::DeliveryUnknown).to_string(),
            "Connection lost. The change may not have applied."
        );
        assert_eq!(
            write_error(OneShotError::Rejected {
                status: 500,
                message: None
            })
            .to_string(),
            "environment rejected the request (HTTP 500)"
        );
    }
}
