use super::*;
use std::sync::mpsc;

#[test]
fn failed_capture_restart_keeps_the_update_recovery_instructions() -> Result<()> {
    resume_after_failure(Ok(()), || panic!("Restarted after a successful update"))?;
    let result = resume_after_failure(Err(anyhow::anyhow!("Restore backup.app manually")), || {
        bail!("The session could not restart")
    });
    let text = format!("{:#}", result.unwrap_err());
    assert!(text.starts_with("Restore backup.app manually"));
    assert!(text.contains("The session could not restart"));
    Ok(())
}

#[test]
fn earlier_recording_recovery_errors_block_install_after_status_was_read() -> Result<()> {
    let root = tempfile::tempdir()?;
    let orphan = root.path().join("spool/jobs/Session-a-b-c");
    fs::create_dir_all(&orphan)?;
    let mut capture = crate::capture::Capture::new(root.path().to_owned(), root.path().to_owned())?;
    assert!(!capture.poll().is_empty());
    assert!(capture.check_update_exports(false).is_err());
    capture.stop()?;
    assert!(capture.check_update_exports(true).is_err());
    assert!(orphan.is_dir());
    Ok(())
}

#[test]
fn download_aborts_before_writing_into_recording_reserve() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut file = tempfile::tempfile()?;
    for (before, streaming) in [(0, 0), (1000, 1)] {
        let response = http::Response::builder().body("setup payload")?.into();
        let mut available = [before, streaming].into_iter();
        let result = runtime.block_on(network::write_setup(
            response,
            &mut file,
            || Ok(crate::capture::FREE_SPACE_RESERVE + available.next().unwrap()),
            |_, _| {},
        ));
        assert!(result.is_err());
        assert_eq!(file.metadata()?.len(), 0);
    }
    Ok(())
}

#[test]
fn preference_edits_keep_future_fields_and_preserve_unreadable_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join(PREFS);
    let extra = r#"{"id":1234567890123456789012345}"#;
    fs::write(
        &path,
        format!("\u{feff}{{\"future\":{extra},\"auto_check\":false}}"),
    )?;
    let (events, _) = mpsc::sync_channel(2);
    let mut updater = Updates::new(root.path(), events);
    updater.preferences(Some(true), None)?;
    let prefs = Preferences::read(root.path())?;
    assert!(!prefs.auto_check && prefs.allow_prereleases);
    assert_eq!(prefs.extra["future"].get(), extra);

    for contents in [
        r#"{"auto_check":false,"auto_check":true}"#.to_owned(),
        r#"{"allow_prereleases":"yes"}"#.to_owned(),
        format!(r#"{{"future":"{}"}}"#, "x".repeat(4070)),
        " ".repeat(4097),
    ] {
        fs::write(&path, &contents)?;
        assert!(updater.preferences(Some(false), None).is_err());
        assert!(updater.status().allow_prereleases);
        assert_eq!(fs::read_to_string(&path)?, contents);
    }
    Ok(())
}

#[test]
fn cancelling_invalidates_completion_and_channel_change_discards_offer() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (events, rx) = mpsc::sync_channel(2);
    let mut updater = Updates::new(root.path(), events);
    assert!(updater.status().auto_check);
    assert!(!updater.status().allow_prereleases);
    assert!(updater.install().is_err());
    assert!(updater.download().is_err());
    updater.start(Phase::Checking, 2, |_, _| std::future::pending())?;
    assert!(updater.preferences(Some(true), None).is_err());
    updater.cancel()?;
    let Event::Updated(outcome) = rx.recv_timeout(Duration::from_secs(3))? else {
        panic!("unexpected event")
    };
    assert!(updater.finish(*outcome).is_none());
    assert_eq!(updater.status().phase, Phase::Cancelled);
    updater.start(Phase::Checking, 2, move |_, _| async move {
        Ok(Completion::Checked(Some((
            version("1.2.3-beta.10")?,
            Vec::new(),
        ))))
    })?;
    let Event::Updated(outcome) = rx.recv_timeout(Duration::from_secs(3))? else {
        panic!("unexpected event")
    };
    updater.finish(*outcome);
    assert_eq!(updater.status().phase, Phase::Available);
    updater.preferences(Some(true), Some(false))?;
    assert!(updater.offer.is_none());
    assert!(updater.install().is_err());
    let prefs = Preferences::read(root.path())?;
    assert!(!prefs.auto_check && prefs.allow_prereleases);
    Ok(())
}
