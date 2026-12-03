//! Device panel commands and state for one thread.
pub mod actions;

use crate::{
    ClientError,
    authorization::Sensitive,
    composition::ClientRuntime,
    device::{DeviceHubAccess, DeviceTarget},
    device_stream::{
        DeviceStream,
        hub_api::{
            AndroidFold, AxTree, FoldPosture, HubError, capture_screenshot, fetch_ax_tree,
            read_android_fold, set_android_fold,
        },
    },
    platform::{HostResource, Platform, PlatformError},
    rpc::{RpcCallError, RpcEndpoint, RpcMethod, SessionEndpoint},
    services::sessions::SessionBoundAction,
    types::ThreadKey,
};
use futures::{StreamExt, stream::LocalBoxStream};
use std::borrow::Cow;
use t3_contracts::{
    auth::AuthEnvironmentScope,
    device::*,
    rpc::*,
    speech::{NonFiniteSpeechNumber, SpeechNumber},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceAccess {
    binding: SessionBoundAction<ThreadKey>,
    pub can_operate: bool,
    pub can_configure: bool,
}

#[derive(Clone)]
pub struct DevicePreview<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    thread: ThreadKey,
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn device_preview(&self, thread: ThreadKey) -> DevicePreview<P> {
        DevicePreview {
            runtime: self.clone(),
            thread,
        }
    }
}

