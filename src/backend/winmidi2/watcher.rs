//! The MIDI 1.0 port list, kept up to date by a `MidiLegacyPortDeviceWatcher`.
//!
//! A full enumeration is a Plug and Play query every time. The watcher does that query once and
//! then keeps its own list current as ports are added, removed and renamed, so listing ports
//! afterward is cheap. One watcher serves the whole process. If it can't be started, or it stops
//! later, the port list comes from a full enumeration instead.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use log::{error, warn};
use windows_core::{IInspectable, Ref, HSTRING};

use super::bindings::Windows::Devices::Midi2::Enumeration::Legacy::{
    MidiLegacyPortDeviceInformation, MidiLegacyPortDeviceInformationAddedEventArgs as Added,
    MidiLegacyPortDeviceInformationRemovedEventArgs as Removed,
    MidiLegacyPortDeviceInformationUpdatedEventArgs as Updated, MidiLegacyPortDeviceWatcher,
};
use super::bindings::Windows::Devices::Midi2::Enumeration::Midi1PortFlow;
use super::bindings::Windows::Foundation::TypedEventHandler;
use crate::ext::{Notifier, PortChange, PortDirection};
use crate::InitError;

/// How long the first call that lists ports waits for the watcher's first enumeration.
const FIRST_ENUMERATION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct RunningWatcher {
    watcher: MidiLegacyPortDeviceWatcher,
    stopped: Arc<AtomicBool>,
}

enum State {
    NotStarted,
    Running(RunningWatcher),
    /// Only an explicit subscription retries startup. Listing ports uses full enumerations.
    Failed,
}

static STATE: Mutex<State> = Mutex::new(State::NotStarted);

type WatcherEvent = TypedEventHandler<MidiLegacyPortDeviceWatcher, IInspectable>;

fn start() -> Option<RunningWatcher> {
    let watcher = match MidiLegacyPortDeviceWatcher::Create() {
        Ok(Some(watcher)) => watcher,
        Ok(None) => {
            warn!("Could not create a MIDI port watcher");
            return None;
        }
        Err(e) => {
            warn!("Could not create a MIDI port watcher: {e:?}");
            return None;
        }
    };

    let (completed_sender, completed) = mpsc::sync_channel::<()>(1);
    let wake = completed_sender.clone();
    let stopped = Arc::new(AtomicBool::new(false));
    let stopped_for_event = stopped.clone();
    let on_stopped = WatcherEvent::new(
        move |_: Ref<'_, MidiLegacyPortDeviceWatcher>, _: Ref<'_, IInspectable>| {
            stopped_for_event.store(true, Ordering::Release);
            let _ = wake.try_send(());
            Ok(())
        },
    );
    if let Err(e) = watcher.Stopped(&on_stopped) {
        warn!("Could not listen for the MIDI port watcher stopping: {e:?}");
        return None;
    }

    let on_completed = WatcherEvent::new(
        move |_: Ref<'_, MidiLegacyPortDeviceWatcher>, _: Ref<'_, IInspectable>| {
            let _ = completed_sender.try_send(());
            Ok(())
        },
    );
    let token = match watcher.EnumerationCompleted(&on_completed) {
        Ok(token) => token,
        Err(e) => {
            warn!("Could not listen for the MIDI port watcher's first enumeration: {e:?}");
            return None;
        }
    };

    watcher.Start();
    let finished = completed.recv_timeout(FIRST_ENUMERATION_TIMEOUT).is_ok();
    let _ = watcher.RemoveEnumerationCompleted(token);
    if stopped.load(Ordering::Acquire) {
        return None;
    }
    if !finished {
        warn!("The MIDI port watcher did not finish its first enumeration in time");
        watcher.Stop();
        return None;
    }

    Some(RunningWatcher { watcher, stopped })
}

/// The running watcher, started first if needed. `None` means use a full enumeration.
fn current(retry: bool) -> Option<RunningWatcher> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match &*state {
        State::Running(running) if !running.stopped.load(Ordering::Acquire) => {
            return Some(running.clone());
        }
        State::Failed if !retry => return None,
        // Not started yet, or stopped since (for example when the MIDI service restarted).
        _ => {}
    }
    *state = match start() {
        Some(running) => State::Running(running),
        None => State::Failed,
    };
    match &*state {
        State::Running(running) => Some(running.clone()),
        _ => None,
    }
}

