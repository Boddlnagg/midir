#[cfg(all(
    not(feature = "jack"),
    any(target_os = "linux", target_os = "macos", target_os = "ios")
))]
mod virtual_ports {
    use std::time::{Duration, Instant};

    use midir::ext::{PortWatcher, VirtualInput, VirtualOutput};
    use midir::{MidiInput, MidiOutput};

    fn check_delivery(name: &str, source: &mut midir::MidiOutputConnection) {
        let input = MidiInput::new("test listener").unwrap();
        let port = input
            .ports()
            .into_iter()
            .find(|p| input.port_name(p).is_ok_and(|n| n.contains(name)))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let _connection = input
            .connect(
                &port,
                "listener",
                move |_, data, _| {
                    if data == [0xb0, 16, 1] {
                        let _ = tx.try_send(());
                    }
                },
                (),
            )
            .unwrap();
        // The existing ALSA reader expects a timestamp on incoming messages.
        // With timestamping disabled, test opening the port but not delivery.
        if !cfg!(all(target_os = "linux", feature = "avoid_timestamping")) {
            source.send(&[0xb0, 16, 1]).unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }

    fn wait_for(watcher: &PortWatcher, description: &str, mut visible: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero() && watcher.wait_timeout(remaining).is_ok(),
                "no port change for {description}"
            );
            if visible() {
                return;
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn end_to_end_removal_survives_immediate_address_reuse() {
        use midir::ext::PortChange;
        let watcher = PortWatcher::new().unwrap();
        let name = format!("midir-reuse-{}", std::process::id());
        let input = MidiInput::new("observer").unwrap();
        let source = MidiOutput::new(&name)
            .unwrap()
            .create_virtual("source")
            .unwrap();
        let id = input
            .ports()
            .into_iter()
            .find(|p| input.port_name(p).is_ok_and(|n| n.contains(&name)))
            .unwrap()
            .id();
        let client = source.close();
        let _replacement = client.create_virtual("source").unwrap();
        assert!(input.find_port_by_id(&id).is_some());
        // There is no intermediate enumeration in which the port is absent.
        let deadline = Instant::now() + Duration::from_secs(5);
        for expected in [
            PortChange::Added {
                id: Some(id.clone()),
                direction: None,
            },
            PortChange::Removed {
                id: Some(id.clone()),
                direction: None,
            },
            PortChange::Added {
                id: Some(id),
                direction: None,
            },
        ] {
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "missing {expected:?}");
                if watcher.wait_timeout(remaining).unwrap() == expected {
                    break;
                }
            }
        }
    }

    #[test]
    fn end_to_end_hotplug() {
        // Subscribe first. An invalidation must arrive even if the application
        // wasn't blocked in wait() when the port appeared or disappeared.
        let watcher = PortWatcher::new().unwrap();
        let input = MidiInput::new("midir input list").unwrap();
        let output = MidiOutput::new("midir output list").unwrap();
        let name = format!("midir-hotplug-{}", std::process::id());
        let has_source = || {
            input
                .ports()
                .iter()
                .any(|p| input.port_name(p).is_ok_and(|n| n.contains(&name)))
        };
        let has_sink = || {
            output
                .ports()
                .iter()
                .any(|p| output.port_name(p).is_ok_and(|n| n.contains(&name)))
        };
        assert!(!has_source() && !has_sink());

        let mut source = MidiOutput::new("test source")
            .unwrap()
            .create_virtual(&name)
            .unwrap();
        wait_for(&watcher, "source arrival", has_source);
        check_delivery(&name, &mut source);
        // This subscriber has no pending events from opening the listener.
        // On ALSA the only announcement between subscribe and wait is PortExit.
        let second = PortWatcher::new().unwrap();
        let client = source.close();
        wait_for(&second, "source removal", || !has_source());
        wait_for(&watcher, "independent subscriber", || !has_source());

        let mut source = client.create_virtual(&name).unwrap();
        wait_for(&watcher, "same-name source return", has_source);
        wait_for(&second, "independent return", has_source);
        drop(second);
        check_delivery(&name, &mut source);
        let sink = MidiInput::new("test sink")
            .unwrap()
            .create_virtual(&name, |_, _, _| {}, ())
            .unwrap();
        wait_for(&watcher, "destination arrival", has_sink);
        drop(sink);
        wait_for(&watcher, "destination removal", || !has_sink());
        drop(source);
        wait_for(&watcher, "second source removal", || !has_source());
    }
}

#[cfg(all(windows, feature = "winrt"))]
#[test]
fn winrt_startup_and_recreation() {
    use midir::ext::{PortChange, PortWatcher, WatchError};

    for _ in 0..2 {
        let watcher = PortWatcher::new().unwrap();
        // Even an empty initial list must finish startup without a synthetic change.
        loop {
            match watcher.try_wait() {
                Err(WatchError::Timeout) => break,
                Ok(
                    PortChange::Added { .. }
                    | PortChange::Removed { .. }
                    | PortChange::Changed { .. },
                ) => {}
                other => panic!("unexpected WinRT startup result: {other:?}"),
            }
        }
    }
}
