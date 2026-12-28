use super::*;
use crate::capture::{Capture, CaptureEvent, Job, Run, Segments, Timeline, spool};
use std::fs;

const TAIL: &str = "p000000004.ts";

fn recording(root: &Path, time: f64) -> Result<Capture> {
    let mut capture = Capture::new(root.into(), root.into())?;
    let id = spool::id();
    let dir = capture.spool.join("runs").join(&id);
    fs::create_dir(&dir)?;
    let mut job = Job::create(
        &capture.spool.join("jobs"),
        "Session",
        id.clone(),
        0,
        None,
        None,
    )?;
    let segments = Segments::Transport;
    for n in 0..4 {
        fs::write(dir.join(segments.part(n)), b"pinned")?;
    }
    job.pin(&dir, 4)?;
    capture.jobs.push(job);
    let mut child = media_command(&std::env::current_exe()?)
        .current_dir(&dir)
        .args([
            "--exact",
            "capture::windows::process::stop_tests::failed_final_lookup_keeps_the_stop_for_restart",
        ])
        .env("CLIPP_TEST_DRAIN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let encoder = Encoder {
        _guard: supervise(&mut child)?,
        child,
        audio: None,
        progress: Arc::default(),
        progress_interval: 0.,
        origin: Instant::now(),
        cutoff: StopClock::open(&dir, true)?,
        name: "test".into(),
    };
    encoder.progress.lock().unwrap().time = time;
    capture.run = Some(Run {
        selector: Selector::Display(0),
        games: Timeline::default(),
        id,
        dir,
        encoder,
        segments,
        first: 0,
        closed: 4,
        retain: 30,
        disk_check: Instant::now(),
        audio_game_check: None,
        last_frame: 0,
        last_frame_at: Instant::now(),
    });
    Ok(capture)
}

#[test]
fn failed_final_lookup_keeps_the_stop_for_restart() -> Result<()> {
    // The test child publishes only on the real encoder stop signal.
    if std::env::var_os("CLIPP_TEST_DRAIN").is_some() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        assert_eq!(line, "q\n");
        if Path::new("publish").exists() {
            if Path::new(TAIL).is_dir() {
                fs::remove_dir(TAIL)?;
            }
            fs::rename("publish", TAIL)?;
        }
        return Ok(());
    }
    for explicit in [false, true] {
        let root = tempfile::tempdir()?;
        let mut capture = recording(root.path(), 4.5)?;
        if explicit {
            capture.stop_session()?;
        }
        let run = capture.run.as_mut().unwrap();
        if explicit {
            run.encoder.progress.lock().unwrap().time = 6.75;
        }
        let dir = run.dir.clone();
        fs::write(dir.join("publish"), b"last half")?;
        // Force a real metadata error in the controller. The writer still
        // has its working directory and can publish during drain.
        run.dir.push("\0");
        capture.finish_run()?;
        assert!(!capture.active());
        let job = &capture.jobs[0];
        let end = Job::load(job.dir.clone())?.intent.end;
        assert_eq!(end, Some(4.5));
        assert!(job.failed && !job.ready());
        assert_eq!(fs::read(dir.join(TAIL))?, b"last half");
        assert!(
            matches!(capture.poll().as_slice(), [CaptureEvent::Error(e)] if e.starts_with("Checking final recording segments:"))
        );
        assert!(capture.check_update_exports(false).is_err());
        assert!(capture.check_update_exports(true).is_err());
        drop(capture);
        let restart = Capture::new(root.path().into(), root.path().into())?;
        assert!(restart.jobs[0].ready());
        assert_eq!(restart.jobs[0].intent.end, Some(4.5));
        assert_eq!(fs::read(restart.jobs[0].dir.join(TAIL))?, b"last half");
        assert!(!dir.exists());
    }
    Ok(())
}

#[test]
fn a_failed_initial_scan_cannot_cap_a_session_or_replay() -> Result<()> {
    for command in ["stop", "save", "finish"] {
        let root = tempfile::tempdir()?;
        let mut capture = recording(root.path(), 7.5)?;
        let run = capture.run.as_ref().unwrap();
        fs::create_dir(run.dir.join(TAIL))?;
        fs::write(run.dir.join("publish"), b"late")?;
        for n in 5..8 {
            fs::write(run.dir.join(run.segments.part(n)), b"more")?;
        }
        match command {
            "stop" => capture.stop_session()?,
            "save" => capture.save(3)?,
            _ => (),
        }
        capture.finish_run()?;
        let job = capture.jobs.last().unwrap();
        assert!(job.ready());
        assert_eq!(job.intent.start, if command == "save" { 4 } else { 0 });
        assert_eq!(
            Job::load(job.dir.clone())?.intent.end,
            Some(7.5),
            "{command}"
        );
        assert_eq!(fs::read(job.dir.join(TAIL))?, b"late");
        assert_eq!(fs::read(job.dir.join("p000000007.ts"))?, b"more");
    }
    Ok(())
}

#[test]
fn a_gap_blocks_cleanup_but_an_unfinished_tail_does_not() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut capture = recording(root.path(), 7.5)?;
    let dir = capture.run.as_ref().unwrap().dir.clone();
    fs::write(dir.join("p000000007.ts"), b"later")?;
    capture.finish_run()?;
    assert!(capture.jobs[0].failed);
    assert_eq!(
        Job::load(capture.jobs[0].dir.clone())?.intent.end,
        Some(7.5)
    );
    assert_eq!(fs::read(dir.join("p000000007.ts"))?, b"later");

    let root = tempfile::tempdir()?;
    let mut capture = recording(root.path(), 4.5)?;
    let dir = capture.run.as_ref().unwrap().dir.clone();
    fs::write(dir.join("p000000004.ts.tmp"), b"in progress")?;
    capture.run.as_mut().unwrap().encoder.child.kill()?;
    assert!(capture.finish_run().is_err());
    assert!(capture.jobs[0].ready());
    assert_eq!(Job::load(capture.jobs[0].dir.clone())?.intent.end, Some(4.));
    assert!(!dir.exists());
    Ok(())
}

#[test]
fn continued_replay_respects_the_stop_and_an_export_in_progress() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut capture = recording(root.path(), 4.5)?;
    capture.stop_session()?;
    let run = capture.run.as_ref().unwrap();
    run.encoder.progress.lock().unwrap().time = 6.75;
    for n in 4..7 {
        fs::write(run.dir.join(run.segments.part(n)), b"replay")?;
    }
    let mut clip = Job::create(
        &capture.spool.join("jobs"),
        "Clip",
        run.id.clone(),
        0,
        Some(4.),
        None,
    )?;
    clip.pin(&run.dir, 4)?;
    let dir = clip.dir.clone();
    capture.jobs.push(clip);
    capture.start_export(
        |_, _, _| Ok(("saved.mp4".into(), "clip".into())),
        |dir| fs::remove_dir_all(dir),
    );
    capture.finish_run()?;
    let (exporting, worker) = capture.exporter.take().unwrap();
    assert_eq!(exporting, dir);
    worker.join().unwrap()?.2?;
    assert!(!dir.exists());
    let job = &capture.jobs[0];
    assert!(job.ready() && capture.jobs[1].ready());
    assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
    assert!(job.dir.join(TAIL).exists());
    assert!(!job.dir.join("p000000005.ts").exists());
    assert!(capture.events.is_empty());
    Ok(())
}
