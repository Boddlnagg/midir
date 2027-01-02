use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::core::{IInspectable, Result, HSTRING};
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
use windows::Devices::Midi::{MidiInPort, MidiOutPort};
use windows::Foundation::TypedEventHandler;

use crate::ext::{Notifier, PortChange, PortDirection};
use crate::InitError;

// Watch the same selectors as port enumeration. Losing either direction
// stops the subscription instead of silently presenting a partial view.
struct State {
    input_ready: bool,
    output_ready: bool,
    notify: Option<Notifier>,
}

impl State {
    fn ready(&self) -> bool {
        self.input_ready && self.output_ready
    }
}

type SharedNotifier = Arc<(Mutex<State>, Condvar)>;
type StatusHandler = TypedEventHandler<DeviceWatcher, IInspectable>;

pub(crate) struct PortSubscription {
    _input: Watch,
    _output: Watch,
}

impl PortSubscription {
    pub(crate) fn new(notify: Notifier) -> std::result::Result<Self, InitError> {
        let sender = Arc::new((
            Mutex::new(State {
                input_ready: false,
                output_ready: false,
                notify: Some(notify),
            }),
            Condvar::new(),
        ));
        let input = MidiInPort::GetDeviceSelector().map_err(|_| InitError)?;
        let output = MidiOutPort::GetDeviceSelector().map_err(|_| InitError)?;
        let subscription = Self {
            _input: Watch::start(&input, PortDirection::Input, sender.clone())
                .map_err(|_| InitError)?,
            _output: Watch::start(&output, PortDirection::Output, sender.clone())
                .map_err(|_| InitError)?,
        };
        // A separate FindAllAsync snapshot could otherwise include a port that
        // disappears before its watcher discovers it, with no removal to follow.
        let (state, ready) = &*sender;
        let (state, _) = ready
            .wait_timeout_while(state.lock().unwrap(), Duration::from_secs(10), |s| {
                s.notify.is_some() && !s.ready()
            })
            .unwrap();
        if state.notify.is_none() || !state.ready() {
            return Err(InitError);
        }
        Ok(subscription)
    }
}

fn send(sender: &SharedNotifier, change: PortChange) {
    let state = sender.0.lock().unwrap();
    if state.ready() {
        if let Some(notify) = &state.notify {
            notify.send(change);
        }
    }
}

fn port_id(id: Option<Result<HSTRING>>) -> Option<String> {
    let id = id?.ok()?;
    String::from_utf16(&id).ok().filter(|s| !s.is_empty())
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
    fn start(selector: &HSTRING, flow: PortDirection, sender: SharedNotifier) -> Result<Self> {
        let device = DeviceInformation::CreateWatcherAqsFilter(selector)?;
        let direction = Some(flow);
        let add = sender.clone();
        let added = device.Added(&TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(
            move |_, args| {
                let id = port_id(args.as_ref().map(DeviceInformation::Id));
                send(&add, PortChange::Added { id, direction });
                Ok(())
            },
        ))?;
        type UpdateHandler = TypedEventHandler<DeviceWatcher, DeviceInformationUpdate>;
        let remove = sender.clone();
        let removed = device.Removed(&UpdateHandler::new(move |_, args| {
            let id = port_id(args.as_ref().map(DeviceInformationUpdate::Id));
            send(&remove, PortChange::Removed { id, direction });
            Ok(())
        }))?;
        let update = sender.clone();
        let updated = device.Updated(&UpdateHandler::new(move |_, args| {
            let id = port_id(args.as_ref().map(DeviceInformationUpdate::Id));
            send(&update, PortChange::Changed { id, direction });
            Ok(())
        }))?;
        let complete = sender.clone();
        let completed = device.EnumerationCompleted(&StatusHandler::new(move |_, _| {
            let mut state = complete.0.lock().unwrap();
            match flow {
                PortDirection::Input => state.input_ready = true,
                PortDirection::Output => state.output_ready = true,
            }
            complete.1.notify_one();
            Ok(())
        }))?;
        let stopped = device.Stopped(&StatusHandler::new(move |_, _| {
            sender.0.lock().unwrap().notify.take();
            sender.1.notify_one();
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Error;
    use windows::Win32::Foundation::E_FAIL;

    #[test]
    fn port_id_never_invents_an_identifier() {
        assert_eq!(port_id(None), None);
        assert_eq!(port_id(Some(Err(Error::from_hresult(E_FAIL)))), None);
        assert_eq!(port_id(Some(Ok(HSTRING::new()))), None);
        assert_eq!(port_id(Some(Ok(HSTRING::from_wide(&[0xD800])))), None);
        let id = "MIDI 🎹";
        assert_eq!(port_id(Some(Ok(HSTRING::from(id)))).as_deref(), Some(id));
    }
}
