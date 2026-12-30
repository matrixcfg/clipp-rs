use super::{
    Library,
    files::{open_import_source, unique_suffix},
    queries::MAX_RETURNED_BOOKMARKS,
    video::QUICK_JOB,
};
use crate::media_process::{invoke, media_command};
use clipp_protocol::Clip;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[test]
fn latest_clip_uses_only_available_published_clips_in_library_order() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
    let reader = Library::open_catalog(lib.root.clone()).unwrap();
    let media = lib.root.join("media");
    assert_eq!(reader.latest_clip().unwrap(), None);
    for (id, kind, created, ready) in [
        ("Edit-a", "clip", 1, true),
        ("Clip-a", "clip", 2, true),
        ("Clip-b", "clip", 2, true),
        ("Clip-c", "clip", 3, false),
        ("Clip-d", "clip", 4, true),
        ("Session-a", "session", 5, true),
        ("Import-a", "import", 6, true),
        ("Screenshot-a", "screenshot", 7, true),
    ] {
        let extension = if kind == "screenshot" { "png" } else { "mp4" };
        let filename = format!("{id}.{extension}");
        fs::write(media.join(&filename), b"x").unwrap();
        lib.db
            .execute(
                "INSERT INTO clips (id,title,filename,kind,duration_ms,created_ms,bytes,ready)
                 VALUES (?1,'Test',?2,?3,10,?4,1,?5)",
                rusqlite::params![id, filename, kind, created, ready],
            )
            .unwrap();
    }
    fs::write(lib.root.join("outside.mp4"), b"x").unwrap();
    lib.db
        .execute(
            "UPDATE clips SET filename='../outside.mp4' WHERE id='Clip-d'",
            [],
        )
        .unwrap();
    assert_eq!(
        reader.latest_clip().unwrap(),
        Some(media.join("Clip-b.mp4"))
    );
    lib.trash("Clip-b").unwrap();
    assert_eq!(
        reader.latest_clip().unwrap(),
        Some(media.join("Clip-a.mp4"))
    );
    fs::remove_file(media.join("Clip-a.mp4")).unwrap();
    assert_eq!(
        reader.latest_clip().unwrap(),
        Some(media.join("Edit-a.mp4"))
    );
    lib.trash("Edit-a").unwrap();
    assert_eq!(reader.latest_clip().unwrap(), None);
}

#[test]
fn game_filter_counts_before_paging_and_preserves_older_libraries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let legacy = rusqlite::Connection::open(root.join("library.sqlite3")).unwrap();
    legacy.execute_batch("CREATE TABLE clips (id TEXT PRIMARY KEY, title TEXT NOT NULL, filename TEXT UNIQUE NOT NULL, kind TEXT NOT NULL, duration_ms INTEGER NOT NULL, created_ms INTEGER NOT NULL, bytes INTEGER NOT NULL, ready INTEGER NOT NULL, trashed INTEGER NOT NULL DEFAULT 0);
        INSERT INTO clips VALUES ('Import-a','Legacy','Import-a.mp4','import',10,1,1,1,0);").unwrap();
    drop(legacy);
    let lib = Library::open(root, PathBuf::new(), PathBuf::new()).unwrap();
    assert!(lib.detail("Import-a").unwrap().game.is_none());
    for i in 0..132 {
        let name = if i < 3 {
            "Game".into()
        } else {
            format!("Game {i:03}")
        };
        lib.db
            .execute(
                "INSERT INTO clips (id,title,filename,kind,duration_ms,created_ms,bytes,ready,game)
            VALUES (?1,'Replay clip',?1||'.mp4','clip',10,?2,1,1,?3)",
                rusqlite::params![format!("Clip-a-b-{i:x}"), i, name],
            )
            .unwrap();
    }
    let page = lib
        .browse(
            false,
            1,
            1,
            "replay",
            ("clip", &["Game".into()]),
            (true, false),
        )
        .unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.clips[0].id, "Clip-a-b-1");
    assert_eq!(page.games.len(), clipp_protocol::GAME_PAGE_SIZE);
    assert_eq!(
        lib.game_names(false, page.games.last().unwrap())
            .unwrap()
            .len(),
        2
    );
    let combined = lib
        .browse(
            false,
            2,
            2,
            "replay",
            ("clip", &["Game".into(), "Game 004".into()]),
            (true, false),
        )
        .unwrap();
    assert_eq!(combined.total, 4);
    assert_eq!(
        combined
            .clips
            .iter()
            .map(|clip| clip.id.as_str())
            .collect::<Vec<_>>(),
        ["Clip-a-b-2", "Clip-a-b-4"]
    );
    lib.trash("Clip-a-b-1").unwrap();
    assert_eq!(
        lib.browse(true, 0, 24, "", ("", &["Game".into()]), (false, false))
            .unwrap()
            .total,
        1
    );
    assert_eq!(
        lib.browse(false, 0, 24, "", ("", &["Game".into()]), (false, false))
            .unwrap()
            .total,
        2
    );
    assert_eq!(
        lib.browse(false, 0, 24, "", ("", &[]), (false, false))
            .unwrap()
            .total,
        132
    );
}

