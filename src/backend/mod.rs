// This module is not public

#[cfg(all(target_os = "linux", not(any(feature = "alsa", feature = "jack"))))]
compile_error!(
    "midir on linux needs at least one backend: enable the `alsa` and/or `jack` feature"
);

#[cfg(all(target_os = "windows", feature = "winmidi2", feature = "winrt"))]
compile_error!(
    "The `winmidi2` and `winrt` features cannot be used together. Pick one Windows backend."
);

#[cfg(all(
    target_os = "windows",
    feature = "winmidi2",
    not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm64ec"
    ))
))]
compile_error!("The `winmidi2` feature needs a 64-bit target (x86_64, aarch64 or arm64ec). The Windows MIDI Services API is only available to 64-bit apps.");

#[cfg(all(target_os = "linux", feature = "alsa"))]
mod alsa;
#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod coremidi;
#[cfg(all(feature = "jack", unix, not(target_os = "android")))]
mod jack;
#[cfg(target_arch = "wasm32")]
mod webmidi;
#[cfg(target_os = "windows")]
mod winmm;
#[cfg(all(target_os = "windows", feature = "winmidi2"))]
mod winmidi2;
#[cfg(all(target_os = "windows", feature = "winrt"))]
mod winrt;

use crate::errors::{ConnectError, ConnectErrorKind};
use crate::{Ignore, InitError, PortInfoError, SendError};

