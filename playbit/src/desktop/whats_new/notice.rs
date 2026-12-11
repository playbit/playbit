use crate::desktop::update;
use crate::engine::{
    Result,
    installation::{self, Installation},
};
use crate::release_channel::ReleaseChannel;
use std::{fs::File, io};

const ACKNOWLEDGED: &str = "whats-new.json";

#[derive(Clone)]
pub(in crate::desktop) struct Notice {
    installation: Installation,
    sequence: u64,
}

/// Run on the background executor after presenting the shell.
pub(in crate::desktop) fn pending() -> Result<Option<Notice>> {
    if crate::RELEASE_SEQUENCE == 0 {
        return Ok(None);
    }
    let Some(installation) = Installation::for_executable(&std::env::current_exe()?)? else {
        return Ok(None);
    };
    Notice { installation, sequence: crate::RELEASE_SEQUENCE }
        .pending(crate::engine::profile::current().1)
}

impl Notice {
    #[cfg(test)]
    pub(in crate::desktop) fn for_test(state: std::path::PathBuf) -> Self {
        Self { installation: Installation { app: state.join("Playbit.app"), state }, sequence: 1 }
    }

    fn pending(self, channel: ReleaseChannel) -> Result<Option<Self>> {
        let _lock = self.lock()?;
        let acknowledged = match self.acknowledged()? {
            Some(sequence) => sequence,
            None => {
                // The updater records the previous bundle even for releases that
                // predate this preference. A new installation starts acknowledged.
                let sequence = update::previous_sequence(&self.installation, channel)?
                    .unwrap_or(self.sequence)
                    .min(self.sequence);
                self.installation.write(ACKNOWLEDGED, &serde_json::to_vec(&sequence)?)?;
                sequence
            }
        };
        Ok((acknowledged < self.sequence).then_some(self))
    }

    pub(in crate::desktop) fn dismiss(&self) -> Result<()> {
        let _lock = self.lock()?;
        // Another process may already have acknowledged a newer release.
        if self.acknowledged()?.is_none_or(|sequence| sequence < self.sequence) {
            self.installation.write(ACKNOWLEDGED, &serde_json::to_vec(&self.sequence)?)?;
        }
        Ok(())
    }

    fn lock(&self) -> Result<File> {
        self.installation.open()?;
        let file = self.installation.file("whats-new.lock")?;
        file.lock()?;
        Ok(file)
    }

    fn acknowledged(&self) -> Result<Option<u64>> {
        let bytes = match installation::read(&self.installation.state.join(ACKNOWLEDGED), 32) {
            Ok(bytes) => bytes,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let sequence = serde_json::from_slice(&bytes)?;
        if sequence > installation::MAX_RELEASE_SEQUENCE {
            return Err("Invalid acknowledged release sequence".into());
        }
        Ok(Some(sequence))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_persists_through_relaunch_and_dismissal_only_covers_its_release() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let installation = Installation {
            app: directory.path().join("Playbit.app"),
            state: directory.path().join("state"),
        };
        let launch = |sequence| {
            Notice { installation: installation.clone(), sequence }.pending(ReleaseChannel::Public)
        };
        assert!(launch(7)?.is_none());
        let previous = launch(8)?.expect("manual update");
        assert!(launch(8)?.is_some());
        let current = launch(9)?.expect("skipped acknowledgement");
        current.dismiss()?;
        previous.dismiss()?;
        assert!(launch(9)?.is_none());
        assert!(launch(7)?.is_none());
        assert!(launch(10)?.is_some());
        Ok(())
    }

    #[test]
    fn first_launch_after_a_legacy_update_uses_the_installed_bundle() -> Result<()> {
        for (phase, running, pending) in [("Ready", 7, false), ("Installed", 8, true)] {
            let directory = tempfile::tempdir()?;
            let installation = Installation {
                app: directory.path().join("Playbit.app"),
                state: directory.path().join("state"),
            };
            installation.open()?;
            let journal = serde_json::json!({
                "channel": "public", "phase": phase,
                "from": { "app_version": "0.1.7", "sequence": 7 },
                "to": { "app_version": "0.1.8", "sequence": 8 },
            });
            installation.write("journal.json", &serde_json::to_vec(&journal)?)?;
            let release = Notice { installation, sequence: running };
            assert_eq!(release.clone().pending(ReleaseChannel::Public)?.is_some(), pending);
            if pending {
                release.dismiss()?;
                assert!(release.pending(ReleaseChannel::Public)?.is_none());
            }
        }
        Ok(())
    }
}