#[test]
fn pending_import_and_trash_survive_restart() {
    let root = std::env::temp_dir().join(format!("clipp-library-{}", unique_suffix()));
    let open = || Library::open(root.clone(), PathBuf::new(), PathBuf::new()).unwrap();
    let lib = open();
    let filename = "Import-a.mp4";
    let clip = Clip {
        favorite: false,
        id: "Import-a".into(),
        title: "Test".into(),
        path: root.join("media").join(filename),
        thumbnail: None,
        game: None,
        game_icon: None,
        kind: "import".into(),
        duration_ms: 1000,
        created_ms: 1000,
        bytes: 3,
        trashed: false,
        bookmarks_ms: Vec::new(),
    };
    lib.insert(&clip, filename, false, None).unwrap();
    assert!(lib.list(false, 0, 10).unwrap().is_empty());
    fs::write(clip.path.with_extension("part"), b"mp4").unwrap();
    fs::write(lib.thumbnail_path(&clip.id), b"jpg").unwrap();
    drop(lib);

    let lib = open();
    lib.recover().unwrap();
    let reader = Library::open_catalog(root.clone()).unwrap();
    reader.favorite(&clip.id, true).unwrap();
    assert!(lib.detail(&clip.id).unwrap().favorite);
    reader.favorite(&clip.id, false).unwrap();
    let recovered = reader.detail(&clip.id).unwrap();
    assert_eq!(recovered.duration_ms, 1000);
    assert_eq!(
        reader
            .browse(false, 0, 24, "tEsT", ("", &[]), (true, false))
            .unwrap()
            .total,
        1
    );
    assert_eq!(
        reader
            .browse(false, 0, 24, "", ("session", &[]), (false, false))
            .unwrap()
            .total,
        0
    );
    assert_eq!(
        reader
            .browse(false, 1, 24, "Test", ("import", &[]), (false, false))
            .unwrap()
            .clips
            .len(),
        0
    );
    assert!(recovered.thumbnail.is_some());
    lib.trash(&clip.id).unwrap();
    drop(lib);

    let lib = open();
    assert!(reader.list(false, 0, 10).unwrap().is_empty());
    assert_eq!(reader.list(true, 0, 10).unwrap().len(), 1);
    lib.restore(&clip.id).unwrap();
    assert_eq!(reader.list(false, 0, 10).unwrap().len(), 1);
    assert!(clip.path.exists());
    assert!(lib.purge(&clip.id).is_err());
    let outside = root.join("outside.mp4");
    fs::write(&outside, b"keep").unwrap();
    lib.trash(&clip.id).unwrap();
    lib.db
        .execute(
            "UPDATE clips SET filename='../outside.mp4' WHERE id=?1",
            [&clip.id],
        )
        .unwrap();
    assert!(lib.purge(&clip.id).is_err());
    assert_eq!(fs::read(outside).unwrap(), b"keep");
    drop((lib, reader));
    fs::remove_dir_all(root).unwrap();
}