impl<P: Platform + Clone + 'static> DevicePreview<P> {
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.runtime.changes()
    }

    pub fn access(&self) -> Result<DeviceAccess, ClientError> {
        let binding = self
            .runtime
            .bind_action(&self.thread.environment, self.thread.clone())?;
        let endpoint = binding.endpoint(&self.runtime, Some(&self.thread))?;
        require_scope::<WsSubscribeDeviceStateRpc>(
            &endpoint,
            AuthEnvironmentScope::OrchestrationRead,
        )?;
        Ok(DeviceAccess {
            binding,
            can_operate: endpoint.grants_scope(AuthEnvironmentScope::OrchestrationOperate)
                == Some(true),
            can_configure: endpoint.grants_scope(AuthEnvironmentScope::SettingsWrite) == Some(true),
        })
    }

    pub fn is_current(&self, access: &DeviceAccess) -> bool {
        self.access()
            .as_ref()
            .is_ok_and(|current| current == access)
    }

    pub fn state(
        &self,
        access: &DeviceAccess,
    ) -> LocalBoxStream<'static, Result<DeviceServiceState, ClientError>> {
        let endpoint = access.binding.endpoint(&self.runtime, Some(&self.thread));
        let endpoint = match endpoint.and_then(|endpoint| {
            require_scope::<WsSubscribeDeviceStateRpc>(
                &endpoint,
                AuthEnvironmentScope::OrchestrationRead,
            )?;
            Ok(endpoint)
        }) {
            Ok(endpoint) => endpoint,
            Err(error) => return futures::stream::once(async { Err(error) }).boxed_local(),
        };
        let service = self.clone();
        let access = access.clone();
        endpoint
            .subscribe::<WsSubscribeDeviceStateRpc>(Empty {})
            .map(move |result| {
                if !access.binding.is_current(&service.runtime, &service.thread) {
                    return Err(ClientError::SessionChanged);
                }
                require_scope::<WsSubscribeDeviceStateRpc>(
                    &endpoint,
                    AuthEnvironmentScope::OrchestrationRead,
                )?;
                result.map(|mut state| {
                    state
                        .sessions
                        .retain(|session| session.thread_id == service.thread.thread);
                    if let Some(Some(booting)) = &mut state.booting_devices {
                        booting.retain(|device| device.thread_id == service.thread.thread);
                    }
                    state
                })
            })
            .boxed_local()
    }

    pub async fn list(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
    ) -> Result<(), ClientError> {
        self.list_request(access, selected, None).await
    }

    pub async fn retry_host(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        state: &DeviceServiceState,
        host_id: DeviceHostId,
    ) -> Result<(), ClientError> {
        if !can_retry_host(state, &host_id) {
            return Err(ClientError::SessionChanged);
        }
        self.list_request(access, selected, Some(host_id)).await
    }

    async fn list_request(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        retry_host_id: Option<DeviceHostId>,
    ) -> Result<(), ClientError> {
        let scope = if retry_host_id.is_some() {
            AuthEnvironmentScope::OrchestrationOperate
        } else {
            AuthEnvironmentScope::OrchestrationRead
        };
        self.command::<WsDeviceListRpc>(
            access,
            selected,
            scope,
            DeviceListInput {
                update_tool: None,
                inspect_only: None,
                retry_host_id: retry_host_id.map(Some),
            },
        )
        .await
        .map(drop)
    }

    pub async fn configure(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        input: DeviceConfigureInput,
    ) -> Result<(), ClientError> {
        self.command::<WsDeviceConfigureRpc>(
            access,
            selected,
            AuthEnvironmentScope::SettingsWrite,
            input,
        )
        .await
        .map(drop)
    }

    pub async fn open(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        device: DeviceSummary,
    ) -> Result<DeviceSession, ClientError> {
        let session = self
            .command::<WsDeviceOpenRpc>(
                access,
                selected,
                AuthEnvironmentScope::OrchestrationOperate,
                DeviceOpenInput {
                    thread_id: self.thread.thread.clone(),
                    host_id: Some(Some(device.host_id)),
                    device_id: device.id,
                    platform: device.platform,
                    boot: None,
                },
            )
            .await?;
        // Cloud hosts may return a new device ID, but the session must belong to this thread.
        if session.thread_id != self.thread.thread {
            return Err(ClientError::DeliveryUnknown);
        }
        Ok(session)
    }

    pub async fn close(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        session: DeviceSession,
    ) -> Result<(), ClientError> {
        if session.thread_id != self.thread.thread {
            return Err(ClientError::SessionChanged);
        }
        self.command::<WsDeviceCloseRpc>(
            access,
            selected,
            AuthEnvironmentScope::OrchestrationOperate,
            DeviceCloseInput {
                thread_id: session.thread_id,
                host_id: Some(Some(session.host_id)),
                device_id: Some(Some(session.device_id)),
                shutdown: Some(Some(true)),
            },
        )
        .await
    }

    pub async fn shutdown(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        device: DeviceSummary,
    ) -> Result<(), ClientError> {
        self.command::<WsDeviceShutdownRpc>(
            access,
            selected,
            AuthEnvironmentScope::OrchestrationOperate,
            DeviceShutdownInput {
                host_id: Some(Some(device.host_id)),
                device_id: device.id,
                platform: device.platform,
            },
        )
        .await
    }

    /// The hub address and a fresh ticket for one host, for a stream or a one-off hub request.
    /// The ticket belongs to the session that minted it: renew it, never reuse it elsewhere.
    pub async fn hub_access(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        host_id: &DeviceHostId,
    ) -> Result<Sensitive<DeviceHubAccess>, ClientError> {
        let selected = selected.filter(|thread| *thread == &self.thread);
        let endpoint = access.binding.endpoint(&self.runtime, selected)?;
        require_scope::<WsSubscribeDeviceStateRpc>(
            &endpoint,
            AuthEnvironmentScope::OrchestrationRead,
        )?;
        let http = self
            .runtime
            .client(&self.thread.environment)
            .and_then(|client| client.pull_request_http())
            .ok_or(ClientError::Disconnected)?;
        let minted = http.open_device_hub_access(&host_id.0).await;
        // The session may have been replaced, or its grant revoked, while the ticket was minted:
        // the ticket is only handed out under the session and grant that asked for it.
        let endpoint = access.binding.endpoint(&self.runtime, selected)?;
        require_scope::<WsSubscribeDeviceStateRpc>(
            &endpoint,
            AuthEnvironmentScope::OrchestrationRead,
        )?;
        minted.map_err(|_| ClientError::Rejected {
            message: "Device hub access is unavailable. Try again.".into(),
            detail: None,
        })
    }

    /// The live mirror of an open device. A connection that may read but not operate watches only.
    pub fn stream(
        &self,
        access: &DeviceAccess,
        hub: Sensitive<DeviceHubAccess>,
        device: &DeviceSummary,
        serve_sim_only: bool,
    ) -> DeviceStream<P> {
        DeviceStream::new(
            self.runtime.host_platform().clone(),
            DeviceTarget {
                platform: device.platform.clone(),
                device_id: device.id.0.clone(),
                access: hub.into_inner(),
                prefer_mjpeg: false,
                panel_id: None,
                video_only: !access.can_operate,
                serve_sim_only,
            },
        )
    }

    fn hub_target(&self, hub: Sensitive<DeviceHubAccess>, device: &DeviceSummary) -> DeviceTarget {
        DeviceTarget {
            platform: device.platform.clone(),
            device_id: device.id.0.clone(),
            access: hub.into_inner(),
            prefer_mjpeg: false,
            panel_id: None,
            video_only: false,
            serve_sim_only: false,
        }
    }

    /// Captures the device's screen and hands it to the host to save, as `saveScreenshot` does
    /// with a download. Needs the same grant as watching the device.
    pub async fn save_screenshot(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        hub: Sensitive<DeviceHubAccess>,
        device: &DeviceSummary,
    ) -> Result<(), HubError> {
        self.require_session(access, selected, AuthEnvironmentScope::OrchestrationRead)?;
        let platform = self.runtime.host_platform();
        let bytes = capture_screenshot(platform, &self.hub_target(hub, device)).await?;
        let extension = if bytes.starts_with(&[0xFF, 0xD8]) {
            "jpg"
        } else {
            "png"
        };
        let name = format!(
            "{}-{}.{extension}",
            screenshot_stem(&device.name.0),
            platform.now_epoch_ms()
        );
        platform
            .write_resource(
                HostResource {
                    handle: name.clone(),
                    name,
                    mime: if extension == "png" {
                        "image/png"
                    } else {
                        "image/jpeg"
                    }
                    .into(),
                },
                bytes,
            )
            .await
            .map_err(|error| HubError {
                status: None,
                message: match error {
                    PlatformError::Unsupported(_) => {
                        "This device cannot save screenshots. Try again from the web app.".into()
                    }
                    _ => "Screenshot capture failed. Try again.".into(),
                },
            })
    }

    pub async fn android_fold(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        hub: &Sensitive<DeviceHubAccess>,
        device: &DeviceSummary,
    ) -> Result<AndroidFold, HubError> {
        self.require_session(access, selected, AuthEnvironmentScope::OrchestrationRead)?;
        read_android_fold(self.runtime.host_platform(), hub.expose(), &device.id.0).await
    }

    /// The clipboard's plain text for a paste into the device (`onPaste` → `sendText`), cut to
    /// what one paste sends. `None` when the clipboard holds no text or cannot be read.
    pub async fn clipboard_text(&self) -> Option<String> {
        let data = self.runtime.host_platform().clipboard_read().await.ok()?;
        let item = data
            .into_iter()
            .find(|item| item.mime.split(';').next() == Some("text/plain"))?;
        let text = String::from_utf8(item.bytes).ok()?;
        (!text.is_empty()).then(|| crate::device_stream::cut_text(text))
    }

    /// The element frames the accessibility overlay draws. Reading needs the same grant as
    /// watching the device.
    pub async fn ax_tree(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        hub: Sensitive<DeviceHubAccess>,
        device: &DeviceSummary,
    ) -> Result<AxTree, HubError> {
        self.require_session(access, selected, AuthEnvironmentScope::OrchestrationRead)?;
        fetch_ax_tree(self.runtime.host_platform(), &self.hub_target(hub, device)).await
    }

    /// Folding moves the emulator, so the hub requires `orchestration:operate`.
    pub async fn set_android_fold(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        hub: &Sensitive<DeviceHubAccess>,
        device: &DeviceSummary,
        posture: FoldPosture,
    ) -> Result<AndroidFold, HubError> {
        self.require_session(access, selected, AuthEnvironmentScope::OrchestrationOperate)?;
        set_android_fold(
            self.runtime.host_platform(),
            hub.expose(),
            &device.id.0,
            posture,
        )
        .await
    }

    fn require_session(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        scope: AuthEnvironmentScope,
    ) -> Result<(), HubError> {
        let refused = |error: ClientError| HubError {
            status: None,
            message: error.to_string(),
        };
        let endpoint = access
            .binding
            .endpoint(
                &self.runtime,
                selected.filter(|thread| *thread == &self.thread),
            )
            .map_err(refused)?;
        require_scope::<WsSubscribeDeviceStateRpc>(&endpoint, scope).map_err(refused)
    }

    /// A device's settings and foreground app.
    pub async fn detail(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        device: &DeviceSummary,
    ) -> Result<DeviceDetail, ClientError> {
        self.command::<WsDeviceDetailRpc>(
            access,
            selected,
            AuthEnvironmentScope::OrchestrationRead,
            DeviceDetailInput {
                host_id: Some(Some(device.host_id.clone())),
                device_id: device.id.clone(),
            },
        )
        .await
    }

    /// One tool action on a device; the answer is its settings afterwards.
    pub async fn action(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        input: DeviceActionInput,
    ) -> Result<DeviceDetail, ClientError> {
        self.command::<WsDeviceActionRpc>(
            access,
            selected,
            AuthEnvironmentScope::OrchestrationOperate,
            input,
        )
        .await
    }

    async fn command<M: t3_contracts::rpc::RpcMethod<Error = WsDeviceTestHostError>>(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        scope: AuthEnvironmentScope,
        input: M::Payload,
    ) -> Result<M::Success, ClientError> {
        execute_device_command::<M>(
            self.runtime.scheduler(),
            self.thread.environment.clone(),
            || {
                access.binding.endpoint(
                    &self.runtime,
                    selected.filter(|thread| *thread == &self.thread),
                )
            },
            scope,
            input,
        )
        .await
    }
}

