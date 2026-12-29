use super::{
    Capture, CaptureEvent, MAX_JOBS,
    spool::{self, Job},
};
use anyhow::Result;
use std::{
    fs,
    time::{Duration, Instant},
};

impl Capture {
    pub(super) fn recover(&mut self) -> Result<()> {
        let mut protect = std::collections::HashSet::new();
        let mut keep_runs = false;
        let mut examined = 0;
        // Recovery runs before IPC starts. Several saves can share one encoder.
        let writer_deadline = Instant::now() + Duration::from_secs(4);
        for entry in fs::read_dir(self.spool.join("jobs"))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name
                .strip_prefix(spool::RETIRED)
                .is_some_and(spool::valid_id)
            {
                if let Err(e) =
                    spool::cleanup_retired(&entry.path(), |pins| fs::remove_dir_all(pins))
                {
                    self.events.push(CaptureEvent::Error(format!(
                        "Cleaning completed export: {e}"
                    )));
                }
                continue;
            }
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
            if let Err(e) = job.recover(&run, writer_deadline) {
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
                let run = entry.path();
                // Unsaved replay can expire on a later launch. Never wait for it.
                #[cfg(target_os = "linux")]
                if spool::wait_for_writer(&run, Instant::now()).is_err() {
                    continue;
                }
                fs::remove_dir_all(run)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn saves_share_one_writer_wait_and_retry_the_original_ranges() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        let id = spool::id();
        let run = root.path().join("spool/runs").join(&id);
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&run)?;
        let writer = spool::writer_lease(&run)?;
        let session = Job::create(&jobs, "Session", id.clone(), 0, None, None)?;
        let clip = Job::create(&jobs, "Clip", id, 0, Some(1.5), None)?;
        fs::write(run.join("p000000000.ts"), b"first")?;
        let restart = || Capture::new(root.path().to_owned(), root.path().to_owned());

        let start = Instant::now();
        let capture = restart()?;
        // Allow three seconds of scheduling slack on top of one full wait.
        let elapsed = start.elapsed();
        assert!(
            (Duration::from_secs(4)..Duration::from_secs(7)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert_eq!(capture.jobs.len(), 2);
        assert!(capture.jobs.iter().all(|job| job.failed));
        assert!(capture.check_update_exports(false).is_err());
        assert_eq!(Job::load(session.dir.clone())?.intent.end, None);
        assert_eq!(Job::load(clip.dir.clone())?.intent.end, Some(1.5));
        assert_eq!(fs::read(run.join("p000000000.ts"))?, b"first");
        drop(capture);

        fs::write(run.join("p000000001.ts"), b"late")?;
        drop(writer);
        let capture = restart()?;
        assert_eq!(capture.jobs.len(), 2);
        assert!(capture.jobs.iter().all(Job::ready));
        assert_eq!(Job::load(session.dir.clone())?.intent.end, Some(2.));
        assert_eq!(Job::load(clip.dir.clone())?.intent.end, Some(1.5));
        for job in [session, clip] {
            assert_eq!(fs::read(job.dir.join("p000000001.ts"))?, b"late");
        }
        assert!(!run.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replay_cleanup_skips_a_live_writer_without_waiting() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runs = root.path().join("spool/runs");
        let run = runs.join(spool::id());
        let legacy = runs.join(spool::id());
        fs::create_dir_all(&run)?;
        fs::create_dir(&legacy)?;
        let writer = spool::writer_lease(&run)?;
        fs::write(run.join("p000000000.ts"), b"replay")?;
        let restart = || Capture::new(root.path().to_owned(), root.path().to_owned());
        let start = Instant::now();
        restart()?;
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(fs::read(run.join("p000000000.ts"))?, b"replay");
        assert!(!legacy.exists());
        drop(writer);
        restart()?;
        assert!(!run.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uncertain_writer_leases_preserve_saves_and_replay() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        let runs = root.path().join("spool/runs");
        let id = spool::id();
        let saved = runs.join(&id);
        let replay = runs.join(spool::id());
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&saved)?;
        fs::create_dir(&replay)?;
        let job = Job::create(&jobs, "Session", id, 0, None, None)?;
        let target = root.path().join("empty");
        for run in [&saved, &replay] {
            fs::write(run.join("p000000000.ts"), b"segment")?;
            fs::write(run.join("writer.lock"), b"unknown")?;
        }
        let check = || -> Result<()> {
            let capture = Capture::new(root.path().to_owned(), root.path().to_owned())?;
            assert!(capture.jobs[0].failed);
            assert_eq!(Job::load(job.dir.clone())?.intent.end, None);
            for run in [&saved, &replay] {
                assert_eq!(fs::read(run.join("p000000000.ts"))?, b"segment");
            }
            Ok(())
        };
        check()?;
        for run in [&saved, &replay] {
            let marker = run.join("writer.lock");
            fs::remove_file(&marker)?;
            std::os::unix::fs::symlink(&target, marker)?;
        }
        check()?; // Dangling links are not legacy runs.
        fs::write(target, b"")?;
        check()
    }

    #[test]
    fn recovery_preserves_both_copies_if_a_nonempty_pin_disagrees() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        let id = spool::id();
        let run = root.path().join("spool/runs").join(&id);
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&run)?;
        let job = Job::create(&jobs, "Session", id, 0, None, None)?;
        for n in 0..4 {
            let name = format!("p{n:09}.m4s");
            fs::write(run.join(&name), b"pinned")?;
            fs::hard_link(run.join(&name), job.dir.join(&name))?;
        }
        let restart = || Capture::new(root.path().to_owned(), root.path().to_owned());
        let tail = "p000000004.m4s";
        fs::write(run.join("init.mp4"), b"decoder")?;
        fs::write(job.dir.join("init.mp4"), b"decoder")?;
        fs::write(run.join(tail), b"original")?;
        for bad in [b"x".as_slice(), b"modified"] {
            fs::write(job.dir.join(tail), bad)?;
            assert!(restart()?.jobs[0].failed);
            assert_eq!(fs::read(run.join(tail))?, b"original");
            assert_eq!(fs::read(job.dir.join(tail))?, bad);
        }
        fs::write(job.dir.join(tail), b"original")?;
        fs::write(job.dir.join("init.mp4"), b"invalid")?;
        assert!(restart()?.jobs[0].failed);
        assert!(run.exists());
        fs::write(job.dir.join("init.mp4"), b"decoder")?;
        assert!(restart()?.jobs[0].ready());
        assert!(!run.exists());
        Ok(())
    }

    #[test]
    fn empty_pins_cannot_shadow_the_last_run_segment() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        let id = spool::id();
        let run = root.path().join("spool/runs").join(&id);
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&run)?;
        let job = Job::create(&jobs, "Session", id, 0, None, None)?;
        for n in 0..4 {
            fs::write(job.dir.join(format!("p{n:09}.ts")), b"pinned")?;
        }
        let tail = "p000000004.ts";
        fs::write(job.dir.join(tail), b"")?;
        fs::write(run.join(tail), b"")?;
        let restart = || Capture::new(root.path().to_owned(), root.path().to_owned());
        let capture = restart()?;
        assert!(capture.jobs[0].failed);
        assert!(run.exists());
        drop(capture);
        fs::write(run.join(tail), b"last segment")?;
        let capture = restart()?;
        assert!(capture.jobs[0].ready());
        assert_eq!(capture.jobs[0].intent.end, Some(5.));
        assert_eq!(fs::read(job.dir.join(tail))?, b"last segment");
        assert!(!run.exists());
        Ok(())
    }

    #[test]
    fn uncertain_run_format_preserves_the_open_session_and_unpinned_tail() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        let id = spool::id();
        let run = root.path().join("spool/runs").join(&id);
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&run)?;
        let job = Job::create(&jobs, "Session", id, 0, None, None)?;
        fs::write(job.dir.join("init.mp4"), b"decoder configuration")?;
        for n in 0..4 {
            fs::write(job.dir.join(format!("p{n:09}.m4s")), b"pinned")?;
        }
        let tail = "p000000004.m4s";
        fs::write(run.join(tail), b"last fragment")?;
        fs::create_dir(run.join("init.mp4"))?;

        let restart = || Capture::new(root.path().to_owned(), root.path().to_owned());
        let capture = restart()?;
        assert!(capture.jobs[0].failed);
        assert_eq!(Job::load(job.dir.clone())?.intent.end, None);
        assert_eq!(fs::read(run.join(tail))?, b"last fragment");
        drop(capture);

        // The job's pinned decoder configuration suffices when the run's is gone.
        fs::remove_dir(run.join("init.mp4"))?;
        let capture = restart()?;
        assert!(capture.jobs[0].ready());
        assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(5.));
        assert_eq!(fs::read(job.dir.join(tail))?, b"last fragment");
        assert!(!run.exists());
        Ok(())
    }

    #[test]
    fn transport_pins_cannot_replace_missing_fragments_during_recovery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        let id = spool::id();
        let run = root.path().join("spool/runs").join(&id);
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&run)?;
        let job = Job::create(&jobs, "Session", id, 7, None, None)?;
        fs::write(job.dir.join("p000000007.ts"), b"wrong format")?;
        fs::write(run.join("init.mp4"), b"decoder configuration")?;
        fs::write(run.join("p000000008.m4s"), b"surviving fragment")?;

        let capture = Capture::new(root.path().to_owned(), root.path().to_owned())?;
        assert!(capture.jobs[0].failed);
        assert_eq!(capture.jobs[0].next, 7);
        assert_eq!(
            fs::read(job.dir.join("init.mp4"))?,
            b"decoder configuration"
        );
        assert_eq!(fs::read(run.join("p000000008.m4s"))?, b"surviving fragment");
        Ok(())
    }

    #[test]
    fn recovery_protects_the_run_until_a_gap_is_repaired() -> Result<()> {
        let root = tempfile::tempdir()?;
        let spool = root.path().join("spool");
        let jobs = spool.join("jobs");
        let id = spool::id();
        let run = spool.join("runs").join(&id);
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&run)?;
        let job = Job::create(&jobs, "Clip", id, 7, Some(9.5), None)?;
        fs::write(job.dir.join("p000000010.ts"), b"outside the clip")?;
        fs::write(job.dir.join("p000000009.ts"), b"last")?;
        fs::write(job.dir.join("p000000007.ts"), b"first")?;
        fs::write(job.dir.join("p+00000008.ts"), b"not the missing file")?;
        fs::write(run.join("p000000010.ts"), b"outside the clip")?;

        let restart = || Capture::new(root.path().to_owned(), root.path().to_owned());
        let capture = restart()?;
        assert!(capture.jobs[0].failed);
        assert_eq!(capture.jobs[0].next, 8);
        assert!(run.join("p000000010.ts").is_file());
        drop(capture);

        fs::write(run.join("p000000008.ts"), b"middle")?;
        let capture = restart()?;
        assert!(capture.jobs[0].ready());
        assert_eq!(capture.jobs[0].next, 10);
        assert_eq!(capture.jobs[0].intent.end, Some(9.5));
        assert_eq!(fs::read(job.dir.join("p000000008.ts"))?, b"middle");
        assert!(!run.exists());
        Ok(())
    }
}