pub(super) fn media_tools() -> Option<(PathBuf, PathBuf)> {
    use clipp_protocol::media::executable;
    #[cfg(windows)]
    let media = Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/media"));
    #[cfg(unix)]
    let media = clipp_protocol::media::media_dir().ok();
    if let Some(dir) = media {
        let ffmpeg = dir.join(executable("ffmpeg"));
        let ffprobe = dir.join(executable("ffprobe"));
        if ffmpeg.is_file() && ffprobe.is_file() {
            return Some((ffmpeg, ffprobe));
        }
    }
    assert!(
        !cfg!(target_os = "macos") || std::env::var_os("GITHUB_ACTIONS").is_none(),
        "Native macOS CI must build the bundled media tools before testing"
    );
    eprintln!("Media integration tests require FFmpeg and ffprobe");
    None
}

#[test]
fn video_import_export_thumbnail_and_recording_recovery() {
    let Some((ffmpeg, ffprobe)) = media_tools() else {
        return;
    };
    let root = std::env::temp_dir().join(format!("clipp-media-{}", unique_suffix()));
    let open = || Library::open(root.clone(), ffmpeg.clone(), ffprobe.clone()).unwrap();
    let lib = open();
    let source = root.join("Fixture å.mkv");
    invoke(
        media_command(&ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x90:r=15:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=d=1",
                "-c:v",
                "mpeg4",
                "-c:a",
                "pcm_s16le",
                "-metadata",
                "clipp_game=Fixture game",
            ])
            .arg(&source),
        "FFmpeg",
        QUICK_JOB,
    )
    .unwrap();
    assert!(lib.import(&source).unwrap());
    let clip = lib.list(false, 0, 10).unwrap().remove(0);
    assert_eq!(clip.game.as_deref(), Some("Fixture game"));
    assert_eq!(clip.title, "Fixture å");
    assert!((900..=1100).contains(&clip.duration_ms));
    assert!(clip.thumbnail.unwrap().is_file());
    let same_bytes = root.join("Different name.mkv");
    fs::copy(&source, &same_bytes).unwrap();
    assert!(!lib.import(&same_bytes).unwrap());
    lib.trash(&clip.id).unwrap();
    assert!(
        lib.import(&same_bytes)
            .unwrap_err()
            .contains("already in Trash")
    );
    lib.restore(&clip.id).unwrap();
    let orphan = root.join("media").join("Session-abcd-ef-1.mp4");
    lib.export(&clip.id, &orphan).unwrap();
    let destination = tempfile::tempdir().unwrap();
    let second = Library::open(destination.path().into(), ffmpeg.clone(), ffprobe.clone()).unwrap();
    assert!(second.import(&orphan).unwrap());
    assert_eq!(
        second.list(false, 0, 1).unwrap()[0].game.as_deref(),
        Some("Fixture game")
    );
    let shared_file = root.join("another-copy.mp4");
    fs::hard_link(&orphan, &shared_file).unwrap();
    assert!(lib.export(&clip.id, &orphan).is_err());
    assert_eq!(fs::read(&orphan).unwrap(), fs::read(&clip.path).unwrap());
    let sidecar = orphan.with_extension("bookmarks.json");
    fs::write(
        &sidecar,
        serde_json::json!({"timestamps_ms": vec![250; MAX_RETURNED_BOOKMARKS + 1]}).to_string(),
    )
    .unwrap();
    assert!(lib.import(&lib.root.join("library.sqlite3")).is_err());
    assert_eq!(lib.list(false, 0, 10).unwrap().len(), 1);
    drop(lib);

    let lib = open();
    lib.recover().unwrap();
    lib.ingest_recording(&orphan, "session").unwrap();
    assert_eq!(lib.list(false, 0, 10).unwrap().len(), 2);
    let session = lib.detail("Session-abcd-ef-1").unwrap();
    assert_eq!(session.kind, "session");
    assert_eq!(session.game.as_deref(), Some("Fixture game"));
    assert_eq!(session.bookmarks_ms.len(), MAX_RETURNED_BOOKMARKS);
    assert!(
        lib.list(false, 0, 10)
            .unwrap()
            .iter()
            .all(|clip| clip.bookmarks_ms.is_empty())
    );
    lib.trash(&session.id).unwrap();
    let locked = open_import_source(&orphan).unwrap();
    if cfg!(windows) {
        // Windows holds the open path until the reader closes it.
        assert!(lib.purge(&session.id).is_err());
        assert_eq!(lib.list(true, 0, 10).unwrap().len(), 1);
        assert!(lib.restore(&session.id).is_err());
    } else {
        // On Unix an open reader survives removal of the directory entry.
        lib.purge(&session.id).unwrap();
        assert!(!orphan.exists());
        assert_eq!(locked.metadata().unwrap().len(), clip.bytes);
    }
    drop(locked);
    drop(lib);

    let lib = open();
    lib.recover().unwrap();
    assert!(lib.list(true, 0, 10).unwrap().is_empty());
    assert!(!orphan.exists());
    assert!(!sidecar.exists());
    assert!(!session.thumbnail.unwrap().exists());
    assert!(source.is_file());
    assert_eq!(
        fs::read(shared_file).unwrap(),
        fs::read(&clip.path).unwrap()
    );
    drop(lib);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn storage_limit_removes_trash_first_and_protects_favorites_and_imports() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
    let size = 1_i64 << 29;
    for (i, (id, kind)) in [
        ("Clip-a", "clip"),
        ("Import-b", "import"),
        ("Session-c", "session"),
        ("Clip-d", "clip"),
    ]
    .iter()
    .enumerate()
    {
        lib.db.execute("INSERT INTO clips(id,title,filename,kind,duration_ms,created_ms,bytes,ready) VALUES(?1,?1,?1||'.mp4',?2,1000,?3,?4,1)",rusqlite::params![id,kind,i as i64,size]).unwrap();
        fs::write(
            dir.path().join("media").join(format!("{id}.mp4")),
            b"fixture",
        )
        .unwrap();
    }
    lib.favorite("Clip-a", true).unwrap();
    lib.trash("Clip-d").unwrap();
    assert_eq!(lib.enforce_budget(0, "Clip-a").unwrap(), 4 * size as u64);
    assert_eq!(lib.enforce_budget(1, "Session-c").unwrap(), 3 * size as u64);
    assert!(!lib.has_clip("Clip-d").unwrap() && lib.has_clip("Session-c").unwrap());
    assert_eq!(lib.enforce_budget(1, "Clip-a").unwrap(), 2 * size as u64);
    assert!(lib.detail("Clip-a").unwrap().favorite && lib.detail("Import-b").is_ok());
    assert!(!lib.has_clip("Session-c").unwrap() && !lib.has_clip("Clip-d").unwrap());
}

