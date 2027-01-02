use std::sync::{Arc, Mutex};

use crate::errors::*;
use crate::Ignore;

use windows::core::HSTRING;

use windows::{
    Devices::Enumeration::{DeviceInformation, DeviceInformationCollection},
    Devices::Midi::*,
    Foundation::TypedEventHandler,
    Storage::Streams::{DataReader, DataWriter},
};

use log::{error, warn};

mod watcher;
pub(crate) use watcher::PortSubscription;

fn devices(selector: &HSTRING) -> windows::core::Result<DeviceInformationCollection> {
    DeviceInformation::FindAllAsyncAqsFilter(selector)?.join()
}

fn port_ids(selector: &HSTRING) -> windows::core::Result<Vec<HSTRING>> {
    let devices = devices(selector)?;
    // Use GetAt rather than the collection iterator so item errors are not lost.
    (0..devices.Size()?)
        .map(|index| devices.GetAt(index)?.Id())
        .collect()
}

fn port_count(selector: &HSTRING) -> usize {
    devices(selector)
        .and_then(|devices| devices.Size())
        .map(|count| count as usize)
        .unwrap_or_else(|err| {
            warn!("Counting WinRT MIDI ports failed: {err:?}");
            0
        })
}

#[derive(Clone, PartialEq)]
pub struct MidiInputPort {
    id: HSTRING,
}

impl MidiInputPort {
    pub fn id(&self) -> String {
        self.id.to_string_lossy()
    }
}

pub struct MidiInput {
    selector: HSTRING,
    ignore_flags: Ignore,
}

impl MidiInput {
    pub fn new(_client_name: &str) -> Result<Self, InitError> {
        let device_selector = MidiInPort::GetDeviceSelector().map_err(|_| InitError)?;
        Ok(MidiInput {
            selector: device_selector,
            ignore_flags: Ignore::None,
        })
    }

    pub fn ignore(&mut self, flags: Ignore) {
        self.ignore_flags = flags;
    }

    pub(crate) fn try_ports(&self) -> windows::core::Result<Vec<crate::common::MidiInputPort>> {
        Ok(port_ids(&self.selector)?
            .into_iter()
            .map(|id| crate::common::MidiInputPort {
                imp: MidiInputPort { id },
            })
            .collect())
    }

    pub(crate) fn ports_internal(&self) -> Vec<crate::common::MidiInputPort> {
        self.try_ports().unwrap_or_else(|err| {
            warn!("Enumerating WinRT MIDI input ports failed: {err:?}");
            Vec::new()
        })
    }

    pub fn port_count(&self) -> usize {
        port_count(&self.selector)
    }

    pub fn port_name(&self, port: &MidiInputPort) -> Result<String, PortInfoError> {
        let device_info_async = DeviceInformation::CreateFromIdAsync(&port.id)
            .map_err(|_| PortInfoError::InvalidPort)?;
        let device_info = device_info_async
            .join()
            .map_err(|_| PortInfoError::InvalidPort)?;
        let device_name = device_info
            .Name()
            .map_err(|_| PortInfoError::CannotRetrievePortName)?;
        Ok(device_name.to_string())
    }

    fn handle_input<T>(args: &MidiMessageReceivedEventArgs, handler_data: &mut HandlerData<T>) {
        macro_rules! unwrap_or_log {
            ($result:expr, $call:expr) => {
                match $result {
                    Ok(v) => v,
                    Err(e) => {
                        let call = $call;
                        error!("handle_input skipped: {call} failed ({e:?})");
                        return; // exit handle_input() without calling user callback
                    }
                }
            };
        }
        let ignore = handler_data.ignore_flags;
        let Some(data) = handler_data.user_data.as_mut() else {
            return;
        };
        let message = unwrap_or_log!(args.Message(), "Message()");
        let timestamp = unwrap_or_log!(message.Timestamp(), "Timestamp()").Duration as u64 / 10;
        let buffer = unwrap_or_log!(message.RawData(), "RawData()");
        let length = unwrap_or_log!(buffer.Length(), "Length()") as usize;
        let data_reader = unwrap_or_log!(DataReader::FromBuffer(&buffer), "FromBuffer()");
        let mut message_bytes = vec![0; length];
        unwrap_or_log!(data_reader.ReadBytes(&mut message_bytes), "ReadBytes()");

        let Some(&status) = message_bytes.first() else {
            return;
        };

        if !(status == 0xF0 && ignore.contains(Ignore::Sysex)
            || status == 0xF1 && ignore.contains(Ignore::Time)
            || status == 0xF8 && ignore.contains(Ignore::Time)
            || status == 0xFE && ignore.contains(Ignore::ActiveSense))
        {
            (handler_data.callback)(timestamp, &message_bytes, data);
        }
    }

    pub fn connect<F, T: Send + 'static>(
        self,
        port: &MidiInputPort,
        _port_name: &str,
        callback: F,
        data: T,
    ) -> Result<MidiInputConnection<T>, ConnectError<MidiInput>>
    where
        F: FnMut(u64, &[u8], &mut T) + Send + 'static,
    {
        let in_port = match MidiInPort::FromIdAsync(&port.id) {
            Ok(port_async) => match port_async.join() {
                Ok(port) => port,
                _ => return Err(ConnectError::new(ConnectErrorKind::InvalidPort, self)),
            },
            Err(_) => return Err(ConnectError::new(ConnectErrorKind::InvalidPort, self)),
        };

        let handler_data = Arc::new(Mutex::new(HandlerData {
            ignore_flags: self.ignore_flags,
            callback: Box::new(callback),
            user_data: Some(data),
        }));
        let handler_data2 = handler_data.clone();

        type Handler = TypedEventHandler<MidiInPort, MidiMessageReceivedEventArgs>;
        let handler = Handler::new(
            move |_sender, args: windows::core::Ref<'_, MidiMessageReceivedEventArgs>| {
                if let Some(args) = args.as_ref() {
                    MidiInput::handle_input(args, &mut handler_data2.lock().unwrap());
                }
                Ok(())
            },
        );
        let event_token = match in_port.MessageReceived(&handler) {
            Ok(token) => token,
            Err(_) => return Err(ConnectError::new(ConnectErrorKind::InvalidPort, self)),
        };

        Ok(MidiInputConnection {
            port: RtMidiInPort(in_port),
            event_token,
            handler_data,
            selector: self.selector,
        })
    }
}

