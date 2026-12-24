//! Creates Windows MIDI Services endpoints for both the WinMIDI2 and WinRT tests.

use std::time::{SystemTime, UNIX_EPOCH};

use windows_core::{GUID, HSTRING};

use super::bindings::Windows::Devices::Midi2::Transports::Loopback::{
    MidiLoopbackCreationConfig, MidiLoopbackEndpointDefinition, MidiLoopbackEndpointEntry,
    MidiLoopbackManager, MidiLoopbackRemovalConfig,
};

/// A loopback pair that is removed when dropped.
pub(super) struct Loopback {
    association_id: GUID,
    pub(super) endpoint_a: HSTRING,
    pub(super) endpoint_b: HSTRING,
}

impl Loopback {
    pub(super) fn create() -> Result<Loopback, String> {
        if !MidiLoopbackManager::IsTransportAvailable().unwrap_or(false) {
            return Err("the loopback transport is not available".into());
        }
        // Unique ids must not repeat while the service is running.
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let unique = format!("midirtest{}x{}", std::process::id(), nonce % 1_000_000_000);

        let definition = |side: &str| -> windows_core::Result<MidiLoopbackEndpointDefinition> {
            MidiLoopbackEndpointDefinition::CreateInstance3(
                &HSTRING::from(format!("midir test {side}")),
                &HSTRING::from("Created by midir's tests. Removed when they finish."),
                &HSTRING::from(format!("{unique}{side}")),
            )
        };
        let a = definition("A").map_err(|e| format!("endpoint A definition: {e:?}"))?;
        let b = definition("B").map_err(|e| format!("endpoint B definition: {e:?}"))?;
        let config = MidiLoopbackCreationConfig::CreateInstance(&a, &b)
            .map_err(|e| format!("creation config: {e:?}"))?;

        let response = MidiLoopbackManager::CreateTransientLoopback(&config)
            .map_err(|e| format!("CreateTransientLoopback: {e:?}"))?
            .ok_or("CreateTransientLoopback returned nothing")?;
        if !response.Success() {
            let message = response.ErrorMessage().to_string_lossy();
            return Err(format!("CreateTransientLoopback failed: {message}"));
        }
        let entry = response
            .CreatedLoopbackEntry()
            .ok_or("CreateTransientLoopback returned no loopback entry")?;
        let endpoint_id = |e: Option<MidiLoopbackEndpointEntry>, side: &str| {
            e.map(|e| e.EndpointDeviceId())
                .filter(|id| !id.is_empty())
                .ok_or(format!("no device id for endpoint {side}"))
        };
        Ok(Loopback {
            association_id: entry.AssociationId(),
            endpoint_a: endpoint_id(entry.EndpointA(), "A")?,
            endpoint_b: endpoint_id(entry.EndpointB(), "B")?,
        })
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let removed = MidiLoopbackRemovalConfig::CreateInstance(self.association_id)
            .and_then(|config| MidiLoopbackManager::RemoveTransientLoopback(&config))
            .map(|response| response.map(|r| r.Success()));
        if !matches!(removed, Ok(Some(true))) {
            eprintln!("Removing the test loopback failed: {removed:?}");
        }
    }
}

pub(super) fn same_endpoint(a: &HSTRING, b: &HSTRING) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}