#[test]
fn edits_keep_sources_and_only_publish_verified_outputs() {
    use crate::work::Render;
    use clipp_protocol::{ClipEdit, EditAudio, EditOutput, Quality, RenderState};
    let Some((ffmpeg, ffprobe)) = media_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().into(), ffmpeg.clone(), ffprobe.clone()).unwrap();
    let original = dir.path().join("media/Session-a.mp4");
    invoke(
        media_command(&ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=30:d=6",
                "-f",
                "lavfi",
                "-i",
                "sine=d=6:r=48000",
                "-f",
                "lavfi",
                "-i",
                "sine=d=6:r=48000:f=880",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "libx264",
                "-g",
                "150",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-metadata:s:a:0",
                "handler_name=Recording mix",
                "-metadata:s:a:1",
                "handler_name=/private/Chat.app/Contents/MacOS/Chat",
                "-metadata",
                "clipp_game=Test game",
                "-movflags",
                "use_metadata_tags",
            ])
            .arg(&original),
        "fixture",
        QUICK_JOB,
    )
    .unwrap();
    let original_bytes = fs::read(&original).unwrap();
    fs::write(
        original.with_extension("bookmarks.json"),
        r#"{"timestamps_ms":[100,500,1300,4500,5100]}"#,
    )
    .unwrap();
    lib.ingest_recording(&original, "session").unwrap();
    let job = Render::default();
    let mut edit = ClipEdit {
        id: "Session-a".into(),
        start_us: 500_000,
        end_us: 4_500_000,
        audio: Some(EditAudio::Track(1)),
        quality: Quality::High,
        limit_mb: Some(1),
        output: EditOutput::Library {
            title: "Highlight".into(),
        },
    };
    let RenderState::Saved(id) = lib.render(&edit, &job).unwrap() else {
        panic!()
    };
    let copy = lib.detail(&id).unwrap();
    assert_eq!(copy.bookmarks_ms, vec![0, 800]);
    assert_eq!(copy.title, "Highlight");
    assert_eq!(copy.game.as_deref(), Some("Test game"));
    assert!(copy.bytes <= 1_000_000);
    assert!(copy.duration_ms.abs_diff(4000) <= 35);
    let streams = |path: &Path| {
        let json = invoke(
            media_command(&ffprobe)
                .args([
                    "-v",
                    "error",
                    "-count_frames",
                    "-show_entries",
                    "stream=codec_name,nb_read_frames",
                    "-of",
                    "json",
                    "-i",
                ])
                .arg(path),
            "probe",
            QUICK_JOB,
        )
        .unwrap();
        serde_json::from_slice::<serde_json::Value>(&json).unwrap()["streams"]
            .as_array()
            .unwrap()
            .clone()
    };
    let tracks = streams(&copy.path);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0]["nb_read_frames"], "120");
    assert_eq!(tracks[1]["codec_name"], "aac");
    // Only the second input (880 Hz) should be audible. Counting tracks alone
    // would not detect accidentally retaining the default recording mix.
    let samples = invoke(
        media_command(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-ss", "1", "-i"])
            .arg(&copy.path)
            .args([
                "-map", "0:a:0", "-t", "0.25", "-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1",
            ]),
        "audio verification",
        QUICK_JOB,
    )
    .unwrap();
    let crossings = samples
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) > 0)
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .count();
    assert!(
        (435..=445).contains(&crossings),
        "unexpected tone: {crossings} crossings"
    );
    edit.audio = Some(EditAudio::All);
    edit.output = EditOutput::Clipboard;
    let RenderState::Clipboard(trim) = lib.render(&edit, &job).unwrap() else {
        panic!()
    };
    let info = lib.probe(&trim).unwrap();
    assert_eq!(info.audio_tracks.len(), 2);
    assert_eq!(info.audio_tracks[0].name, "Recording mix");
    assert!(info.audio_tracks[0].default && !info.audio_tracks[1].default);
    assert_eq!(info.audio_tracks[1].name, "Track 2");
    assert!(info.duration_ms.abs_diff(4000) <= 35);
    assert!(trim.metadata().unwrap().len() <= 1_000_000);
    assert!(info.game.is_none());
    edit.limit_mb = None;
    edit.start_us = 0;
    edit.end_us = 6_000_000;
    let RenderState::Clipboard(full) = lib.render(&edit, &job).unwrap() else {
        panic!()
    };
    let audio_hash = |path: &Path| {
        invoke(
            media_command(&ffmpeg)
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(path)
                .args(["-map", "0:a", "-c", "copy", "-f", "streamhash", "pipe:1"]),
            "audio stream hashes",
            QUICK_JOB,
        )
        .unwrap()
    };
    assert_eq!(audio_hash(&full), audio_hash(&original));
    assert_eq!(lib.probe(&full).unwrap().audio_tracks[1].name, "Track 2");
    edit.audio = None;
    edit.limit_mb = None;
    edit.quality = Quality::Compact;
    edit.output = EditOutput::Clipboard;
    edit.start_us = 1_033_333;
    edit.end_us = 1_066_667;
    let RenderState::Clipboard(path) = lib.render(&edit, &job).unwrap() else {
        panic!()
    };
    let tracks = streams(&path);
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["nb_read_frames"], "1");
    assert_eq!(lib.probe(&path).unwrap().game, None);
    lib.clean_share_cache();
    assert!(path.exists());
    let export = dir.path().join("edited.mp4");
    edit.output = EditOutput::Export {
        path: export.clone(),
    };
    edit.audio = Some(EditAudio::Track(8));
    assert!(lib.render(&edit, &job).is_err());
    assert!(!export.exists());
    edit.audio = Some(EditAudio::Track(0));
    edit.end_us = 3_033_333;
    edit.quality = Quality::Balanced;
    assert_eq!(lib.render(&edit, &job).unwrap(), RenderState::Exported);
    assert_eq!(streams(&export)[0]["nb_read_frames"], "60");
    assert!(lib.render(&edit, &job).is_err());
    edit.output = EditOutput::Clipboard;
    edit.end_us = edit.start_us;
    assert!(lib.render(&edit, &job).is_err());
    edit.end_us = 7_000_000;
    assert!(lib.render(&edit, &job).is_err());
    lib.trash(&id).unwrap();
    lib.purge(&id).unwrap();
    assert!(!copy.path.with_extension("bookmarks.json").exists());
    assert_eq!(fs::read(&original).unwrap(), original_bytes);
}

