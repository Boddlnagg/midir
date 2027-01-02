use crate::ext::{EventLoss, Notifier, PortChange};
use std::os::unix::{io::AsRawFd, net::UnixStream};
use std::thread::{Builder, JoinHandle};

use alsa::poll::{poll, pollfd, Descriptors, Flags};
use alsa::seq::{Addr, EventType, PortCap, PortSubscribe, PortType};
use alsa::{Direction, Seq};

use crate::InitError;

pub(crate) struct PortSubscription {
    wake: UnixStream,
    worker: Option<JoinHandle<()>>,
}

impl PortSubscription {
    pub(crate) fn new(notify: Notifier) -> Result<Self, InitError> {
        let seq = Seq::open(None, Some(Direction::Capture), true).map_err(|_| InitError)?;
        // This sink is for kernel announcements, not a visible MIDI destination.
        let port = seq
            .create_simple_port(
                c"midir port watcher",
                PortCap::WRITE | PortCap::SUBS_WRITE | PortCap::NO_EXPORT,
                PortType::empty(),
            )
            .map_err(|_| InitError)?;
        let sub = PortSubscribe::empty().map_err(|_| InitError)?;
        sub.set_sender(Addr::system_announce());
        sub.set_dest(Addr {
            client: seq.client_id().map_err(|_| InitError)?,
            port,
        });
        seq.subscribe_port(&sub).map_err(|_| InitError)?;

        let (wake, stop) = UnixStream::pair().map_err(|_| InitError)?;
        let mut fds = (&seq, Some(Direction::Capture))
            .get()
            .map_err(|_| InitError)?;
        fds.push(pollfd {
            fd: stop.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let worker = Builder::new()
            .name("midir port watcher".into())
            .spawn(move || {
                let _stop = stop;
                if let Err(e) = watch(&seq, &mut fds, notify) {
                    log::error!("ALSA port watcher stopped: {e}");
                }
            })
            .map_err(|_| InitError)?;
        Ok(Self {
            wake,
            worker: Some(worker),
        })
    }
}

impl Drop for PortSubscription {
    fn drop(&mut self) {
        let _ = self.wake.shutdown(std::net::Shutdown::Write);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn watch(seq: &Seq, fds: &mut [pollfd], notify: Notifier) -> alsa::Result<()> {
    let mut input = seq.input();
    let mut pending = false;
    loop {
        // A read may have buffered more events inside alsa-lib. Check the stop
        // socket even then, so sustained port churn can't starve shutdown.
        match poll(fds, if pending { 0 } else { -1 }) {
            Err(e) if e.errno() == libc::EINTR => continue,
            result => result?,
        };
        let (stop, inputs) = fds.split_last().unwrap();
        if stop.revents != 0 {
            return Ok(());
        }
        let revents = (seq, Some(Direction::Capture)).revents(inputs)?;
        if revents.intersects(Flags::HUP | Flags::NVAL) {
            return Ok(());
        }
        match input.event_input() {
            Ok(event) => {
                // On PortExit the address is already invalid (or even reused).
                // Never query the vanished port to decide whether to notify.
                if event.get_source() == Addr::system_announce() {
                    if let Some(change) = announcement(event.get_type(), event.get_data()) {
                        notify.send(change);
                    }
                }
            }
            Err(e) if e.errno() == libc::ENOSPC => {
                notify.send(PortChange::EventsLost(EventLoss::BackendOverflow));
            }
            Err(e) if e.errno() == libc::ENOTSUP => {
                notify.send(PortChange::EventsLost(EventLoss::Undecodable));
            }
            Err(e) if e.errno() == libc::EINTR => {}
            Err(e) if e.errno() == libc::EAGAIN => {
                if revents.contains(Flags::ERR) {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
        pending = input.event_input_pending(false)? != 0;
    }
}

fn announcement(kind: EventType, addr: Option<Addr>) -> Option<PortChange> {
    // The announcement contains the address but not the port capabilities.
    let id = || addr.map(|addr| format!("{}:{}", addr.client, addr.port));
    Some(match kind {
        EventType::PortStart => PortChange::Added {
            id: id(),
            direction: None,
        },
        EventType::PortExit => PortChange::Removed {
            id: id(),
            direction: None,
        },
        EventType::PortChange => PortChange::Changed {
            id: id(),
            direction: None,
        },
        EventType::ClientChange => PortChange::TopologyChanged,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_address_does_not_erase_the_kind_of_change() {
        assert_eq!(
            announcement(EventType::PortExit, None),
            Some(PortChange::Removed {
                id: None,
                direction: None
            }),
        );
        assert_eq!(
            announcement(EventType::ClientChange, None),
            Some(PortChange::TopologyChanged)
        );
    }
}