pub(crate) async fn execute_device_command<
    M: t3_contracts::rpc::RpcMethod<Error = WsDeviceTestHostError>,
>(
    scheduler: &crate::services::scheduling::CommandScheduler,
    environment: crate::types::EnvironmentId,
    resolve: impl Fn() -> Result<SessionEndpoint, ClientError>,
    scope: AuthEnvironmentScope,
    input: M::Payload,
) -> Result<M::Success, ClientError> {
    let check = || -> Result<SessionEndpoint, ClientError> {
        let endpoint = resolve()?;
        require_scope::<WsSubscribeDeviceStateRpc>(
            &endpoint,
            AuthEnvironmentScope::OrchestrationRead,
        )?;
        require_scope::<M>(&endpoint, scope)?;
        Ok(endpoint)
    };
    check()?;
    let original = serde_json::to_value(&input)?;
    let (lane, mode) = crate::services::policy::command_lane(environment, M::TAG, &original)?;
    let _permit = match mode {
        crate::services::scheduling::Concurrency::Serial => {
            Some(scheduler.serial_permit(lane).await)
        }
        _ => None,
    };
    let endpoint = check()?;
    endpoint.call_typed::<M>(input).await.map_err(command_error)
}

/// `device.name.replace(/[^a-z0-9-]/gi, "-")`: the name as a file name.
fn screenshot_stem(name: &str) -> String {
    name.chars()
        .flat_map(|c| {
            // One dash per UTF-16 unit, as the regular expression replaces them.
            let kept = c.is_ascii_alphanumeric() || c == '-';
            std::iter::repeat_n(
                if kept { c } else { '-' },
                if kept { 1 } else { c.len_utf16() },
            )
        })
        .collect()
}