#[cfg(target_os = "macos")]
#[test]
fn hdr_recordings_keep_the_original_and_produce_sdr_posters_and_shares() {
    use clipp_protocol::{ClipEdit, EditOutput, Quality, RenderState};
    let (ffmpeg, ffprobe) = media_tools().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().into(), ffmpeg.clone(), ffprobe.clone()).unwrap();
    let path = dir.path().join("media/Clip-a.mp4");
    let run = |cmd: &mut std::process::Command| invoke(cmd, "HDR fixture", QUICK_JOB).unwrap();
    // A neutral HLG ramp exposes both unconverted midtones and clipped whites.
    run(media_command(&ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=size=320x90:rate=5:duration=1,format=yuv420p10le,\
             geq=lum='64+876*X/W':cb='512':cr='512',\
             setparams=range=tv:color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
        ])
        .arg(&path));
    let bytes = fs::read(&path).unwrap();
    lib.ingest_recording(&path, "clip").unwrap();
    let share = dir.path().join("Share.mp4");
    let edit = ClipEdit {
        id: "Clip-a".into(),
        start_us: 0,
        end_us: 1_000_000,
        audio: None,
        quality: Quality::High,
        limit_mb: None,
        output: EditOutput::Export {
            path: share.clone(),
        },
    };
    assert_eq!(
        lib.render(&edit, &crate::work::Render::default()).unwrap(),
        RenderState::Exported
    );
    assert_eq!(fs::read(path).unwrap(), bytes);
    let transfer = run(media_command(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=color_transfer",
            "-of",
            "csv=p=0",
        ])
        .arg(&share));
    assert_eq!(std::str::from_utf8(&transfer).unwrap().trim(), "bt709");
    for file in [lib.thumbnail_path("Clip-a"), share] {
        let gray = run(media_command(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(file)
            .args([
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "gray",
                "pipe:1",
            ]));
        assert!(
            (148..=174).contains(&gray[230]),
            "HLG midtone {}",
            gray[230]
        );
        assert!(gray[260] < gray[280] && gray[280] < gray[300]);
    }
}

