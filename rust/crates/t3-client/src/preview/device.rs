//! Device panel commands and state for one thread.
use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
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

    async fn command<M: t3_contracts::rpc::RpcMethod<Error = WsDeviceTestHostError>>(
        &self,
        access: &DeviceAccess,
        selected: Option<&ThreadKey>,
        scope: AuthEnvironmentScope,
        input: M::Payload,
    ) -> Result<M::Success, ClientError> {
        let endpoint = access.binding.endpoint(
            &self.runtime,
            selected.filter(|thread| *thread == &self.thread),
        )?;
        require_scope::<WsSubscribeDeviceStateRpc>(
            &endpoint,
            AuthEnvironmentScope::OrchestrationRead,
        )?;
        require_scope::<M>(&endpoint, scope)?;
        endpoint.call_typed::<M>(input).await.map_err(command_error)
    }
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
