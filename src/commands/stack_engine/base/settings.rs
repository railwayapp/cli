//! What the program that starts the engine says about the machine it runs on: the flags of `railway stack serve`,
//! set once when it starts and read by every part that acts on them.
//!
//! Nothing here is guessed. A machine whose state, environment, network or Docker the engine may treat as its own is
//! one its caller says so of. Steps that change the machine itself (handing every variable to children, listening
//! on every address, stopping the machine's Docker, blocking networks) need their own flag AND a machine its
//! caller states is dedicated to the engine (`--dedicated-machine`, with `--machine-id`). Where the project sits
//! never changes that.

use std::path::PathBuf;
use std::sync::OnceLock;

/// The settings of this process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// This machine's identity. State on disk recorded under another identity came from another machine: it is
    /// adopted only when the caller rebinds the engine (`--machine-id`).
    pub machine_id: Option<String>,
    /// Keep the engine's state in `<project>/.railway/local` (`--state-in-project`).
    pub state_in_project: bool,
    /// Publish the project's routes on every address, not only on this machine's loopback (`--listen-all`).
    pub listen_all: bool,
    /// Directories whose subdirectories may be mounted into containers as volumes (`--volume-root`).
    pub volume_roots: Vec<PathBuf>,
    /// Children keep the engine's whole environment (`--pass-environment`).
    pub pass_environment: bool,
    /// The engine may stop the machine's Docker when the machine is about to stop (`--may-stop-docker`).
    pub may_stop_docker: bool,
    /// The caller stated that the machine is dedicated to the engine (`--dedicated-machine` with `--machine-id`,
    /// [`dedicated`]).
    pub dedicated: bool,
    /// This process is the prepare-to-stop of the project, run once by the machine before it stops
    /// (`--prepare-stop`), not an engine.
    pub prepare_stop: bool,
    /// Where the engine writes the machine's prepare-to-stop script, which the machine runs before it stops
    /// (`--prepare-stop-file`). None: no script is written.
    pub prepare_stop_file: Option<PathBuf>,
    /// Networks the machine and its containers may not open connections to (`--block-network`), each in its
    /// canonical CIDR form. Empty: nothing is blocked and no firewall is touched.
    pub block_networks: Vec<String>,
    /// The Railpack binary to build with, in place of the one on PATH or fetched (`--railpack`).
    pub railpack: Option<String>,
    /// Seconds every service has to become healthy, at least (`--start-timeout`).
    pub start_timeout: Option<u64>,
    /// A factor on every start budget, for a slow machine (`--start-timeout-scale`; `None`: 1).
    pub start_timeout_scale: Option<u64>,
    /// When the production image is built: `check` or `background` (`--production-build`; `None`: by the CPUs).
    pub production_build: Option<String>,
    /// This process is the daemon a counted session started in the background (`--detached`, the engine to itself).
    pub detached: bool,
    /// As the prepare-to-stop: the process is gone this many seconds after it began, whatever it is doing
    /// (`--deadline-secs`). `None`: no forced exit.
    pub deadline_secs: Option<u64>,
    /// The deadline written into the prepare-to-stop script (`--prepare-stop-deadline-secs`). `None`: none.
    pub prepare_stop_deadline_secs: Option<u64>,
    /// The directory where the engine's caller keeps records for it (`--records-dir`): `seed.json`, `origin.json`,
    /// `clone.json`. `None`: none is read.
    pub records_dir: Option<PathBuf>,
    /// Files outside the project every take also vouches for (`--snapshot-file`).
    pub snapshot_files: Vec<PathBuf>,
    /// Directories outside the project every take also checks for writes, as data stores (`--snapshot-store`).
    pub snapshot_stores: Vec<PathBuf>,
    /// The resolvers containers are given while networks are blocked (`--dns`). Empty: Docker's default, the
    /// machine's own resolvers.
    pub dns: Vec<String>,
    /// Where a `--rebind` start writes its record for the caller (`--rebind-record`). `None`: it is not written.
    pub rebind_record: Option<PathBuf>,
    /// As the prepare-to-stop: stop the engine's own writers before the sync (`--quiet-writers`).
    pub quiet_writers: bool,
    /// As the prepare-to-stop: stop the machine's Docker last (`--stop-docker`; also needs `--may-stop-docker` on a
    /// dedicated machine).
    pub stop_docker: bool,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Sets this process's settings; the first call wins.
pub fn set(settings: Settings) {
    let _ = SETTINGS.set(settings);
}

/// This process's settings, or none at all when nothing set them (every client of the engine, and the tests).
pub fn get() -> Settings {
    SETTINGS.get().cloned().unwrap_or_default()
}

/// Whether this process is an engine (or its prepare) that set its settings, rather than a client of one.
pub fn is_set() -> bool {
    SETTINGS.get().is_some()
}

/// Whether the machine counts as dedicated to the engine: the caller said so (`--dedicated-machine`) and named the
/// machine (`--machine-id`). Nothing else decides it: not where the project sits, and nothing about the machine.
pub fn dedicated(stated: bool, machine_id: Option<&str>) -> bool {
    stated && machine_id.is_some_and(|id| !id.trim().is_empty())
}

impl Settings {
    /// Children keep the whole environment: asked for, on a dedicated machine.
    pub fn passes_environment(&self) -> bool {
        self.pass_environment && self.dedicated
    }
    /// Routes on every address: asked for, on a dedicated machine.
    pub fn listens_on_all(&self) -> bool {
        self.listen_all && self.dedicated
    }
    /// The machine's Docker may be stopped: asked for, on a dedicated machine.
    pub fn stops_docker(&self) -> bool {
        self.may_stop_docker && self.dedicated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each step that changes the machine needs both its flag and a dedicated machine: the flag alone does nothing, and
    // a dedicated machine alone does nothing.
    #[test]
    fn a_flag_alone_or_a_dedicated_machine_alone_changes_nothing() {
        let all = Settings {
            pass_environment: true,
            listen_all: true,
            may_stop_docker: true,
            ..Settings::default()
        };
        let asks = |s: &Settings| [s.passes_environment(), s.listens_on_all(), s.stops_docker()];
        assert_eq!(asks(&all), [false; 3], "flags alone");
        let dedicated = Settings {
            dedicated: true,
            ..Settings::default()
        };
        assert_eq!(asks(&dedicated), [false; 3], "a dedicated machine alone");
        assert_eq!(
            asks(&Settings {
                dedicated: true,
                ..all
            }),
            [true; 3]
        );
        // Nothing set (a client, a person's own run): nothing at all.
        assert_eq!(asks(&get()), [false; 3]);
    }

    // Only the stated flag, with the machine's id, makes a machine dedicated; where the project sits neither grants
    // nor refuses it.
    #[test]
    fn only_the_stated_flag_makes_a_machine_dedicated() {
        assert!(!dedicated(false, Some("m-1")), "no flag");
        assert!(!dedicated(false, None), "nothing stated");
        assert!(!dedicated(true, None), "no machine id");
        assert!(!dedicated(true, Some("  ")), "an empty machine id");
        assert!(dedicated(true, Some("m-1")));
    }
}
