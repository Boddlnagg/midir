use std::collections::HashMap;
use std::hash::Hash;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::Builder;
use std::time::Duration;

use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopRunResult};
use coremidi::{
    AnyObject, Client, Destination, Destinations, Notification, Object, Source, Sources,
};

use crate::ext::{Notifier, PortChange, PortDirection};
use crate::InitError;

#[derive(Default)]
struct Registry {
    subscribers: Vec<(Arc<()>, Notifier)>,
    endpoints: Endpoints,
}

// Notifications use the run loop of the first CoreMIDI client in the process.
// Keep one client on a dedicated run loop. Only the thread keeps the registry
// alive. A new thread cannot reclaim an already-selected run loop.
static REGISTRY: OnceLock<Weak<Mutex<Registry>>> = OnceLock::new();

fn registry() -> &'static Weak<Mutex<Registry>> {
    REGISTRY.get_or_init(|| start().unwrap_or_default())
}

#[cfg(feature = "coremidi_watch")]
pub(super) fn prepare() {
    // MIDI I/O still works if another library initialized CoreMIDI first and we
    // cannot host notifications. PortSubscription::new reports that failure.
    registry();
}

pub(crate) struct PortSubscription {
    registry: Weak<Mutex<Registry>>,
    id: Arc<()>,
}

impl PortSubscription {
    pub(crate) fn new(notify: Notifier) -> Result<Self, InitError> {
        let registry = registry().clone();
        let active = registry.upgrade().ok_or(InitError)?;
        let mut active = active.lock().unwrap();
        if active.subscribers.is_empty() {
            active.endpoints = Endpoints::snapshot();
        }
        let id = Arc::new(());
        active.subscribers.push((id.clone(), notify));
        Ok(Self { registry, id })
    }
}

impl Drop for PortSubscription {
    fn drop(&mut self) {
        if let Some(active) = self.registry.upgrade() {
            let mut active = active.lock().unwrap();
            active
                .subscribers
                .retain(|(id, _)| !Arc::ptr_eq(id, &self.id));
            if active.subscribers.is_empty() {
                active.endpoints = Endpoints::default();
            }
        }
    }
}

fn start() -> Result<Weak<Mutex<Registry>>, InitError> {
    let (ready, started) = sync_channel(1);
    Builder::new()
        .name("midir port watcher".into())
        .spawn(move || {
            let active = Arc::new(Mutex::new(Registry::default()));
            let registry = Arc::downgrade(&active);
            let callback = move |event: &Notification| {
                if let Some(active) = registry.upgrade() {
                    let mut active = active.lock().unwrap();
                    if !active.subscribers.is_empty() {
                        if let Some(change) = active.endpoints.change(event) {
                            for (_, notify) in &active.subscribers {
                                notify.send(change.clone());
                            }
                        }
                    }
                }
            };
            if let Ok(_client) = Client::new_with_notifications("midir port watcher", callback) {
                // Client creation may succeed even when the notification source
                // belongs to another thread. This fresh run loop has no other
                // sources; don't report success if CoreMIDI left it empty.
                let result =
                    CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, Duration::ZERO, false);
                if result == CFRunLoopRunResult::TimedOut
                    && ready.send(Arc::downgrade(&active)).is_ok()
                {
                    CFRunLoop::run_current();
                }
            }
        })
        .map_err(|_| InitError)?;
    started.recv().map_err(|_| InitError)
}

#[derive(Default)]
struct Endpoints {
    sources: HashMap<Source, u32>,
    destinations: HashMap<Destination, u32>,
}

impl Endpoints {
    fn snapshot() -> Self {
        fn known_ids<E: AsRef<Object> + Eq + Hash>(
            endpoints: impl IntoIterator<Item = E>,
        ) -> HashMap<E, u32> {
            endpoints
                .into_iter()
                .filter_map(|endpoint| endpoint_id(&endpoint).map(|id| (endpoint, id)))
                .collect()
        }

        Self {
            sources: known_ids(Sources),
            destinations: known_ids(Destinations),
        }
    }

