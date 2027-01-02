//! Round trip through the MIDI service, using a temporary loopback endpoint pair: what is sent
//! to endpoint A arrives at endpoint B.
//!
//! These tests need Windows 11 25H2 or later with Windows MIDI Services in full mode, and the
//! API in Windows or next to the test executable. Elsewhere they print why and pass, unless
//! `MIDIR_WINMIDI2_REQUIRE_SERVICE` is set, which CI does on runners that have the service.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_core::HSTRING;

use super::loopback_test_fixture::{same_endpoint, Loopback};
use super::*;
use crate::ext::{PortChange, PortDirection, PortWatcher};
use crate::{Ignore, MidiInput as PublicMidiInput, MidiOutput as PublicMidiOutput};

fn service_required() -> bool {
    std::env::var_os("MIDIR_WINMIDI2_REQUIRE_SERVICE").is_some()
}

/// Tests that use the service take turns, because the loopback test adds and removes ports.
static SERVICE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn service_test_lock() -> std::sync::MutexGuard<'static, ()> {
    SERVICE_TESTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns false, after saying why, when the test can't run on this PC.
fn can_run(what: &str) -> bool {
    if ensure_available().is_ok() {
        return true;
    }
    if service_required() {
        panic!(
            "{what}: Windows MIDI Services is not available, and MIDIR_WINMIDI2_REQUIRE_SERVICE is set"
        );
    }
    eprintln!("{what}: skipped, Windows MIDI Services is not available on this PC");
    false
}

