// os-independent checks for the runtime backend selection api.
use midir::{Backend, MidiInput, MidiOutput};

#[test]
fn default_is_first_available() {
    assert!(!Backend::available().is_empty());
    assert_eq!(Backend::default(), Backend::available()[0]);
}

#[test]
fn every_available_backend_can_be_requested() {
    // opening may fail (no server, no device), but must not panic
    for backend in Backend::available() {
        let _ = MidiInput::new_with_backend("midir-test-api-in", *backend);
        let _ = MidiOutput::new_with_backend("midir-test-api-out", *backend);
    }
}