fn require_scope<M: RpcMethod>(
    endpoint: &SessionEndpoint,
    scope: AuthEnvironmentScope,
) -> Result<(), ClientError> {
    if endpoint.grants_scope(scope) == Some(true) {
        Ok(())
    } else {
        Err(ClientError::PermissionDenied {
            method: M::NAME.into(),
        })
    }
}

fn command_error(error: RpcCallError<WsDeviceTestHostError>) -> ClientError {
    match error {
        RpcCallError::NotSent(_) => ClientError::SessionChanged,
        RpcCallError::Rejected(ref errors) => match errors.first() {
            Some(WsDeviceTestHostError::DeviceError(error)) => ClientError::Rejected {
                message: device_error_message(error),
                detail: None,
            },
            _ => error.into_client_error(),
        },
        _ => ClientError::DeliveryUnknown,
    }
}

fn device_error_message(error: &DeviceError) -> String {
    let platform = |platform: &DevicePlatform| match platform {
        DevicePlatform::Ios => "ios",
        DevicePlatform::Android => "android",
    };
    match error {
        DeviceError::DeviceHostUnavailableError(error) => {
            let label = error
                .host_label
                .as_ref()
                .and_then(Option::as_ref)
                .cloned()
                .unwrap_or_else(|| format!("Device host {}", error.host_id));
            format!("{label} is unavailable: {}", error.reason)
        }
        DeviceError::DevicePlatformUnavailableError(error) => format!(
            "{} devices are unavailable on host {}: {}",
            platform(&error.platform),
            error.host_id,
            error.reason
        ),
        DeviceError::DeviceNotFoundError(error) => format!(
            "Device {} was not found on host {}.",
            error.device_id, error.host_id
        ),
        DeviceError::DeviceBootError(error) => {
            let explanation = match error.reason {
                DeviceBootErrorReason::DiskSpace => {
                    "There is not enough free disk space on its device host."
                }
                DeviceBootErrorReason::Timeout => "The device did not become ready in time.",
                DeviceBootErrorReason::LaunchFailed => "The simulator or emulator could not start.",
            };
            let summary = format!("Device {} failed to boot: {explanation}", error.device_id);
            match error
                .diagnostics
                .as_ref()
                .and_then(Option::as_ref)
                .filter(|details| !details.is_empty())
            {
                Some(details) => format!("{summary}\n\n{details}"),
                None => format!(
                    "{summary} The device host sent no details. Try again or open another device; if it keeps failing, check the device on that host."
                ),
            }
        }
        DeviceError::DeviceOperationError(error) => {
            let explanation = match error.reason {
                DeviceOperationErrorReason::CommandFailed => {
                    Cow::Owned(match error.exit_code.as_ref().and_then(Option::as_ref) {
                        Some(code) => {
                            format!("The device command failed (exit code {}).", exit_code(code))
                        }
                        None => "The device command failed.".into(),
                    })
                }
                DeviceOperationErrorReason::RequestFailed => Cow::Borrowed(
                    "Could not communicate with device support. Try refreshing devices.",
                ),
                DeviceOperationErrorReason::InvalidPayload => {
                    Cow::Borrowed("The device request could not be encoded.")
                }
                DeviceOperationErrorReason::SettingsFailed => {
                    Cow::Borrowed("Could not read or save device settings.")
                }
                DeviceOperationErrorReason::HubRejected => {
                    Cow::Borrowed("The device hub could not complete the request.")
                }
            };
            format!("Device {} failed: {explanation}", error.operation)
        }
        DeviceError::DeviceActionUnavailableError(error) => match error.reason {
            DeviceActionUnavailableErrorReason::HelperMissing => format!(
                "Device {} requires a helper missing from this install. Set up device support again.",
                error.operation
            ),
            DeviceActionUnavailableErrorReason::Unsupported => format!(
                "Device {} is not supported on {}.",
                error.operation,
                platform(&error.platform)
            ),
        },
    }
}

