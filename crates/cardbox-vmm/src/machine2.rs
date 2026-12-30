//! A [`Machine`] whose guest knows the time after a pause.
//!
//! The clocks of a guest stand still while it is suspended or the host
//! sleeps, and systems read the hardware clock only when they start. The
//! Guest Additions listen to a port that tells them the time (see
//! `devices::virtio::console`). A resumed machine is told by the port
//! itself; here is what the machine does not know: in which time its clock
//! runs, and that the host slept or its own clock was set.

use crate::devices::virtio::AgentHandle;
use crate::error::Result;
use crate::machine::{Machine, MachineOptions, RunReport};
use cardbox_core::{VmConfig, VmManager};
use std::ops::{Deref, DerefMut};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant, SystemTime};

const EVERY: Duration = Duration::from_secs(1);

/// A [`Machine`] in everything else.
pub struct Machine2(Machine);

impl Deref for Machine2 {
    type Target = Machine;
    fn deref(&self) -> &Machine {
        &self.0
    }
}

impl DerefMut for Machine2 {
    fn deref_mut(&mut self) -> &mut Machine {
        &mut self.0
    }
}

impl Machine2 {
    /// See [`Machine::from_config`].
    pub fn from_config(manager: &VmManager, cfg: &VmConfig, opts: MachineOptions) -> Result<Self> {
        let machine = Machine::from_config(manager, cfg, opts)?;
        if let Some(agent) = machine.agent() {
            agent.set_local(cfg.local_clock());
        }
        Ok(Machine2(machine))
    }

    /// See [`Machine::run`].
    pub fn run(&mut self) -> Result<RunReport> {
        let Some(agent) = self.0.agent() else {
            return self.0.run();
        };
        let (_running, stopped) = channel::<()>();
        std::thread::Builder::new()
            .name("cardbox-clock".into())
            .spawn(move || {
                let mut watch = Watch::new(Moment::now());
                // Until `_running` goes, with the end of the run.
                while stopped.recv_timeout(EVERY) == Err(RecvTimeoutError::Timeout) {
                    watch.check(Moment::now(), &agent);
                }
            })?;
        self.0.run()
    }
}

/// The two clocks of the host at one moment.
#[derive(Clone, Copy)]
struct Moment {
    steady: Instant,
    time: SystemTime,
}

impl Moment {
    fn now() -> Self {
        Moment {
            steady: Instant::now(),
            time: SystemTime::now(),
        }
    }
}

struct Watch {
    last: Moment,
}

impl Watch {
    fn new(now: Moment) -> Self {
        Watch { last: now }
    }

    fn check(&mut self, now: Moment, agent: &AgentHandle) {
        if self.jumped(now) {
            log::info!("the host slept, or its clock changed");
            agent.tell_time();
        }
    }

    /// Whether the guest may have lost the time since the last check. While
    /// the host sleeps [`Instant`] stands still on Linux and macOS, and on
    /// Windows it goes on: there the check comes late. Telling the time once
    /// too often does no harm.
    fn jumped(&mut self, now: Moment) -> bool {
        let steady = now.steady.saturating_duration_since(self.last.steady);
        let time = now.time.duration_since(self.last.time);
        self.last = now;
        let changed = time.map_or(true, |t| t.abs_diff(steady) > Duration::from_millis(500));
        changed || steady > EVERY * 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sleep_of_the_host_is_noticed() {
        let ms = Duration::from_millis;
        let mut now = Moment::now();
        let mut watch = Watch::new(now);
        let mut after = |steady, time| {
            now.steady += steady;
            now.time += time;
            watch.jumped(now)
        };
        assert!(!after(ms(1000), ms(1000)));
        assert!(!after(ms(1300), ms(1310)), "a busy host");
        assert!(after(ms(1000), ms(61_000)), "slept, Linux and macOS");
        assert!(!after(ms(1000), ms(1000)), "told once");
        assert!(after(ms(61_000), ms(61_000)), "slept, Windows");
        assert!(!after(ms(1000), ms(1000)));
        now.time -= ms(3_600_000);
        now.steady += ms(1000);
        assert!(watch.jumped(now), "the clock of the host was set back");
        assert!(!watch.jumped(now));
    }
}