/// MIDI 1.0 ports for a new endpoint appear shortly after the endpoint does.
fn wait_for_group_0_port(endpoint: &HSTRING, flow: Midi1PortFlow) -> Option<HSTRING> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(port) = enumerate_ports(flow)
            .expect("enumerate loopback ports")
            .into_iter()
            .find(|p| p.group == 0 && same_endpoint(&p.endpoint_device_id, endpoint))
        {
            return Some(port.port_device_id);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

#[test]
fn loopback_round_trip() {
    let _turn = service_test_lock();
    if !can_run("loopback_round_trip") {
        return;
    }
    let loopback = match Loopback::create() {
        Ok(loopback) => loopback,
        Err(e) if !service_required() => {
            eprintln!("loopback_round_trip: skipped, {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };

    let out_id = wait_for_group_0_port(&loopback.endpoint_a, Midi1PortFlow::MidiMessageDestination)
        .expect("output port for loopback endpoint A");
    let in_id = wait_for_group_0_port(&loopback.endpoint_b, Midi1PortFlow::MidiMessageSource)
        .expect("input port for loopback endpoint B");

    let mut midi_in = PublicMidiInput::new("midir winmidi2 test").unwrap();
    midi_in.ignore(Ignore::None);
    let midi_out = PublicMidiOutput::new("midir winmidi2 test").unwrap();

    let in_port = midi_in
        .find_port_by_id(&in_id.to_string_lossy())
        .expect("input port is listed");
    let out_port = midi_out
        .find_port_by_id(&out_id.to_string_lossy())
        .expect("output port is listed");
    assert!(!midi_in.port_name(&in_port).unwrap().is_empty());

    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let conn_in = midi_in
        .connect(
            &in_port,
            "midir-test",
            move |_stamp, message, sender| {
                let _ = sender.send(message.to_vec());
            },
            sender,
        )
        .unwrap();
    let mut conn_out = midi_out.connect(&out_port, "midir-test").unwrap();

    let mut sysex = vec![0xF0, 0x7D];
    sysex.extend((0..200u32).map(|i| (i % 128) as u8));
    sysex.push(0xF7);

    let sent: Vec<Vec<u8>> = vec![
        vec![0x90, 60, 100],
        vec![0x80, 60, 0],
        vec![0xC3, 12],
        vec![0xE0, 0x00, 0x40],
        vec![0xF8],
        sysex,
    ];
    for message in &sent {
        conn_out.send(message).unwrap();
    }

    let mut received = Vec::new();
    while received.len() < sent.len() {
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(message) => received.push(message),
            Err(_) => break,
        }
    }
    assert_eq!(received, sent);

    conn_out.close();
    let (_midi_in, _sender) = conn_in.close();
    drop(loopback);
}

const HOTPLUG_TIMEOUT: Duration = Duration::from_secs(15);

fn next_hotplug_change(watcher: &PortWatcher, deadline: Instant, phase: &str) -> PortChange {
    let remaining = deadline.saturating_duration_since(Instant::now());
    assert!(!remaining.is_zero(), "timed out waiting for {phase}");
    match watcher.wait_timeout(remaining) {
        Ok(PortChange::EventsLost(loss)) => panic!("lost events during {phase}: {loss:?}"),
        Ok(change) => change,
        Err(err) => panic!("waiting for {phase}: {err}"),
    }
}

fn matches_port_change(
    id: &str,
    direction: Option<PortDirection>,
    expected_id: &str,
    expected_direction: PortDirection,
) -> bool {
    // Recognize a Windows casing difference for diagnostics, not as a match.
    if !id.eq_ignore_ascii_case(expected_id) {
        return false;
    }
    assert!(
        id == expected_id,
        "{expected_direction:?} event ID differs in case from enumeration"
    );
    assert_eq!(direction, Some(expected_direction), "wrong event direction");
    true
}

fn wait_for_loopback_arrival(
    watcher: &PortWatcher,
    loopback: &Loopback,
) -> [(String, PortDirection); 2] {
    let deadline = Instant::now() + HOTPLUG_TIMEOUT;
    let targets = [
        (
            &loopback.endpoint_b,
            Midi1PortFlow::MidiMessageSource,
            PortDirection::Input,
        ),
        (
            &loopback.endpoint_a,
            Midi1PortFlow::MidiMessageDestination,
            PortDirection::Output,
        ),
    ];
    let mut added = Vec::new();
    loop {
        if let PortChange::Added {
            id: Some(id),
            direction,
        } = next_hotplug_change(watcher, deadline, "loopback arrival")
        {
            added.push((id, direction));
        }
        // A later update can make the group metadata available for an already announced port.
        if let [Some(input), Some(output)] = targets.map(|(endpoint, flow, direction)| {
            let port = enumerate_ports(flow)
                .expect("enumerate after a port change")
                .into_iter()
                .find(|p| p.group == 0 && same_endpoint(&p.endpoint_device_id, endpoint))?;
            let id = port.port_device_id.to_string_lossy();
            added
                .iter()
                .any(|(seen, dir)| matches_port_change(seen, *dir, &id, direction))
                .then_some((id, direction))
        }) {
            return [input, output];
        }
    }
}

fn wait_for_loopback_removal(
    watcher: &PortWatcher,
    deadline: Instant,
    ports: &[(String, PortDirection); 2],
    late: bool,
) {
    let mut removed = [false; 2];
    while removed != [true; 2] {
        match next_hotplug_change(watcher, deadline, "loopback removal") {
            PortChange::Removed {
                id: Some(id),
                direction,
            } => {
                for (seen, (expected_id, expected_direction)) in removed.iter_mut().zip(ports) {
                    *seen |= matches_port_change(&id, direction, expected_id, *expected_direction);
                }
            }
            PortChange::Added { id: Some(id), .. } if late => assert!(
                !ports
                    .iter()
                    .any(|(expected_id, _)| id.eq_ignore_ascii_case(expected_id)),
                "late subscriber got an arrival for an existing loopback port"
            ),
            _ => {}
        }
    }
}

#[test]
fn port_watcher_loopback() {
    let _turn = service_test_lock();
    if !can_run("port_watcher_loopback") {
        return;
    }
    let watcher = PortWatcher::new().expect("start the Windows MIDI Services port watcher");

    for cycle in 1..=2 {
        let Ok(loopback) = Loopback::create() else {
            assert!(
                cycle == 1 && !service_required(),
                "could not create a test loopback"
            );
            eprintln!("port_watcher_loopback: skipped, could not create a test loopback");
            return;
        };
        let ports = wait_for_loopback_arrival(&watcher, &loopback);
        let [(in_id, _), (out_id, _)] = &ports;
        let input = PublicMidiInput::new("WinMIDI2 hotplug test input").unwrap();
        let output = PublicMidiOutput::new("WinMIDI2 hotplug test output").unwrap();
        let in_port = input.find_port_by_id(in_id).expect("enumerate added input");
        let out_port = output
            .find_port_by_id(out_id)
            .expect("enumerate added output");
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

        // Subscribe with both ports connected; its queue must contain their removals, not adds.
        let late = PortWatcher::new().expect("subscribe while connected");
        output.send(&message).unwrap();
        rx.recv_timeout(HOTPLUG_TIMEOUT)
            .expect("loopback control message");
        let (input, ()) = input.close();
        let output = output.close();
        drop(loopback);

        let deadline = Instant::now() + HOTPLUG_TIMEOUT;
        wait_for_loopback_removal(&watcher, deadline, &ports, false);
        wait_for_loopback_removal(&late, deadline, &ports, true);
        assert!(
            input.try_ports().unwrap().iter().all(|p| &p.id() != in_id),
            "removed input is still listed"
        );
        assert!(
            output
                .try_ports()
                .unwrap()
                .iter()
                .all(|p| &p.id() != out_id),
            "removed output is still listed"
        );
    }
}

/// The watcher's list is the same as a full enumeration.
#[test]
fn watcher_matches_full_enumeration() {
    let _turn = service_test_lock();
    if !can_run("watcher_matches_full_enumeration") {
        return;
    }
    let describe = |ports: Vec<MidiLegacyPortDeviceInformation>| {
        let mut list: Vec<(u32, String, String)> = ports
            .iter()
            .map(|p| {
                (
                    p.Number(),
                    p.PortDeviceId().to_string_lossy().to_lowercase(),
                    p.Name().to_string_lossy(),
                )
            })
            .collect();
        list.sort();
        list
    };
    for flow in [
        Midi1PortFlow::MidiMessageSource,
        Midi1PortFlow::MidiMessageDestination,
    ] {
        // Ports from an earlier test may still be going away, so give the lists time to settle.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let from_watcher = describe(watcher::ports(flow).expect("enumerate watched ports"));
            let full = describe(
                MidiLegacyPortDeviceInformation::FindAll2(flow)
                    .unwrap()
                    .expect("a port list")
                    .into_iter()
                    .collect(),
            );
            if from_watcher == full {
                break;
            }
            if Instant::now() > deadline {
                assert_eq!(from_watcher, full);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[test]
fn ignore_flags_filter_input() {
    assert!(is_ignored(Ignore::Sysex, &[0xF0, 1, 0xF7]));
    assert!(is_ignored(Ignore::Time, &[0xF8]));
    assert!(is_ignored(Ignore::Time, &[0xF1, 0]));
    assert!(is_ignored(Ignore::ActiveSense, &[0xFE]));
    assert!(!is_ignored(Ignore::All, &[0x90, 60, 1]));
    assert!(!is_ignored(Ignore::None, &[0xF8]));
}

#[test]
fn tick_conversion() {
    let ticks = TickConverter {
        ticks_per_second: 10_000_000,
    };
    assert_eq!(ticks.to_microseconds(10_000_000), 1_000_000);
    assert_eq!(ticks.to_microseconds(15), 1);
    let ticks = TickConverter {
        ticks_per_second: 3_000_000,
    };
    assert_eq!(ticks.to_microseconds(3), 1);
}