#[test]
fn trash_batches_span_pages_and_keep_live_and_unfinished_media() {
    use clipp_protocol::TrashAction;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
    let ids: Vec<_> = (0..32).map(|i| format!("Clip-{i:x}")).collect();
    for id in &ids {
        lib.db
            .execute(
                "INSERT INTO clips (id,title,filename,kind,duration_ms,created_ms,bytes,ready)
            VALUES (?1,'Replay',?1||'.mp4','clip',10,1,1,1)",
                [id],
            )
            .unwrap();
        fs::write(dir.path().join(format!("media/{id}.mp4")), b"x").unwrap();
    }
    lib.trash_batch(TrashAction::Move(ids.clone())).unwrap();
    lib.trash_batch(TrashAction::Restore(ids[..2].to_vec()))
        .unwrap();
    assert!(
        lib.trash_batch(TrashAction::Delete(ids[1..4].to_vec()))
            .is_err()
    );
    let exists = |i: usize| dir.path().join(format!("media/{}.mp4", ids[i])).exists();
    assert!(exists(0) && exists(1) && !exists(2) && !exists(3) && exists(4));
    lib.db
        .execute("UPDATE clips SET ready=0 WHERE id=?1", [&ids[4]])
        .unwrap();
    lib.trash_batch(TrashAction::Empty).unwrap();
    for i in 0..ids.len() {
        assert_eq!(exists(i), matches!(i, 0 | 1 | 4));
    }
}

