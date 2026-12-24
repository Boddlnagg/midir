//! Exercises WinRT against the active Windows 11 MIDI service. The ARM64 CI job
//! stages the Windows MIDI Services SDK beside this test executable.

#![cfg(windows)]

use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use midir::ext::{PortChange, PortDirection, PortWatcher, WatchError};
use midir::{MidiInput, MidiOutput};
use windows_core::HSTRING;

// The SDK is only used to create the test devices and identify their legacy ports.
#[path = "../../../src/backend/winmidi2/bindings.rs"]
mod bindings;
#[path = "../../../src/backend/winmidi2/loopback_test_fixture.rs"]
mod loopback_test_fixture;

use bindings::Windows::Devices::Midi2::Enumeration::Legacy::MidiLegacyPortDeviceInformation;
use bindings::Windows::Devices::Midi2::{Enumeration::Midi1PortFlow, MidiApi};
use loopback_test_fixture::{same_endpoint, Loopback};

const TIMEOUT: Duration = Duration::from_secs(15);

fn poll<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(100));
    }
}

fn group_zero_id(endpoint: &HSTRING, flow: Midi1PortFlow) -> String {
    poll("the service's MIDI 1.0 group 0 port", || {
        MidiLegacyPortDeviceInformation::FindAll2(flow)
            .expect("enumerate Windows MIDI Services legacy ports")?
            .into_iter()
            .find(|port| {
                same_endpoint(&port.AssociatedEndpointDeviceId(), endpoint)
                    && port.Group().is_some_and(|group| group.Index() == 0)
            })
            .map(|port| port.PortDeviceId().to_string_lossy())
            .filter(|id| !id.is_empty())
    })
}

fn wait_for_change<T>(
    events: &Receiver<PortChange>,
    what: &str,
    mut matched: impl FnMut(PortChange) -> Option<T>,
) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {what}");
        let change = events
            .recv_timeout(remaining)
            .unwrap_or_else(|err| panic!("waiting for {what}: {err}"));
        if let Some(result) = matched(change) {
            return result;
        }
    }
}

fn wait_for_pair(events: &Receiver<PortChange>, added: bool, ids: [&str; 2]) -> [String; 2] {
    let what = if added { "arrival" } else { "removal" };
    let mut observed = [None, None];
    wait_for_change(events, &format!("WinRT {what} for {ids:?}"), |change| {
        let (id, direction) = match change {
            PortChange::Added { id, direction } if added => (id, direction),
            PortChange::Removed { id, direction } if !added => (id, direction),
            PortChange::Overflow => panic!("lost WinRT events while waiting for {what}"),
            _ => return None,
        };
        let index = match direction {
            Some(PortDirection::Input) => 0,
            Some(PortDirection::Output) => 1,
            None => return None,
        };
        // The service may spell its ID differently from WinRT. The WinRT
        // enumeration and removal must use the exact ID from WinRT's arrival.
        let matches = if added {
            id.eq_ignore_ascii_case(ids[index])
        } else {
            id == ids[index]
        };
        if matches {
            observed[index] = Some(id);
        }
        Some([observed[0].as_ref()?.clone(), observed[1].as_ref()?.clone()])
    })
}

fn exercise_loopback(events: Receiver<PortChange>) {
    assert!(
        MidiApi::EnsureServiceAvailable().expect("load the Windows MIDI Services API"),
        "Windows MIDI Services must be running in full mode"
    );
    wait_for_change(&events, "initial WinRT enumeration", |change| {
        matches!(change, PortChange::Rescan).then_some(())
    });

    // Keep the same subscriber while repeatedly adding, using, and removing both ports.
    for cycle in 1..=2 {
        let pair = Loopback::create().expect("create a Windows MIDI Services loopback");
        let sdk_in = group_zero_id(&pair.endpoint_b, Midi1PortFlow::MidiMessageSource);
        let sdk_out = group_zero_id(&pair.endpoint_a, Midi1PortFlow::MidiMessageDestination);
        let [in_id, out_id] = wait_for_pair(&events, true, [&sdk_in, &sdk_out]);

        let input = MidiInput::new("WinRT hotplug test input").unwrap();
        let output = MidiOutput::new("WinRT hotplug test output").unwrap();
        let (in_port, out_port) = poll("both WinRT ports with the announced IDs", || {
            Some((
                input.find_port_by_id(&in_id)?,
                output.find_port_by_id(&out_id)?,
            ))
        });
        let (tx, rx) = mpsc::sync_channel(1);
        let message = [0xb0, 16, cycle];
        let input = input
            .connect(
                &in_port,
                "loopback input",
                move |_, bytes, _| {
                    if bytes == message {
                        let _ = tx.try_send(());
                    }
                },
                (),
            )
            .unwrap();
        let mut output = output.connect(&out_port, "loopback output").unwrap();
        output.send(&message).unwrap();
        rx.recv_timeout(TIMEOUT).expect("WinRT control message");
        let (input, ()) = input.close();
        let output = output.close();

        drop(pair);
        wait_for_pair(&events, false, [&in_id, &out_id]);
        poll("both WinRT ports to disappear", || {
            // Failed enumeration is not evidence that a port disappeared.
            let inputs = input.try_ports().ok()?;
            let outputs = output.try_ports().ok()?;
            (inputs.iter().all(|p| p.id() != in_id) && outputs.iter().all(|p| p.id() != out_id))
                .then_some(())
        });
        eprintln!("WinRT cycle {cycle}: arrival, delivery, and removal verified");
    }
}

#[test]
fn winrt_hotplug_loopback() {
    let watcher = PortWatcher::new().expect("start the WinRT port watcher");
    // Drain the public watcher while the SDK publishes both endpoints and while
    // the exercise waits for legacy ports or MIDI messages.
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let exercise = scope.spawn(move || exercise_loopback(rx));
        while !exercise.is_finished() {
            match watcher.wait_timeout(Duration::from_millis(100)) {
                Ok(change) => {
                    if tx.send(change).is_err() {
                        break;
                    }
                }
                Err(WatchError::Timeout) => {}
                Err(err) => panic!("WinRT watcher stopped during the loopback test: {err}"),
            }
        }
        if let Err(panic) = exercise.join() {
            std::panic::resume_unwind(panic);
        }
    });
}