struct RtMidiInPort(MidiInPort);
unsafe impl Send for RtMidiInPort {}

pub struct MidiInputConnection<T> {
    port: RtMidiInPort,
    event_token: i64,
    // TODO: get rid of Arc & Mutex?
    //       synchronization is required because the borrow checker does not
    //       know that the callback we're in here is never called concurrently
    //       (always in sequence)
    handler_data: Arc<Mutex<HandlerData<T>>>,
    selector: HSTRING,
}

impl<T> MidiInputConnection<T> {
    pub fn close(self) -> (MidiInput, T) {
        let _ = self.port.0.RemoveMessageReceived(self.event_token);
        if let Err(e) = self.port.0.Close() {
            warn!("Closing MidiInPort failed: {e:?}");
        }
        let mut handler_data_locked = self.handler_data.lock().unwrap();
        (
            MidiInput {
                selector: self.selector,
                ignore_flags: handler_data_locked.ignore_flags,
            },
            handler_data_locked.user_data.take().unwrap(),
        )
    }
}

/// This is all the data that is stored on the heap as long as a connection
/// is opened and passed to the callback handler.
///
/// It is important that `user_data` is the last field to not influence
/// offsets after monomorphization.
struct HandlerData<T> {
    ignore_flags: Ignore,
    callback: Box<dyn FnMut(u64, &[u8], &mut T) + Send>,
    user_data: Option<T>,
}

#[derive(Clone, PartialEq)]
pub struct MidiOutputPort {
    id: HSTRING,
}

impl MidiOutputPort {
    pub fn id(&self) -> String {
        self.id.to_string_lossy()
    }
}

pub struct MidiOutput {
    selector: HSTRING,
}

impl MidiOutput {
    pub fn new(_client_name: &str) -> Result<Self, InitError> {
        let device_selector = MidiOutPort::GetDeviceSelector().map_err(|_| InitError)?;
        Ok(MidiOutput {
            selector: device_selector,
        })
    }

    pub(crate) fn try_ports(&self) -> windows::core::Result<Vec<crate::common::MidiOutputPort>> {
        Ok(port_ids(&self.selector)?
            .into_iter()
            .map(|id| crate::common::MidiOutputPort {
                imp: MidiOutputPort { id },
            })
            .collect())
    }

    pub(crate) fn ports_internal(&self) -> Vec<crate::common::MidiOutputPort> {
        self.try_ports().unwrap_or_else(|err| {
            warn!("Enumerating WinRT MIDI output ports failed: {err:?}");
            Vec::new()
        })
    }

    pub fn port_count(&self) -> usize {
        port_count(&self.selector)
    }

    pub fn port_name(&self, port: &MidiOutputPort) -> Result<String, PortInfoError> {
        let device_info_async = DeviceInformation::CreateFromIdAsync(&port.id)
            .map_err(|_| PortInfoError::InvalidPort)?;
        let device_info = device_info_async
            .join()
            .map_err(|_| PortInfoError::InvalidPort)?;
        let device_name = device_info
            .Name()
            .map_err(|_| PortInfoError::CannotRetrievePortName)?;
        Ok(device_name.to_string())
    }

    pub fn connect(
        self,
        port: &MidiOutputPort,
        _port_name: &str,
    ) -> Result<MidiOutputConnection, ConnectError<MidiOutput>> {
        let out_port = match MidiOutPort::FromIdAsync(&port.id) {
            Ok(port_async) => match port_async.join() {
                Ok(port) => port,
                _ => return Err(ConnectError::new(ConnectErrorKind::InvalidPort, self)),
            },
            Err(_) => return Err(ConnectError::new(ConnectErrorKind::InvalidPort, self)),
        };
        Ok(MidiOutputConnection {
            port: out_port,
            selector: self.selector,
        })
    }
}

pub struct MidiOutputConnection {
    port: IMidiOutPort,
    selector: HSTRING,
}

unsafe impl Send for MidiOutputConnection {}

impl MidiOutputConnection {
    pub fn close(self) -> MidiOutput {
        if let Err(e) = self.port.Close() {
            warn!("Closing IMidiOutPort failed: {e:?}");
        }
        MidiOutput {
            selector: self.selector,
        }
    }

    pub fn send(&mut self, message: &[u8]) -> Result<(), SendError> {
        let data_writer = DataWriter::new().map_err(|_| SendError::Other("DataWriter failed"))?;
        data_writer
            .WriteBytes(message)
            .map_err(|_| SendError::Other("WriteBytes failed"))?;
        let buffer = data_writer
            .DetachBuffer()
            .map_err(|_| SendError::Other("DetachBuffer failed"))?;
        self.port
            .SendBuffer(&buffer)
            .map_err(|_| SendError::Other("SendBuffer failed"))?;
        Ok(())
    }
}
