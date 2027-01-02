//! Run with `cargo run --example watch_ports` (add `--features winrt` or `--features winmidi2` on Windows).

#[cfg(any(
    all(
        not(feature = "jack"),
        any(target_os = "linux", target_os = "macos", target_os = "ios")
    ),
    all(windows, any(feature = "winrt", feature = "winmidi2"))
))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use midir::{ext::PortWatcher, MidiIO, MidiInput, MidiOutput};

    fn list(direction: &str, io: &impl MidiIO) {
        for port in io.ports() {
            // It might already have disappeared again.
            if let Ok(name) = io.port_name(&port) {
                println!("{direction}: {name}");
            }
        }
    }

    let watcher = PortWatcher::new()?;
    let input = MidiInput::new("midir inputs")?;
    let output = MidiOutput::new("midir outputs")?;
    loop {
        println!("--- MIDI ports (Ctrl+C to quit) ---");
        list("in", &input);
        list("out", &output);
        println!("{:?}", watcher.wait()?);
    }
}

#[cfg(not(any(
    all(
        not(feature = "jack"),
        any(target_os = "linux", target_os = "macos", target_os = "ios")
    ),
    all(windows, any(feature = "winrt", feature = "winmidi2"))
)))]
fn main() {
    eprintln!("This example requires ALSA, CoreMIDI, WinRT or Windows MIDI Services (winmidi2).");
}
