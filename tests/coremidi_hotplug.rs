#![cfg(all(target_os = "macos", not(feature = "jack")))]

use std::time::{Duration, Instant};

use coremidi::{Client, Destinations, Sources};
use midir::ext::{PortChange, PortDirection, PortWatcher};
use midir::{MidiInput, MidiOutput};

fn expect_change(watcher: &PortWatcher, expected: PortChange) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut observed = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "missing {expected:?}; saw {observed:?}"
        );
        match watcher.wait_timeout(remaining) {
            Ok(change) if change == expected => return,
            Ok(change) => {
                if observed.len() < 16 {
                    observed.push(change);
                }
            }
            Err(error) => panic!("waiting for {expected:?}: {error:?}; saw {observed:?}"),
        }
    }
}

// Run in a separate process so we control which client initializes CoreMIDI.
#[test]
fn exact_virtual_port_removals() {
    #[cfg(not(feature = "coremidi_watch"))]
    let mut watcher = Some(PortWatcher::new().unwrap());
    let input = MidiInput::new("midir hotplug input").unwrap();
    let output = MidiOutput::new("midir hotplug output").unwrap();
    let producer = Client::new("midir hotplug virtual endpoints").unwrap();
    #[cfg(feature = "coremidi_watch")]
    let mut watcher = None;

    for round in 0..6 {
        // With coremidi_watch, the first pair predates the subscription and
        // must be seeded without Added events.
        let name = format!("midir-native-{}-{round}", std::process::id());
        let source = producer.virtual_source(&format!("{name}-source")).unwrap();
        let destination = producer
            .virtual_destination(&format!("{name}-destination"), |_| {})
            .unwrap();
        let source_id = source.unique_id().unwrap();
        let destination_id = destination.unique_id().unwrap();
        let stale_source = Sources
            .into_iter()
            .find(|p| p.unique_id() == Some(source_id))
            .unwrap();
        let stale_destination = Destinations
            .into_iter()
            .find(|p| p.unique_id() == Some(destination_id))
            .unwrap();
        let source_id = source_id.to_string();
        let destination_id = destination_id.to_string();
        assert!(input.find_port_by_id(&source_id).is_some());
        assert!(output.find_port_by_id(&destination_id).is_some());

        if let Some(watcher) = &watcher {
            expect_change(
                watcher,
                PortChange::Added {
                    id: Some(source_id.clone()),
                    direction: Some(PortDirection::Input),
                },
            );
            expect_change(
                watcher,
                PortChange::Added {
                    id: Some(destination_id.clone()),
                    direction: Some(PortDirection::Output),
                },
            );
        }
        let watcher = watcher.get_or_insert_with(|| PortWatcher::new().unwrap());
        let remove_source = || {
            drop(source);
            assert_eq!(stale_source.unique_id(), None);
            assert!(input.find_port_by_id(&source_id).is_none());
            expect_change(
                watcher,
                PortChange::Removed {
                    id: Some(source_id),
                    direction: Some(PortDirection::Input),
                },
            );
        };
        let remove_destination = || {
            drop(destination);
            assert_eq!(stale_destination.unique_id(), None);
            assert!(output.find_port_by_id(&destination_id).is_none());
            expect_change(
                watcher,
                PortChange::Removed {
                    id: Some(destination_id),
                    direction: Some(PortDirection::Output),
                },
            );
        };
        // Dispose the second endpoint as soon as we observe the first removal,
        // without waiting for SetupChanged notifications to settle.
        if round % 2 == 0 {
            remove_source();
            remove_destination();
        } else {
            remove_destination();
            remove_source();
        }
    }
}