// Use the device in the event, not a lookup in the live list: on removal the
// port may already be gone. A port is one group and flow, not a UMP endpoint.
fn port_details(
    port: Option<MidiLegacyPortDeviceInformation>,
) -> (Option<String>, Option<PortDirection>) {
    let Some(port) = port else {
        return (None, None);
    };
    let id = String::from_utf16(&port.PortDeviceId())
        .ok()
        .filter(|s| !s.is_empty());
    let direction = match port.Flow() {
        Midi1PortFlow::MidiMessageSource => Some(PortDirection::Input),
        Midi1PortFlow::MidiMessageDestination => Some(PortDirection::Output),
        _ => None,
    };
    (id, direction)
}

// Attach to the same watcher that supplies ports(), after initial enumeration.
// Each subscription owns only its event registrations, never the shared watcher.
pub(crate) struct PortSubscription {
    watcher: MidiLegacyPortDeviceWatcher,
    stopped: i64,
    removed: Option<i64>,
    added: Option<i64>,
    updated: Option<i64>,
}

impl PortSubscription {
    pub(crate) fn new(notify: Notifier) -> Result<Self, InitError> {
        super::ensure_available()?;
        let running = current(true).ok_or(InitError)?;
        let subscription = Self::subscribe(running.watcher, notify).map_err(|_| InitError)?;
        // The service could have stopped between current() and registering Stopped.
        if running.stopped.load(Ordering::Acquire) {
            return Err(InitError);
        }
        Ok(subscription)
    }

    fn subscribe(
        watcher: MidiLegacyPortDeviceWatcher,
        notify: Notifier,
    ) -> windows_core::Result<Self> {
        let stop = notify.clone();
        let stopped = watcher.Stopped(&WatcherEvent::new(move |_, _| {
            stop.stop();
            Ok(())
        }))?;
        let mut subscription = Self {
            watcher,
            stopped,
            removed: None,
            added: None,
            updated: None,
        };
        let watcher = &subscription.watcher;
        let remove = notify.clone();
        subscription.removed = Some(watcher.Removed(&TypedEventHandler::<_, Removed>::new(
            move |_, args| {
                let (id, direction) = port_details(args.as_ref().and_then(Removed::RemovedDevice));
                remove.send(PortChange::Removed { id, direction });
                Ok(())
            },
        ))?);
        let add = notify.clone();
        subscription.added = Some(watcher.Added(&TypedEventHandler::<_, Added>::new(
            move |_, args| {
                let (id, direction) = port_details(args.as_ref().and_then(Added::AddedDevice));
                add.send(PortChange::Added { id, direction });
                Ok(())
            },
        ))?);
        subscription.updated = Some(watcher.Updated(&TypedEventHandler::<_, Updated>::new(
            move |_, args| {
                let (id, direction) = port_details(args.as_ref().and_then(Updated::UpdatedDevice));
                notify.send(PortChange::Changed { id, direction });
                Ok(())
            },
        ))?);
        Ok(subscription)
    }
}

impl Drop for PortSubscription {
    fn drop(&mut self) {
        if let Some(token) = self.updated {
            let _ = self.watcher.RemoveUpdated(token);
        }
        if let Some(token) = self.added {
            let _ = self.watcher.RemoveAdded(token);
        }
        if let Some(token) = self.removed {
            let _ = self.watcher.RemoveRemoved(token);
        }
        let _ = self.watcher.RemoveStopped(self.stopped);
    }
}

/// Every MIDI 1.0 port in one direction, in no particular order.
pub(super) fn ports(
    flow: Midi1PortFlow,
) -> Result<Vec<MidiLegacyPortDeviceInformation>, crate::EnumerationError> {
    let list = match current(false) {
        Some(running) => Ok(running.watcher.GetEnumeratedPortsForFlow(flow)),
        None => MidiLegacyPortDeviceInformation::FindAll2(flow),
    };
    match list {
        Ok(Some(list)) => Ok(list.into_iter().collect()),
        Ok(None) => {
            error!("Listing MIDI ports failed");
            Err(crate::EnumerationError)
        }
        Err(e) => {
            error!("Listing MIDI ports failed: {e:?}");
            Err(crate::EnumerationError)
        }
    }
}

/// The port with this device id, or `None` if it no longer exists.
pub(super) fn find_port(
    port_device_id: &HSTRING,
    flow: Midi1PortFlow,
) -> Option<MidiLegacyPortDeviceInformation> {
    match current(false) {
        Some(running) => {
            let wanted = port_device_id.to_string_lossy();
            running
                .watcher
                .GetEnumeratedPortsForFlow(flow)?
                .into_iter()
                .find(|port| {
                    port.PortDeviceId()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&wanted)
                })
        }
        None => MidiLegacyPortDeviceInformation::CreateFromPortDeviceId(port_device_id)
            .ok()
            .flatten(),
    }
}
