use super::*;
use std::os::unix::fs::symlink;

fn prepare_test(root: &Path) -> Result<Prepared> {
    let staging = tempfile::tempdir_in(root)?;
    let next = staging.path().join(BUNDLE);
    fs::create_dir(&next)?;
    fs::write(next.join("version"), "new")?;
    let installed = root.join("My renamed app.app");
    fs::create_dir(&installed)?;
    fs::write(installed.join("version"), "old")?;
    Prepared::new(installed, staging, bundle_digest(&next)?.0)
}

#[test]
fn late_preparation_drops_the_staged_bundle_before_recorder_handoff() -> Result<()> {
    use crate::{
        runtime::Event,
        updates::{Completion, Updates},
    };
    use clipp_protocol::UpdatePhase;

    let root = tempfile::tempdir()?;
    let prepared = prepare_test(root.path())?;
    let staging = prepared.staging.path().to_owned();
    let installed = prepared.installed.clone();
    let (events, rx) = std::sync::mpsc::sync_channel(1);
    let mut updates = Updates::new(root.path(), events);
    updates.start(UpdatePhase::Installing, 0, move |_, _| async move {
        Ok(Completion::Prepared(prepared))
    })?;
    let Event::Updated(result) = rx.recv_timeout(Duration::from_secs(5))? else {
        panic!("unexpected event")
    };
    assert!(!staging.try_exists()?);
    assert!(updates.finish(*result).is_none());
    let status = updates.status();
    assert_eq!(status.phase, UpdatePhase::Error);
    assert_eq!(status.message, "Update operation timed out");
    assert_eq!(fs::read(installed.join("version"))?, b"old");
    Ok(())
}

#[test]
fn disk_image_snapshot_is_private_and_rejects_redirects() -> Result<()> {
    let stage = tempfile::tempdir()?;
    let source = stage.path().join("package");
    fs::write(&source, "signed")?;
    let copy = snapshot(stage.path())?;
    fs::write(&source, "altered")?;
    assert_eq!(fs::read(&copy)?, b"signed");
    assert_eq!(copy.metadata()?.mode() & 0o777, 0o400);
    fs::remove_file(&source)?;
    symlink(&copy, &source)?;
    assert!(snapshot(stage.path()).is_err());
    Ok(())
}

#[test]
fn failed_relaunch_restores_the_original_bundle() -> Result<()> {
    let root = tempfile::tempdir()?;
    let job = prepare_test(root.path())?;
    let check_installation = job.resume_guard()?;
    let installed = job.installed.clone();
    let mut attempted = false;
    let result = job.replace(|path| {
        attempted = true;
        assert_eq!(fs::read(path.join("version"))?, b"new");
        bail!("Launch failed")
    });
    assert!(attempted && result.is_err());
    check_installation()?;
    assert_eq!(fs::read(installed.join("version"))?, b"old");
    Ok(())
}

#[test]
fn replacement_and_rollback_both_preserve_an_unrelated_application() -> Result<()> {
    for before_launch in [true, false] {
        let root = tempfile::tempdir()?;
        let job = prepare_test(root.path())?;
        let check_installation = job.resume_guard()?;
        let installed = job.installed.clone();
        let backup = job.staging.path().join(BUNDLE);
        let moved = root.path().join("moved.app");
        let substitute = || -> Result<()> {
            fs::rename(&installed, &moved)?;
            fs::create_dir(&installed)?;
            fs::write(installed.join("version"), "unrelated")?;
            Ok(())
        };
        if before_launch {
            substitute()?;
        }
        let result = job.replace(|_| {
            assert!(!before_launch);
            substitute()?;
            bail!("Launch interrupted")
        });
        let result = crate::updates::resume_after_failure(result, || {
            check_installation()?;
            panic!("Started media tools in an unrelated application")
        });
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("Reopen the original application"));
        if !before_launch {
            assert!(message.contains(&backup.display().to_string()));
        }
        assert_eq!(fs::read(installed.join("version"))?, b"unrelated");
        let old = if before_launch { moved } else { backup };
        assert_eq!(fs::read(old.join("version"))?, b"old");
    }
    Ok(())
}

#[test]
fn a_hard_link_to_the_same_bytes_is_not_a_private_replacement() -> Result<()> {
    let root = tempfile::tempdir()?;
    let job = prepare_test(root.path())?;
    let installed = job.installed.clone();
    fs::hard_link(
        job.staging.path().join(BUNDLE).join("version"),
        root.path().join("outside"),
    )?;
    assert!(job.replace(|_| panic!("Unverified launch")).is_err());
    assert_eq!(fs::read(installed.join("version"))?, b"old");
    Ok(())
}

#[test]
fn changed_or_redirected_staging_never_replaces_the_app() -> Result<()> {
    for link in [false, true] {
        let root = tempfile::tempdir()?;
        let job = prepare_test(root.path())?;
        let installed = job.installed.clone();
        let file = job.staging.path().join(BUNDLE).join("version");
        if link {
            let outside = root.path().join("outside");
            fs::rename(&file, &outside)?;
            symlink(outside, file)?;
        } else {
            fs::write(file, "bad")?;
        }
        assert!(job.replace(|_| panic!("Unverified launch")).is_err());
        assert_eq!(fs::read(installed.join("version"))?, b"old");
    }
    Ok(())
}

#[test]
#[ignore = "requires a disk image from scripts/package-macos.sh"]
fn install_packaged_disk_image() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let product = workspace.join("target/macos/clipp-rs.app");
    let installed = root.path().join("My renamed app.app");
    run(Command::new("/usr/bin/ditto").arg(&product).arg(&installed))?;
    let original = File::open(&installed)?;
    let version = manifest::version(manifest::CURRENT)?;
    let source = root.path().join("package");
    fs::copy(
        workspace.join(std::env::var("CLIPP_TEST_MACOS_DMG")?),
        &source,
    )?;
    let _guard = installation::lock(&source, false)?;
    let image = snapshot(root.path())?;
    let prepare = || unpack(&image, &version, installed.clone());

    let tampered = prepare()?;
    let app = tampered.staging.path().join(BUNDLE);
    assert!(validate(&app, &Version::new(999, 0, 0)).is_err());
    // A valid but differently identified signature must still be rejected.
    run(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--identifier", "test.other.app"])
        .arg(&app))?;
    assert!(verify_identity(&installed, &app).is_err());
    fs::write(app.join("Contents/Resources/unexpected"), "tamper")?;
    assert!(tampered.replace(|_| panic!("Unverified launch")).is_err());
    let rollback = prepare()?.replace(|path| {
        validate(path, &version)?;
        bail!("Simulated dashboard failure")
    });
    assert!(format!("{:#}", rollback.unwrap_err()).contains("Simulated dashboard failure"));
    check_directory(&installed, &original)?;
    // The first Developer ID release must also upgrade earlier ad hoc copies.
    run(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&installed))?;
    prepare()?.replace(|app| {
        validate(app, &version)?;
        verify_identity(&product, app)?;
        let bin = app.join("Contents/MacOS");
        run(Command::new(bin.join("clipp-engine")).arg("--update-public-key"))?;
        check_application(&bin)?;
        run(Command::new(bin.join("ffmpeg")).arg("-version"))
    })?;
    assert!(check_directory(&installed, &original).is_err());
    Ok(())
}