    fn change(&mut self, notification: &Notification) -> Option<PortChange> {
        let (event, object) = match notification {
            // A setup change can arrive before the individual removal. A fresh
            // snapshot would lose exactly the IDs those removals need.
            Notification::SetupChanged => return Some(PortChange::TopologyChanged),
            Notification::ObjectAdded(info) => (EndpointEvent::Added, &info.child),
            Notification::ObjectRemoved(info) => (EndpointEvent::Removed, &info.child),
            Notification::PropertyChanged(info) => (EndpointEvent::Changed, &info.object),
            _ => return None,
        };
        Some(match object {
            AnyObject::Source(source) => endpoint_change(
                &mut self.sources,
                source,
                PortDirection::Input,
                event,
                endpoint_id,
            ),
            AnyObject::Destination(destination) => endpoint_change(
                &mut self.destinations,
                destination,
                PortDirection::Output,
                event,
                endpoint_id,
            ),
            // Device or entity properties can affect endpoint display names. External
            // objects describe the setup, not ports returned by Sources/Destinations.
            _ => PortChange::TopologyChanged,
        })
    }
}

enum EndpointEvent {
    Added,
    Removed,
    Changed,
}

fn endpoint_change<E: Clone + Eq + Hash>(
    ids: &mut HashMap<E, u32>,
    endpoint: &E,
    direction: PortDirection,
    event: EndpointEvent,
    id_of: impl FnOnce(&E) -> Option<u32>,
) -> PortChange {
    let id = match event {
        // CoreMIDI may have already disposed this endpoint. Never query it.
        EndpointEvent::Removed => ids.remove(endpoint),
        EndpointEvent::Added | EndpointEvent::Changed => {
            let id = id_of(endpoint);
            // A property event can arrive after disposal. If the ID is
            // unreadable, keep the last readable ID for the removal.
            if let Some(id) = id {
                ids.insert(endpoint.clone(), id);
            }
            id
        }
    }
    .map(|id| id.to_string());
    let direction = Some(direction);
    match event {
        EndpointEvent::Added => PortChange::Added { id, direction },
        EndpointEvent::Removed => PortChange::Removed { id, direction },
        EndpointEvent::Changed => PortChange::Changed { id, direction },
    }
}

fn endpoint_id(endpoint: &impl AsRef<Object>) -> Option<u32> {
    // Use the same unsigned CoreMIDI unique ID as Midi{Input,Output}Port::id,
    // but don't use the port API's fallback ID when the property is unreadable.
    endpoint.as_ref().unique_id()
}

#[cfg(test)]
mod tests {
    use super::{endpoint_change, EndpointEvent, HashMap, PortChange, PortDirection};

    #[test]
    fn endpoint_change_keeps_last_readable_id_until_removal() {
        let mut ids = HashMap::new();
        let output = PortDirection::Output;
        assert_eq!(
            endpoint_change(&mut ids, &1, output, EndpointEvent::Added, |_| Some(
                u32::MAX
            )),
            PortChange::Added {
                id: Some("4294967295".into()),
                direction: Some(output)
            },
        );
        assert_eq!(
            endpoint_change(&mut ids, &1, output, EndpointEvent::Changed, |_| Some(51)),
            PortChange::Changed {
                id: Some("51".into()),
                direction: Some(output)
            },
        );
        assert_eq!(
            endpoint_change(&mut ids, &1, output, EndpointEvent::Changed, |_| None),
            PortChange::Changed {
                id: None,
                direction: Some(output),
            },
        );
        assert_eq!(
            endpoint_change(
                &mut ids,
                &1,
                output,
                EndpointEvent::Removed,
                |_| unreachable!()
            ),
            PortChange::Removed {
                id: Some("51".into()),
                direction: Some(output)
            },
        );
        assert_eq!(
            endpoint_change(
                &mut ids,
                &1,
                output,
                EndpointEvent::Removed,
                |_| unreachable!()
            ),
            PortChange::Removed {
                id: None,
                direction: Some(output),
            },
        );
    }

    #[test]
    fn endpoint_change_learns_late_id_for_removal() {
        let mut ids = HashMap::new();
        let input = PortDirection::Input;
        assert_eq!(
            endpoint_change(&mut ids, &1, input, EndpointEvent::Added, |_| None),
            PortChange::Added {
                id: None,
                direction: Some(input),
            },
        );
        assert_eq!(
            endpoint_change(&mut ids, &1, input, EndpointEvent::Changed, |_| Some(42)),
            PortChange::Changed {
                id: Some("42".into()),
                direction: Some(input),
            },
        );
        assert_eq!(
            endpoint_change(
                &mut ids,
                &1,
                input,
                EndpointEvent::Removed,
                |_| unreachable!()
            ),
            PortChange::Removed {
                id: Some("42".into()),
                direction: Some(input),
            },
        );
    }
}
