use super::{
    Capture, CaptureEvent, MAX_JOBS,
    spool::{self, Job},
};
use anyhow::Result;
use std::fs;

impl Capture {
    pub(super) fn recover(&mut self) -> Result<()> {
        let mut protect = std::collections::HashSet::new();
        let mut keep_runs = false;
        let mut examined = 0;
        for entry in fs::read_dir(self.spool.join("jobs"))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !spool::managed_job(&name) {
                continue;
            }
            if examined == MAX_JOBS {
                self.events.push(CaptureEvent::Error("Additional saved export intents remain on disk for recovery on the next launch".into()));
                keep_runs = true;
                break;
            }
            examined += 1;
            let mut job = match Job::load(entry.path()) {
                Ok(job) => job,
                Err(e) => {
                    keep_runs = true;
                    self.events.push(CaptureEvent::Error(format!(
                        "Reading saved export {name}: {e:#}"
                    )));
                    continue;
                }
            };
            let run = self.spool.join("runs").join(&job.intent.run);
            if let Err(e) = job.recover(&run) {
                protect.insert(job.intent.run.clone());
                job.failed = true;
                self.events
                    .push(CaptureEvent::Error(format!("Recovering {name}: {e:#}")));
            }
            self.jobs.push(job);
        }
        if keep_runs {
            return Ok(());
        }
        for entry in fs::read_dir(self.spool.join("runs"))? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if entry.file_type()?.is_dir()
                && spool::valid_id(&name)
                && !protect.contains(name.as_ref())
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spool::Segments;

    #[test]
    fn recovery_keeps_the_requested_end_until_every_pin_succeeds() -> Result<()> {
        let root = tempfile::tempdir()?;
        let restart = || Capture::new(root.path().into(), root.path().into());
        let spool = restart()?.spool;
        let id = spool::id();
        let run = spool.join("runs").join(&id);
        let mut job = Job::create(
            &spool.join("jobs"),
            "Session",
            id,
            0,
            Some(6.25),
            None,
            vec![],
        )?;
        fs::create_dir(&run)?;
        for n in 0..4 {
            fs::write(run.join(Segments::Transport.part(n)), b"pinned")?;
        }
        job.pin(&run, 4)?;
        let gap = run.join(Segments::Transport.part(4));
        fs::write(run.join(Segments::Transport.part(5)), b"later")?;
        for empty in [false, true] {
            if empty {
                fs::write(&gap, b"")?;
            }
            let capture = restart()?;
            assert!(capture.jobs[0].failed && run.is_dir());
            assert!(capture.check_update_exports(false).is_err());
            assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(6.25));
        }
        fs::write(gap, b"repaired")?;
        fs::write(run.join(Segments::Transport.part(6)), b"last")?;
        assert!(restart()?.jobs[0].ready());
        assert_eq!(
            fs::read(job.dir.join(Segments::Transport.part(6)))?,
            b"last"
        );
        assert!(!run.exists());
        Ok(())
    }

    #[test]
    fn recovery_checks_the_run_and_uses_the_pinned_fragment_format() -> Result<()> {
        let root = tempfile::tempdir()?;
        let restart = || Capture::new(root.path().into(), root.path().into());
        let spool = restart()?.spool;
        let id = spool::id();
        let run = spool.join("runs").join(&id);
        let job = Job::create(&spool.join("jobs"), "Clip", id, 3, Some(4.5), None, vec![])?;
        fs::write(job.dir.join("init.mp4"), b"decoder")?;
        fs::write(job.dir.join(Segments::Fragmented.part(3)), b"pinned")?;
        fs::write(&run, b"not a directory")?;
        assert!(restart()?.jobs[0].failed);
        assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
        fs::remove_file(&run)?;
        fs::create_dir(&run)?;
        let tail = Segments::Fragmented.part(4);
        fs::write(run.join(&tail), b"last half")?;
        fs::create_dir(run.join("init.mp4"))?;
        assert!(restart()?.jobs[0].failed);
        assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
        fs::remove_dir(run.join("init.mp4"))?;
        assert!(restart()?.jobs[0].ready());
        assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
        assert_eq!(fs::read(job.dir.join(tail))?, b"last half");
        assert!(!run.exists());
        Ok(())
    }
}
