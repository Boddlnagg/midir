use std::sync::{Arc, Mutex};

use windows::core::{IInspectable, Result, HSTRING};
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
use windows::Devices::Midi::{MidiInPort, MidiOutPort};
use windows::Foundation::TypedEventHandler;

use crate::ext::{Notifier, PortChange, PortDirection};
use crate::InitError;

// Watch the same selectors as port enumeration. Losing either direction
// stops the subscription instead of silently presenting a partial view.
type SharedNotifier = Arc<Mutex<Option<Notifier>>>;
type StatusHandler = TypedEventHandler<DeviceWatcher, IInspectable>;

pub(crate) struct PortSubscription {
    _input: Watch,
    _output: Watch,
}

impl PortSubscription {
    pub(crate) fn new(notify: Notifier) -> std::result::Result<Self, InitError> {
        let sender = Arc::new(Mutex::new(Some(notify)));
        let input = MidiInPort::GetDeviceSelector().map_err(|_| InitError)?;
        let output = MidiOutPort::GetDeviceSelector().map_err(|_| InitError)?;
        Ok(Self {
            _input: Watch::start(&input, PortDirection::Input, sender.clone())
                .map_err(|_| InitError)?,
            _output: Watch::start(&output, PortDirection::Output, sender).map_err(|_| InitError)?,
        })
    }
}

fn send(sender: &SharedNotifier, change: PortChange) {
    if let Some(notify) = sender.lock().unwrap().as_ref() {
        notify.send(change);
    }
}

fn port_change(
    id: Option<Result<HSTRING>>,
    change: impl FnOnce(String) -> PortChange,
) -> PortChange {
    match id {
        Some(Ok(id)) if !id.is_empty() => change(id.to_string_lossy()),
        _ => PortChange::Overflow,
    }
}

struct Watch {
    device: DeviceWatcher,
    added: i64,
    removed: i64,
    updated: i64,
    completed: i64,
    stopped: i64,
}

impl Watch {
    fn start(selector: &HSTRING, direction: PortDirection, sender: SharedNotifier) -> Result<Self> {
        let device = DeviceInformation::CreateWatcherAqsFilter(selector)?;
        let add = sender.clone();
        let added = device.Added(&TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(
            move |_, args| {
                let change = port_change(args.as_ref().map(DeviceInformation::Id), |id| {
                    PortChange::Added {
                        id,
                        direction: Some(direction),
                    }
                });
                send(&add, change);
                Ok(())
            },
        ))?;
        type UpdateHandler = TypedEventHandler<DeviceWatcher, DeviceInformationUpdate>;
        let remove = sender.clone();
        let removed = device.Removed(&UpdateHandler::new(move |_, args| {
            let change = port_change(args.as_ref().map(DeviceInformationUpdate::Id), |id| {
                PortChange::Removed {
                    id,
                    direction: Some(direction),
                }
            });
            send(&remove, change);
            Ok(())
        }))?;
        let update = sender.clone();
        let updated = device.Updated(&UpdateHandler::new(move |_, args| {
            let change = port_change(args.as_ref().map(DeviceInformationUpdate::Id), |id| {
                PortChange::Changed {
                    id,
                    direction: Some(direction),
                }
            });
            send(&update, change);
            Ok(())
        }))?;
        // An empty initial enumeration sends no Added events.
        let complete = sender.clone();
        let completed = device.EnumerationCompleted(&StatusHandler::new(move |_, _| {
            send(&complete, PortChange::Rescan);
            Ok(())
        }))?;
        let stopped = device.Stopped(&StatusHandler::new(move |_, _| {
            sender.lock().unwrap().take();
            Ok(())
        }))?;
        device.Start()?;
        Ok(Self {
            device,
            added,
            removed,
            updated,
            completed,
            stopped,
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.device.RemoveAdded(self.added);
        let _ = self.device.RemoveRemoved(self.removed);
        let _ = self.device.RemoveUpdated(self.updated);
        let _ = self.device.RemoveEnumerationCompleted(self.completed);
        let _ = self.device.RemoveStopped(self.stopped);
        let _ = self.device.Stop();
    }
}