fn exit_code(code: &SpeechNumber) -> Cow<'static, str> {
    match code {
        SpeechNumber::Finite(code) => Cow::Owned(code.to_string()),
        SpeechNumber::NonFinite(NonFiniteSpeechNumber::NaN) => Cow::Borrowed("NaN"),
        SpeechNumber::NonFinite(NonFiniteSpeechNumber::Infinity) => Cow::Borrowed("Infinity"),
        SpeechNumber::NonFinite(NonFiniteSpeechNumber::NegativeInfinity) => {
            Cow::Borrowed("-Infinity")
        }
    }
}

pub fn hosts(state: &DeviceServiceState) -> impl Iterator<Item = &DeviceHostSummary> {
    state
        .hosts
        .iter()
        .chain(
            state
                .eas_hosts
                .as_ref()
                .and_then(Option::as_deref)
                .into_iter()
                .flatten(),
        )
        .chain(
            state
                .simlock_hosts
                .as_ref()
                .and_then(Option::as_deref)
                .into_iter()
                .flatten(),
        )
}

pub fn can_retry_host(state: &DeviceServiceState, host: &DeviceHostId) -> bool {
    state.host_status != DeviceHostStatus::Disabled
        && state.supports_host_retry == Some(Some(true))
        && state
            .host_statuses
            .get(host)
            .is_some_and(|host| host.status == DeviceHostStatus::Failed)
}

pub fn hub_readiness(state: &DeviceServiceState) -> (bool, bool) {
    let statuses = || {
        std::iter::once(&state.host_status)
            .chain(state.host_statuses.values().map(|host| &host.status))
    };
    let ready = statuses().any(|status| *status == DeviceHostStatus::Ready);
    let busy = !ready
        && statuses().any(|status| {
            matches!(
                status,
                DeviceHostStatus::Installing | DeviceHostStatus::Starting
            )
        });
    (ready, busy)
}

pub fn incomplete_listings(
    status: Option<&DeviceHostStatusDetail>,
) -> impl Iterator<Item = DevicePlatform> {
    [DevicePlatform::Ios, DevicePlatform::Android]
        .into_iter()
        .filter(move |platform| {
            status.is_some_and(|status| {
                status.status == DeviceHostStatus::Ready
                    && (status
                        .incomplete_platforms
                        .as_ref()
                        .and_then(Option::as_ref)
                        .is_some_and(|platforms| platforms.contains(platform))
                        || (*platform == DevicePlatform::Android
                            && status.android_discovery_incomplete == Some(Some(true))))
            })
        })
}

pub fn android_discovery_uncertain(state: &DeviceServiceState) -> bool {
    state.host_statuses.values().any(|status| {
        incomplete_listings(Some(status)).any(|platform| platform == DevicePlatform::Android)
    })
}

#[cfg(test)]
#[path = "device_tests.rs"]
mod tests;
