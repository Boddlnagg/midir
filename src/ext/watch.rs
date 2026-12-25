use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use crate::{backend, InitError};

/// Direction from the application's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortDirection {
    Input,
    Output,
}

/// A native topology notification, not a snapshot of the current port list.
///
/// IDs use the same backend-specific representation as `MidiInputPort::id`
/// and `MidiOutputPort::id`. They may be reused. `None` means the announcement
/// does not identify a direction (e.g. ALSA); consider both directions.
/// Notifications can include inaccessible ports or duplicates. Subscribe before
/// enumerating, and reconcile against the current port list after a change.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortChange {
    /// An endpoint appeared, possibly during initial enumeration.
    Added {
        id: String,
        direction: Option<PortDirection>,
    },
    /// Retire connections to this attachment even if the ID already exists again.
    Removed {
        id: String,
        direction: Option<PortDirection>,
    },
    /// Endpoint properties or capabilities may have changed.
    Changed {
        id: String,
        direction: Option<PortDirection>,
    },
    /// A general change or enumeration boundary without a specific endpoint.
    Rescan,
    /// Events were lost. Reconcile the list and check existing connections too.
    Overflow,
}

/// Why a watcher did not return a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchError {
    /// No change was available before the deadline.
    Timeout,
    /// The subscription stopped. Create a new watcher to resume.
    Stopped,
}

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Timeout => "no MIDI port change available",
            Self::Stopped => "MIDI port watcher stopped",
        })
    }
}

impl std::error::Error for WatchError {}

const CAPACITY: usize = 64;

#[derive(Default)]
struct Pending {
    events: VecDeque<PortChange>,
    stopped: bool,
}

#[derive(Default)]
struct Queue {
    pending: Mutex<Pending>,
    ready: Condvar,
}

impl Queue {
    fn stop(&self) {
        self.pending.lock().unwrap().stopped = true;
        self.ready.notify_all();
    }

    fn next(&self, timeout: Option<Duration>) -> Result<PortChange, WatchError> {
        let pending = self.pending.lock().unwrap();
        let empty = |p: &mut Pending| p.events.is_empty() && !p.stopped;
        let mut pending = match timeout {
            Some(d) => self.ready.wait_timeout_while(pending, d, empty).unwrap().0,
            None => self.ready.wait_while(pending, empty).unwrap(),
        };
        pending.events.pop_front().ok_or(if pending.stopped {
            WatchError::Stopped
        } else {
            WatchError::Timeout
        })
    }
}

pub(crate) struct Sender(Arc<Queue>);
pub(crate) type Notifier = Arc<Sender>;

impl Sender {
    pub(crate) fn send(&self, change: PortChange) {
        let mut pending = self.0.pending.lock().unwrap();
        if pending.stopped {
            return;
        }
        // Never wait for the consumer or silently discard a removal.
        if pending.events.len() == CAPACITY {
            pending.events.clear();
            pending.events.push_back(PortChange::Overflow);
        }
        pending.events.push_back(change);
        self.0.ready.notify_one();
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// A way to interrupt a blocking wait without keeping a subscription alive.
#[derive(Clone)]
pub struct WatchStopHandle(Weak<Queue>);

impl WatchStopHandle {
    /// Stop accepting changes and wake waiters. After draining any pending
    /// events, waits return `WatchError::Stopped`. Drop the watcher to unsubscribe.
    pub fn stop(&self) {
        if let Some(queue) = self.0.upgrade() {
            queue.stop();
        }
    }
}

/// An opt-in subscription for ALSA, CoreMIDI and Windows with `winrt`.
///
/// An initial notification is not guaranteed. Native APIs can coalesce changes,
/// so an unchanged snapshot alone isn't proof that a connection is still alive.
/// Do not reopen all ports on every event: opening a connection can itself
/// generate notifications.
///
/// ```no_run
/// use midir::{ext::PortWatcher, MidiInput, MidiOutput};
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let watcher = PortWatcher::new()?;
/// let input = MidiInput::new("Inputs")?;
/// let output = MidiOutput::new("Outputs")?;
/// loop {
///     println!("{} in, {} out", input.port_count(), output.port_count());
///     println!("{:?}", watcher.wait()?);
/// }
/// # }
/// ```
#[must_use = "dropping the watcher unsubscribes from port changes"]
pub struct PortWatcher {
    queue: Arc<Queue>,
    _subscription: backend::PortSubscription,
}

impl PortWatcher {
    /// Start watching both directions. Drop the watcher to unsubscribe.
    ///
    /// On CoreMIDI, the first client in the process determines the notification
    /// run loop. Create the watcher first, or enable `coremidi_watch` so that
    /// `MidiInput` and `MidiOutput` reserve midir's loop when created first.
    /// If midir cannot host notifications, this returns `InitError`.
    pub fn new() -> Result<Self, InitError> {
        let queue = Arc::new(Queue::default());
        let subscription = backend::PortSubscription::new(Arc::new(Sender(queue.clone())))?;
        Ok(Self {
            queue,
            _subscription: subscription,
        })
    }

    /// Wait for a change or subscription shutdown.
    pub fn wait(&self) -> Result<PortChange, WatchError> {
        self.queue.next(None)
    }

    /// Wait at most `timeout` for a change.
    pub fn wait_timeout(&self, timeout: Duration) -> Result<PortChange, WatchError> {
        self.queue.next(Some(timeout))
    }

    /// Get the next change without waiting, or `WatchError::Timeout` if empty.
    pub fn try_wait(&self) -> Result<PortChange, WatchError> {
        self.wait_timeout(Duration::ZERO)
    }

    /// Obtain a handle to interrupt this watcher from another thread.
    pub fn stop_handle(&self) -> WatchStopHandle {
        WatchStopHandle(Arc::downgrade(&self.queue))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_is_explicit_and_a_later_removal_survives() {
        let queue = Arc::new(Queue::default());
        let sender = Sender(queue.clone());
        assert_eq!(queue.next(Some(Duration::ZERO)), Err(WatchError::Timeout));
        for _ in 0..CAPACITY {
            sender.send(PortChange::Rescan);
        }
        let removal = PortChange::Removed {
            id: "old".into(),
            direction: None,
        };
        sender.send(removal.clone());
        drop(sender);
        assert_eq!(queue.next(None), Ok(PortChange::Overflow));
        assert_eq!(queue.next(None), Ok(removal));
        assert_eq!(queue.next(None), Err(WatchError::Stopped));
    }

    #[test]
    fn cancellation_wakes_wait_and_does_not_retain_the_queue() {
        let queue = Arc::new(Queue::default());
        let stop = WatchStopHandle(Arc::downgrade(&queue));
        let waiting = std::thread::spawn(move || queue.next(None));
        stop.stop();
        assert_eq!(waiting.join().unwrap(), Err(WatchError::Stopped));
        assert!(stop.0.upgrade().is_none());
    }
}
