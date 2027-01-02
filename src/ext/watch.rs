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

/// Why a watcher could not deliver a complete sequence of changes.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLoss {
    /// The application fell behind. `dropped` counts evicted notifications
    /// since the last report; the newest notifications are still queued.
    QueueOverflow { dropped: usize },
    /// The native event buffer overran before midir could read it.
    BackendOverflow,
    /// The backend consumed an event but could not decode its kind.
    Undecodable,
}

/// A native topology notification, not a snapshot of the current port list.
///
/// IDs match `MidiInputPort::id` and `MidiOutputPort::id` and may be reused.
/// `id: None` means the endpoint could not be identified, not that events
/// were dropped. `direction: None` means to consider both directions (e.g. ALSA).
/// Notifications can include inaccessible ports or duplicates. Subscribe before
/// enumerating, and reconcile against the current port list after a change.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortChange {
    /// An endpoint appeared.
    Added {
        id: Option<String>,
        direction: Option<PortDirection>,
    },
    /// Retire this attachment even if the ID already exists again. Without
    /// an ID, check all connections in the indicated direction.
    Removed {
        id: Option<String>,
        direction: Option<PortDirection>,
    },
    /// Endpoint properties or capabilities may have changed.
    Changed {
        id: Option<String>,
        direction: Option<PortDirection>,
    },
    /// The MIDI setup or a parent device changed, possibly affecting several
    /// ports (for example, an ALSA client was renamed).
    TopologyChanged,
    /// Changes may be missing. Reconcile the list and check existing connections too.
    EventsLost(EventLoss),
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

const CAPACITY: usize = 1024;

#[derive(Default)]
struct Pending {
    events: VecDeque<PortChange>,
    dropped: usize,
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
        if pending.dropped != 0 {
            return Ok(PortChange::EventsLost(EventLoss::QueueOverflow {
                dropped: std::mem::take(&mut pending.dropped),
            }));
        }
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
    pub(crate) fn stop(&self) {
        self.0.stop();
    }

    pub(crate) fn send(&self, change: PortChange) {
        let mut pending = self.0.pending.lock().unwrap();
        if pending.stopped {
            return;
        }
        // Never wait for the consumer or silently discard a removal.
        if pending.events.len() == CAPACITY {
            pending.events.pop_front();
            pending.dropped = pending.dropped.saturating_add(1);
        }
        pending.events.push_back(change);
        self.0.ready.notify_one();
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop();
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

/// An opt-in subscription for ALSA, CoreMIDI and Windows with `winrt` or `winmidi2`.
///
/// The watcher keeps the latest 1,024 unread notifications. If it falls behind,
/// the next wait reports the number evicted before returning retained events.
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
    ///
    /// On Windows, initial discovery is not a change. WinRT waits for both
    /// directions; `winmidi2` shares the watcher's initial list with port
    /// enumeration. Startup returns `InitError` on timeout (ten seconds) or
    /// early shutdown. Enumerate ports after subscribing to get the current list.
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
    fn overflow_reports_only_evicted_events_before_the_retained_tail() {
        let queue = Arc::new(Queue::default());
        let sender = Sender(queue.clone());
        assert_eq!(queue.next(Some(Duration::ZERO)), Err(WatchError::Timeout));
        let removal = |n: usize| PortChange::Removed {
            id: Some(n.to_string()),
            direction: None,
        };
        for n in 0..CAPACITY {
            sender.send(removal(n));
        }
        assert_eq!(queue.next(None), Ok(removal(0)));
        for n in CAPACITY..CAPACITY + 4 {
            sender.send(removal(n));
        }
        let overflow = |dropped| Ok(PortChange::EventsLost(EventLoss::QueueOverflow { dropped }));
        assert_eq!(queue.next(None), overflow(3));
        assert_eq!(queue.next(None), Ok(removal(4)));
        sender.send(removal(CAPACITY + 4));
        sender.send(removal(CAPACITY + 5));
        drop(sender);
        assert_eq!(queue.next(None), overflow(1));
        for n in 6..CAPACITY + 6 {
            assert_eq!(queue.next(None), Ok(removal(n)));
        }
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
