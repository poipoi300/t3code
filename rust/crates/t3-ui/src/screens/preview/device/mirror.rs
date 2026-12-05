//! One device's live mirror for as long as the workspace shows it: the hub ticket, the stream task
//! and the queue the views send input through. Port of `deviceStreamSessionAtom`.

use super::Panel;
use crate::runtime::tasks::watch;
use nsh_core::prelude::*;
use std::time::Duration;
use t3_client::{
    authorization::Sensitive,
    device::DeviceHubAccess,
    device_stream::{
        DecodeFailure, DeviceInput, InputSender, StreamEnd, StreamState, input_channel,
    },
    platform::Platform,
};
use t3_contracts::device::DeviceSummary;

/// A hub that refuses a fresh ticket this many times in a row without a frame is not coming back
/// on its own. The same bound applies, counted apart, to input sockets refused before one lasts.
const MAX_TICKET_RENEWALS: u32 = 3;
const RENEWAL_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub(super) struct Mirror {
    /// `None` until the stream reports, and again after it stops.
    pub state: Signal<Option<StreamState>>,
    /// The hub ticket the current stream uses, for fold and screenshot requests.
    pub hub: Signal<Option<Sensitive<DeviceHubAccess>>>,
    /// Why the stream could not even start (the hub would not give access).
    pub unavailable: Signal<Option<String>>,
    /// The hub kept refusing the input socket, so the mirror only watches until a reconnect.
    pub watch_only: Signal<bool>,
    /// Bump to reconnect.
    pub revision: Signal<u32>,
    sender: Stored<Option<InputSender>>,
    decode_failure: Stored<Option<DecodeFailure>>,
}

impl Mirror {
    fn new() -> Self {
        Self {
            state: signal_with(None, SignalEquals::Never),
            hub: signal_with(None, SignalEquals::Never),
            unavailable: signal(None),
            watch_only: signal(false),
            revision: signal(0),
            sender: stored(None),
            decode_failure: stored(None),
        }
    }

    /// Queues an input. `false` when there is no stream or its queue is full.
    pub fn send(self, input: DeviceInput) -> bool {
        self.sender
            .with(|sender| sender.as_ref().is_some_and(|sender| sender.send(input)))
    }

    /// Reports that the platform image decoder rejected a presented frame.
    pub fn fail_decode(self) {
        self.decode_failure.with(|failure| {
            if let Some(failure) = failure {
                failure.fail();
            }
        });
    }

    pub fn streaming(self) -> bool {
        self.state.with(|state| {
            state
                .as_ref()
                .is_some_and(|state| state.status == t3_client::device::StreamStatus::Streaming)
        })
    }

    pub fn input_connected(self) -> bool {
        self.state
            .with(|state| state.as_ref().is_some_and(|state| state.input.connected))
    }

    pub fn reconnect(self) {
        self.revision.update(|revision| *revision += 1);
    }
}

/// Starts the stream while `active` holds and restarts it on `revision`. The stream, its queue and
/// its ticket end with the owner of the calling effect.
pub(super) fn start<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    access: t3_client::preview::device::DeviceAccess,
    device: DeviceSummary,
    simlock: bool,
    active: impl Fn() -> bool + Copy + 'static,
) -> Mirror {
    let mirror = Mirror::new();
    effect(move || {
        mirror.revision.get();
        if !active() {
            mirror.state.set(None);
            mirror.hub.set(None);
            let _ = mirror.sender.replace(None);
            let _ = mirror.decode_failure.replace(None);
            return;
        }
        let (sender, mut receiver) = input_channel();
        let _ = mirror.sender.replace(Some(sender));
        let _ = mirror.decode_failure.replace(None);
        mirror.state.set(None);
        mirror.unavailable.set(None);
        mirror.watch_only.set(false);
        let access = access.clone();
        let device = device.clone();
        let task = watch(async move {
            let renewals = std::rc::Rc::new(std::cell::Cell::new(0_u32));
            let input_refusals = std::rc::Rc::new(std::cell::Cell::new(0_u32));
            // A ticket the hub still shows the picture under, kept when only the input was refused.
            let mut kept = None;
            loop {
                let selected = untracked(|| panel.selected()).then(|| panel.thread.get());
                let service = panel.service.get();
                let hub = match kept.take() {
                    Some(hub) => hub,
                    None => match service
                        .hub_access(&access, selected.as_ref(), &device.host_id)
                        .await
                    {
                        Ok(hub) => hub,
                        Err(error) => {
                            mirror.unavailable.set(Some(error.to_string()));
                            return;
                        }
                    },
                };
                mirror.hub.set(Some(hub.clone()));
                let mut stream_access = access.clone();
                if untracked(|| mirror.watch_only.get()) {
                    stream_access.can_operate = false;
                }
                let stream = service.stream(&stream_access, hub.clone(), &device, simlock);
                let _ = mirror.decode_failure.replace(Some(stream.decode_failure()));
                let streamed = stream
                    .run(&mut receiver, {
                        let renewals = renewals.clone();
                        let input_refusals = input_refusals.clone();
                        move |state| {
                            // A frame proves the ticket worked: the next refusal starts a new count.
                            if state.has_frame {
                                renewals.set(0);
                            }
                            // Only an input socket that lasted proves the connection may operate:
                            // a hub that refuses by closing the socket it just opened connects
                            // for a moment, and that moment must not restart the count.
                            if state.input.lasted {
                                input_refusals.set(0);
                            }
                            mirror.state.set(Some(state.clone()));
                        }
                    })
                    .await;
                let _ = mirror.decode_failure.replace(None);
                match streamed {
                    StreamEnd::Unauthorized => {
                        renewals.set(renewals.get() + 1);
                        if renewals.get() > MAX_TICKET_RENEWALS {
                            mirror.unavailable.set(Some(
                                "Device hub access was refused. Reconnect to try again.".into(),
                            ));
                            return;
                        }
                        timer(RENEWAL_DELAY).await;
                    }
                    StreamEnd::InputRefused => {
                        input_refusals.set(input_refusals.get() + 1);
                        if input_refusals.get() > MAX_TICKET_RENEWALS {
                            // A new ticket cannot grant a permission the connection lacks: watch on
                            // under this one, without the input socket, until the user reconnects.
                            mirror.watch_only.set(true);
                            kept = Some(hub);
                        } else {
                            timer(RENEWAL_DELAY).await;
                        }
                    }
                    StreamEnd::Failed(_) | StreamEnd::Stopped => return,
                }
            }
        });
        cleanup(move || {
            task.cancel();
            let _ = mirror.sender.try_with(|sender| *sender = None);
            let _ = mirror.decode_failure.try_with(|failure| *failure = None);
        });
    });
    mirror
}