#[test]
fn trash_retention_starts_at_migration_and_resets_after_restore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let open = || Library::open(root.clone(), PathBuf::new(), PathBuf::new()).unwrap();
    let old = rusqlite::Connection::open(root.join("library.sqlite3")).unwrap();
    old.execute_batch("CREATE TABLE clips (id TEXT PRIMARY KEY, title TEXT NOT NULL, filename TEXT UNIQUE NOT NULL, kind TEXT NOT NULL, duration_ms INTEGER NOT NULL, created_ms INTEGER NOT NULL, bytes INTEGER NOT NULL, ready INTEGER NOT NULL, trashed INTEGER NOT NULL DEFAULT 0);
        INSERT INTO clips VALUES ('Import-a','Legacy','Import-a.mp4','import',10,1,1,1,1);").unwrap();
    drop(old);
    let lib = open();
    let path = root.join("media/Import-a.mp4");
    fs::write(&path, b"x").unwrap();
    let timestamp = |lib: &Library| {
        lib.db
            .query_row("SELECT trashed_ms FROM clips", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .unwrap()
    };
    let start = timestamp(&lib).unwrap();
    assert!(start > 1);
    lib.db.execute("UPDATE clips SET trashed_ms=2", []).unwrap();
    drop(lib);
    let lib = open();
    assert_eq!(timestamp(&lib), Some(2));
    lib.restore("Import-a").unwrap();
    assert_eq!(timestamp(&lib), None);
    assert!(!lib.expire_trash_at(7, start).unwrap());
    lib.trash("Import-a").unwrap();
    let moved = timestamp(&lib).unwrap();
    assert!(moved >= start);
    let deadline = moved + 30 * 86_400_000;
    assert!(!lib.expire_trash_at(0, deadline).unwrap());
    assert!(!lib.expire_trash_at(30, deadline - 1).unwrap());
    assert!(path.exists());
    assert!(lib.expire_trash_at(30, deadline).unwrap());
    assert!(!path.exists());
}

#[test]
fn recorder_expires_only_overdue_trash_without_a_dashboard() {
    use crate::work::Media;
    use std::sync::{atomic::Ordering, mpsc};
    let dir = tempfile::tempdir().unwrap();
    let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
    let lib = open();
    for id in ["Import-a", "Import-b", "Import-c"] {
        lib.db
            .execute(
                "INSERT INTO clips(id,title,filename,kind,duration_ms,created_ms,bytes,ready)
            VALUES(?1,?1,?1||'.mp4','import',10,1,1,1)",
                [id],
            )
            .unwrap();
        fs::write(dir.path().join(format!("media/{id}.mp4")), b"x").unwrap();
    }
    lib.trash("Import-a").unwrap();
    lib.trash("Import-b").unwrap();
    lib.db
        .execute("UPDATE clips SET trashed_ms=1 WHERE id='Import-a'", [])
        .unwrap();
    drop(lib);
    for (days, expected) in [(0, 3), (30, 2)] {
        let (events, _rx) = mpsc::sync_channel(4);
        let mut media = Media::new(open(), events, days).unwrap();
        media.flush().unwrap();
        assert_eq!(media.used_bytes.load(Ordering::Acquire), expected);
        media.finish();
    }
    let lib = open();
    assert!(!lib.has_clip("Import-a").unwrap());
    assert!(lib.detail("Import-b").unwrap().trashed);
    assert!(!lib.detail("Import-c").unwrap().trashed);
}
