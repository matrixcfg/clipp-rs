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
        // Share one encoder drain interval across all saved jobs.
        let writer_deadline = Instant::now() + Duration::from_secs(4);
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
                // Unsaved replay runs need no startup wait, but a surviving
                // encoder may still be writing into one.
                #[cfg(unix)]
                if let Err(error) = super::unix::writer::wait(&entry.path(), Instant::now()) {
                    self.events.push(CaptureEvent::Error(format!(
                        "Retaining recording run {name}: {error:#}"
                    )));
                    continue;
                }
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

    #[cfg(unix)]
    #[test]
    fn recovery_preserves_the_tail_while_a_writer_drains() -> Result<()> {
        use crate::capture::unix::{encoding, spawn_ffmpeg};
        use clipp_protocol::VideoFormat;
        use std::io::Write;

        let root = tempfile::tempdir()?;
        let restart = || Capture::new(root.path().into(), root.path().into());
        let spool = restart()?.spool;
        let id = spool::id();
        let run = spool.join("runs").join(&id);
        fs::create_dir(&run)?;
        for n in 0..4 {
            fs::write(run.join(Segments::Transport.part(n)), b"pinned")?;
        }
        for kind in ["Session", "Clip"] {
            let mut job = Job::create(&spool.join("jobs"), kind, id.clone(), 0, Some(4.5), None)?;
            job.pin(&run, 4)?;
        }

        // A single frame at 2 fps is published only on EOF. Close the progress
        // reader as an abrupt exit would, holding stdin open to control drain.
        let ffmpeg = clipp_protocol::media::media_dir()?.join("ffmpeg");
        let mut cmd = encoding::command(&ffmpeg, "error");
        cmd.args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "gray",
            "-video_size",
            "32x32",
            "-framerate",
            "2",
            "-i",
            "pipe:0",
            "-start_number",
            "4",
            "-threads",
            "1",
        ]);
        encoding::software(&mut cmd, VideoFormat::H264, true);
        encoding::segments(&mut cmd, VideoFormat::H264);
        let mut writer = spawn_ffmpeg(cmd, &run)?;
        drop(writer.stderr.take());
        writer.stdin.as_mut().unwrap().write_all(&[128; 1024])?;
        let started = Instant::now();
        let mut capture = restart()?;
        let elapsed = started.elapsed();
        assert!(writer.try_wait()?.is_none());
        assert!(
            (Duration::from_secs(4)..Duration::from_secs(7)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert!(run.is_dir() && !run.join(Segments::Transport.part(4)).exists());
        assert_eq!(capture.jobs.len(), 2);
        for job in &capture.jobs {
            assert!(job.failed && !job.ready());
            assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
        }
        let errors = capture.poll();
        assert_eq!(errors.len(), 2);
        for error in errors {
            assert!(
                matches!(error, CaptureEvent::Error(message) if message.contains("writer is still active"))
            );
        }
        assert!(capture.check_update_exports(false).is_err());
        assert!(capture.check_update_exports(true).is_err());
        drop(capture);

        drop(writer.stdin.take());
        let retry = restart()?;
        assert!(writer.wait()?.success());
        retry.check_update_exports(false)?;
        assert_eq!(retry.jobs.len(), 2);
        for job in &retry.jobs {
            assert!(job.ready());
            assert_eq!(job.next, 5);
            assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
            for n in 0..5 {
                assert!(fs::metadata(job.dir.join(Segments::Transport.part(n)))?.len() > 0);
            }
        }
        assert!(!run.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_writer_leases_preserve_the_run_and_legacy_runs_still_recover() -> Result<()> {
        let root = tempfile::tempdir()?;
        let restart = || Capture::new(root.path().into(), root.path().into());
        let spool = restart()?.spool;
        let id = spool::id();
        let run = spool.join("runs").join(&id);
        fs::create_dir(&run)?;
        let job = Job::create(&spool.join("jobs"), "Clip", id, 3, Some(4.5), None)?;
        fs::write(run.join(Segments::Transport.part(3)), b"complete")?;
        // The cleanup pass must also leave a live, unsaved replay alone.
        let replay = spool.join("runs").join(spool::id());
        fs::create_dir(&replay)?;
        let active = fs::File::create_new(replay.join("writer.lock"))?;
        active.try_lock()?;
        let lease = run.join("writer.lock");
        let blocked = || -> Result<()> {
            let capture = restart()?;
            assert!(capture.jobs[0].failed && run.is_dir());
            assert!(replay.is_dir());
            assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
            assert!(capture.check_update_exports(false).is_err());
            Ok(())
        };
        fs::create_dir(&lease)?;
        blocked()?;
        fs::remove_dir(&lease)?;
        std::os::unix::fs::symlink("missing", &lease)?;
        blocked()?;
        fs::remove_file(&lease)?;
        for marker in [b"local\n".as_slice(), b"unknown"] {
            fs::write(&lease, marker)?;
            blocked()?;
            assert_eq!(fs::read(&lease)?, marker);
        }
        fs::remove_file(&lease)?;
        let unrelated = root.path().join("unrelated");
        fs::write(&unrelated, b"")?;
        fs::hard_link(&unrelated, &lease)?;
        blocked()?;
        fs::remove_file(&lease)?;
        assert!(restart()?.jobs[0].ready());
        assert_eq!(Job::load(job.dir)?.intent.end, Some(4.0));
        assert!(!run.exists() && replay.is_dir() && unrelated.is_file());
        drop(active);
        restart()?;
        assert!(!replay.exists());
        Ok(())
    }

    #[test]
    fn recovery_keeps_the_requested_end_until_every_pin_succeeds() -> Result<()> {
        let root = tempfile::tempdir()?;
        let restart = || Capture::new(root.path().into(), root.path().into());
        let spool = restart()?.spool;
        let id = spool::id();
        let run = spool.join("runs").join(&id);
        let mut job = Job::create(&spool.join("jobs"), "Session", id, 0, Some(6.25), None)?;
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
        let job = Job::create(&spool.join("jobs"), "Clip", id, 3, Some(4.5), None)?;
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
