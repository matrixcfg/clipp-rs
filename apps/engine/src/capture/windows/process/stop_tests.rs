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
        origin: Instant::now(),
        cutoff: StopClock::open(&dir, true)?,
        name: "test".into(),
    };
    encoder.progress.lock().unwrap().time = time;
    capture.run = Some(Run {
        audio_tracks: Default::default(),
        selector: Selector::Display(0),
        games: Timeline::default(),
        id,
        dir,
        started: Instant::now() - Duration::from_secs_f64(time),
        encoder,
        segments,
        first: 0,
        closed: 4,
        retain: 30,
        disk_check: Instant::now(),
        audio_game: crate::capture::game_audio::GameAudio::new(&Settings::default()),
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
        for n in 4..7 {
            let part = Segments::Transport.part(n);
            let pending = format!("{part}.tmp");
            if Path::new(&pending).exists() {
                if Path::new(&part).is_dir() {
                    fs::remove_dir(&part)?;
                }
                fs::rename(pending, part)?;
            }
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
        fs::write(dir.join(format!("{TAIL}.tmp")), b"last half")?;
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
        fs::write(run.dir.join(format!("{TAIL}.tmp")), b"late")?;
        for n in 5..8 {
            fs::write(run.dir.join(run.segments.part(n)), b"more")?;
        }
        match command {
            "stop" => capture.stop_session()?,
            "save" => capture.save(3, false)?,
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
fn delayed_publication_preserves_session_and_replay_cutoffs() -> Result<()> {
    for explicit in [false, true] {
        let root = tempfile::tempdir()?;
        let mut capture = recording(root.path(), 6.25)?;
        capture.bookmark()?;
        capture.save(3, false)?;
        if explicit {
            capture.stop_session()?;
        }
        let run = capture.run.as_ref().unwrap();
        // Either Replay continues past both requests or the writer publishes
        // the missing segments only when it receives Stop.
        if explicit {
            run.encoder.progress.lock().unwrap().time = 8.25;
        }
        let (limit, suffix) = if explicit { (9, "") } else { (7, ".tmp") };
        for n in 4..limit {
            let part = run.segments.part(n);
            fs::write(run.dir.join(format!("{part}{suffix}")), b"later")?;
        }
        capture.finish_run()?;
        assert_eq!(capture.jobs[0].intent.timestamps_ms, [6250]);
        assert_eq!(capture.jobs[1].intent.start, 3);
        for job in &capture.jobs {
            assert!(job.ready());
            assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(6.25));
            assert_eq!(fs::read(job.dir.join("p000000006.ts"))?, b"later");
            assert!(!job.dir.join("p000000007.ts").exists());
        }
    }
    Ok(())
}

#[test]
fn impossible_output_time_cannot_queue_a_distant_replay() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut capture = recording(root.path(), 6.25)?;
    let run = capture.run.as_ref().unwrap();
    run.encoder
        .progress
        .lock()
        .unwrap()
        .record(format!("out_time_us={}", i64::MAX));
    capture.save(3, false)?;
    assert_eq!(capture.jobs[1].intent.end, Some(5.99));
    capture.finish_run()?;
    assert!(capture.jobs.iter().all(Job::ready));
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
fn growing_and_shrinking_live_replay_preserves_pending_saves() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut capture = recording(root.path(), 4.)?;
    let id = capture.run.as_ref().unwrap().id.clone();
    capture.set_replay_limit(1);
    let run = capture.run.as_mut().unwrap();
    run.pin_and_prune(&mut capture.jobs)?;
    assert_eq!(run.first, 2);
    assert!(capture.save(2, false).is_err());
    capture.set_replay_limit(600);
    capture.save(600, true)?;
    let first_copy = Arc::downgrade(&capture.latest_copy.as_ref().unwrap().1);
    assert_eq!(capture.jobs[1].intent.start, 2); // Only two seconds available.
    let run = capture.run.as_mut().unwrap();
    for n in 4..606 {
        fs::write(run.dir.join(run.segments.part(n)), b"frame")?;
    }
    run.started = Instant::now() - Duration::from_secs(606);
    run.encoder.progress.lock().unwrap().time = 606.;
    run.last_frame_at = Instant::now();
    for seconds in [30, 127, 300, 600] {
        capture.save(seconds, seconds == 600)?;
        let job = capture.jobs.last().unwrap();
        assert_eq!(first_copy.upgrade().is_some(), seconds != 600);
        assert_eq!(job.intent.start, 606 - seconds);
        assert_eq!(job.intent.end, Some(606.));
        assert_eq!(job.intent.run, id);
    }
    assert_eq!(
        capture.latest_copy.as_ref().unwrap().0,
        capture.jobs.last().unwrap().dir
    );
    capture.set_replay_limit(30);
    let run = capture.run.as_mut().unwrap();
    run.pin_and_prune(&mut capture.jobs)?;
    assert_eq!(run.first, 575);
    assert!(capture.jobs[1..].iter().all(Job::ready));
    assert!(!run.dir.join(run.segments.part(6)).exists());
    assert!(
        capture
            .jobs
            .last()
            .unwrap()
            .dir
            .join(run.segments.part(6))
            .exists()
    );
    capture.finish_run()?;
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