/// Generates `Backend` plus one dispatch enum per public midir type. Every
/// compiled-in backend gets a variant; callers pick one at runtime with
/// `new_with_backend`. List entries in order of preference: the first one
/// that is compiled in is `Backend::default()`.
macro_rules! backends {
    ($(($cfg:meta, $doc:literal, $variant:ident, $module:ident),)+) => {
        /// A native MIDI implementation that midir can talk to. Which variants
        /// exist depends on the target OS and the enabled cargo features, see
        /// [`Backend::available`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[non_exhaustive]
        pub enum Backend {
            $(
                #[cfg($cfg)]
                #[doc = $doc]
                $variant,
            )+
        }

        impl Backend {
            /// All backends compiled into this build, most preferred first.
            pub fn available() -> &'static [Backend] {
                &[$(#[cfg($cfg)] Backend::$variant,)+]
            }
        }

        impl Default for Backend {
            /// The most preferred backend that is compiled in, which is what
            /// `MidiInput::new` and `MidiOutput::new` use. Enabling the `jack`,
            /// `winrt` or `winmidi2` feature makes that backend the default, like before
            /// backends were selectable at runtime.
            fn default() -> Self {
                Backend::available()[0]
            }
        }

        #[derive(Clone, PartialEq)]
        pub enum MidiInputPort {
            $(#[cfg($cfg)] $variant($module::MidiInputPort),)+
        }

        impl MidiInputPort {
            pub fn id(&self) -> String {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner.id(),)+
                }
            }
        }

        #[derive(Clone, PartialEq)]
        pub enum MidiOutputPort {
            $(#[cfg($cfg)] $variant($module::MidiOutputPort),)+
        }

        impl MidiOutputPort {
            pub fn id(&self) -> String {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner.id(),)+
                }
            }
        }

        pub enum MidiInput {
            $(#[cfg($cfg)] $variant($module::MidiInput),)+
        }

        impl MidiInput {
            pub fn new(client_name: &str) -> Result<Self, InitError> {
                Self::new_with_backend(client_name, Backend::default())
            }

            pub fn new_with_backend(client_name: &str, backend: Backend) -> Result<Self, InitError> {
                Ok(match backend {
                    $(#[cfg($cfg)] Backend::$variant => Self::$variant($module::MidiInput::new(client_name)?),)+
                })
            }

            pub fn ignore(&mut self, flags: Ignore) {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner.ignore(flags),)+
                }
            }

            pub(crate) fn ports_internal(&self) -> Vec<crate::common::MidiInputPort> {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner
                        .ports_raw()
                        .into_iter()
                        .map(|port| crate::common::MidiInputPort { imp: MidiInputPort::$variant(port) })
                        .collect(),)+
                }
            }

            pub fn port_count(&self) -> usize {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner.port_count(),)+
                }
            }

            pub fn port_name(&self, port: &MidiInputPort) -> Result<String, PortInfoError> {
                match (self, port) {
                    $(#[cfg($cfg)] (Self::$variant(inner), MidiInputPort::$variant(port)) => inner.port_name(port),)+
                    #[allow(unreachable_patterns)]
                    _ => Err(PortInfoError::InvalidPort),
                }
            }

            pub fn connect<F, T: Send>(
                self,
                port: &MidiInputPort,
                port_name: &str,
                callback: F,
                data: T,
            ) -> Result<MidiInputConnection<T>, ConnectError<Self>>
            where
                F: FnMut(u64, &[u8], &mut T) + Send + 'static,
            {
                match (self, port) {
                    $(#[cfg($cfg)] (Self::$variant(inner), MidiInputPort::$variant(port)) => inner
                        .connect(port, port_name, callback, data)
                        .map(MidiInputConnection::$variant)
                        .map_err(|error| {
                            let kind = error.kind();
                            ConnectError::new(kind, Self::$variant(error.into_inner()))
                        }),)+
                    #[allow(unreachable_patterns)]
                    (this, _) => Err(ConnectError::new(ConnectErrorKind::InvalidPort, this)),
                }
            }

            #[cfg(unix)]
            pub fn create_virtual<F, T: Send>(
                self,
                port_name: &str,
                callback: F,
                data: T,
            ) -> Result<MidiInputConnection<T>, ConnectError<Self>>
            where
                F: FnMut(u64, &[u8], &mut T) + Send + 'static,
            {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner
                        .create_virtual(port_name, callback, data)
                        .map(MidiInputConnection::$variant)
                        .map_err(|error| {
                            let kind = error.kind();
                            ConnectError::new(kind, Self::$variant(error.into_inner()))
                        }),)+
                }
            }
        }

        pub enum MidiInputConnection<T: 'static> {
            $(#[cfg($cfg)] $variant($module::MidiInputConnection<T>),)+
        }

        impl<T> MidiInputConnection<T> {
            pub fn close(self) -> (MidiInput, T) {
                match self {
                    $(#[cfg($cfg)] Self::$variant(connection) => {
                        let (inner, data) = connection.close();
                        (MidiInput::$variant(inner), data)
                    })+
                }
            }
        }

        pub enum MidiOutput {
            $(#[cfg($cfg)] $variant($module::MidiOutput),)+
        }

        impl MidiOutput {
            pub fn new(client_name: &str) -> Result<Self, InitError> {
                Self::new_with_backend(client_name, Backend::default())
            }

            pub fn new_with_backend(client_name: &str, backend: Backend) -> Result<Self, InitError> {
                Ok(match backend {
                    $(#[cfg($cfg)] Backend::$variant => Self::$variant($module::MidiOutput::new(client_name)?),)+
                })
            }

            pub(crate) fn ports_internal(&self) -> Vec<crate::common::MidiOutputPort> {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner
                        .ports_raw()
                        .into_iter()
                        .map(|port| crate::common::MidiOutputPort { imp: MidiOutputPort::$variant(port) })
                        .collect(),)+
                }
            }

            pub fn port_count(&self) -> usize {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner.port_count(),)+
                }
            }

            pub fn port_name(&self, port: &MidiOutputPort) -> Result<String, PortInfoError> {
                match (self, port) {
                    $(#[cfg($cfg)] (Self::$variant(inner), MidiOutputPort::$variant(port)) => inner.port_name(port),)+
                    #[allow(unreachable_patterns)]
                    _ => Err(PortInfoError::InvalidPort),
                }
            }

            pub fn connect(
                self,
                port: &MidiOutputPort,
                port_name: &str,
            ) -> Result<MidiOutputConnection, ConnectError<Self>> {
                match (self, port) {
                    $(#[cfg($cfg)] (Self::$variant(inner), MidiOutputPort::$variant(port)) => inner
                        .connect(port, port_name)
                        .map(MidiOutputConnection::$variant)
                        .map_err(|error| {
                            let kind = error.kind();
                            ConnectError::new(kind, Self::$variant(error.into_inner()))
                        }),)+
                    #[allow(unreachable_patterns)]
                    (this, _) => Err(ConnectError::new(ConnectErrorKind::InvalidPort, this)),
                }
            }

            #[cfg(unix)]
            pub fn create_virtual(
                self,
                port_name: &str,
            ) -> Result<MidiOutputConnection, ConnectError<Self>> {
                match self {
                    $(#[cfg($cfg)] Self::$variant(inner) => inner
                        .create_virtual(port_name)
                        .map(MidiOutputConnection::$variant)
                        .map_err(|error| {
                            let kind = error.kind();
                            ConnectError::new(kind, Self::$variant(error.into_inner()))
                        }),)+
                }
            }
        }

        pub enum MidiOutputConnection {
            $(#[cfg($cfg)] $variant($module::MidiOutputConnection),)+
        }

        impl MidiOutputConnection {
            pub fn close(self) -> MidiOutput {
                match self {
                    $(#[cfg($cfg)] Self::$variant(connection) => MidiOutput::$variant(connection.close()),)+
                }
            }

            pub fn send(&mut self, message: &[u8]) -> Result<(), SendError> {
                match self {
                    $(#[cfg($cfg)] Self::$variant(connection) => connection.send(message),)+
                }
            }
        }
    };
}

backends! {
    (all(feature = "jack", unix, not(target_os = "android")), "JACK (needs the `jack` feature).", Jack, jack),
    (all(target_os = "windows", feature = "winmidi2"), "Windows MIDI Services (needs the `winmidi2` feature).", WinMidi2, winmidi2),
    (all(target_os = "windows", feature = "winrt"), "WinRT (needs the `winrt` feature).", WinRt, winrt),
    (target_os = "windows", "WinMM.", WinMm, winmm),
    (any(target_os = "macos", target_os = "ios"), "CoreMIDI.", CoreMidi, coremidi),
    (all(target_os = "linux", feature = "alsa"), "ALSA (needs the `alsa` feature, on by default).", Alsa, alsa),
    (target_arch = "wasm32", "Web MIDI.", WebMidi, webmidi),
    (target_os = "android", "Android (AMidi).", Android, android),
}
