# clipp-rs on macOS

Use macOS 15 or later. Open **Apple menu → About This Mac** to check your
chip and macOS version.

## Install

1. Choose a [release](https://github.com/ohne-b/clipp-rs/releases) with a
   Mac disk image. Download the file ending in `-macos-arm64.dmg` for Apple
   silicon or `-macos-x64.dmg` for Intel.
2. Open the image in Finder. Copy **clipp-rs** to **Applications** in your
   home folder (`~/Applications`). You can create that folder in Finder.
   Use a location you own so the recorder can install updates.
3. Eject the image and open the copy you just made. The app includes the
   recorder, dashboard, FFmpeg and ffprobe. It needs no package manager,
   virtual audio driver, administrator account or game plug-in.

Check the release notes for Apple signing and notarization. Development
images normally use an ad hoc signature. macOS may block them because it
cannot verify the developer. Check the source of the download and follow
[Apple's guidance for opening apps safely](https://support.apple.com/102445).
Leave Gatekeeper enabled. A signature on a clipp-rs update is separate
from Apple's checks.

## Make your first clip

1. Open [Settings → Capture](images/capture-macos.png) and click **Refresh sources**. If prompted,
   allow clipp-rs in **System Settings → Privacy & Security →
   [Screen & System Audio Recording](https://support.apple.com/guide/mac-help/mchld6aa7d23/mac)**.
   Audio-only access is insufficient for video. If macOS asks for a restart
   of the app, choose **Quit clipp-rs** from its menu bar icon, reopen it
   and refresh the list.
2. Choose a source. Use **Window** for a single window or **Game** for
   a recognized game. **Desktop** includes everything on the chosen display,
   including other apps and notifications.
3. Review **Settings → Audio**. The default records system sound with the
   microphone off. Window and Game restrict the picture. Choose **Selected
   applications** or **Off** to restrict sound too.
4. Turn on **Replay**. When the buffer is active, press **F8** to save recent
   footage. Open **Clips** to play it. Try **F7** for a PNG screenshot and
   **Option+F7** to start and stop a session. During a session **F8** also
   adds a bookmark with the default shortcuts.

Opening the library does not request screen access. Starting capture or
taking a screenshot can request it. Changing permissions can pause Replay.
After restoring access, check the source and turn Replay back on.
If switching sources fails, Replay pauses and the new audio choices stay
saved. Check them before using a shortcut to start a new session.

### Keep the right window in the recording

- Bring the window onscreen and refresh the source list. Select the entry
  with the right app and window title. Windows must be chosen again after
  restarting the recorder.
- **Game → Automatically detect a game** waits for a recognized game window.
  The recorder checks local app metadata, game files and Steam records.
  For an unrecognized game use **Add custom game** and select the `.app`
  that owns the window. Choose **Game presets** for per-game settings.
- If the selected display disconnects, a window disappears or sharing is
  stopped, clipp-rs ends that capture. It never switches to Desktop to
  replace a lost window. Automatic detection can return to waiting for
  another game when the game closes. Check the recording indicator after
  minimizing a game, switching Spaces or waking the Mac.
- Some apps prevent capture of protected content. If a window stays blank,
  check its sharing restrictions and try a short test before recording a match.

## Audio

Open [Settings → Audio](images/audio-macos.png) to choose system audio, selected applications or
silence. Start the apps you want and click **Refresh sources**. Add up to
eight entries under **Running apps**. The list includes silent apps.
Set each volume separately. **Include game audio** follows the
detected game. A selected app that is not running contributes silence.
If an app plays sound through a separate helper, check a test clip to make
sure macOS attributes the sound to the selected process.

Choose a microphone and click **Test microphone** to check the input level
for five seconds. Allow **Microphone** under **Privacy & Security** when
prompted. The meter and recording both need access. Select **Off** to leave
microphone sound out. If a named device disconnects, select a device again.

- Adjust the microphone level, mono mix and noise suppression before recording.
- **Push to talk** can use right Control, right Option or the middle mouse
  button. Use a button your keyboard or mouse has. While recording, the
  microphone stays open and the recorder silences packets outside the hold.
- **Mixed** saves one stereo mix. **Separate** keeps the system and microphone
  alongside it. With **Selected applications**, **Per application** keeps the
  game and microphone when enabled, then each selected app in order. If an app
  is also the game, only the game track receives it. Missing apps return to
  their original tracks when they restart.
- Choose one track in the editor, **Keep all tracks** or **No audio**.
  Keeping all tracks previews the mix and includes every track in the export.

## Video and playback

Start with **Automatic** and H.264. Automatic tries VideoToolbox hardware
encoding for H.264 and HEVC and can retry in software. Selecting VideoToolbox
explicitly requires a working hardware encoder. AV1 uses FFmpeg software
encoding. Reduce frame rate or resolution if encoding falls behind.

Apple silicon also offers 10-bit HEVC HDR and AV1 HDR for HDR sources.
HEVC hardware encoding depends on the Mac. Intel capture is SDR. The
dashboard previews HDR in SDR. Edited copies use SDR H.264. To keep the
original HDR video, export the whole recording without editing it. Check
the saved file on an HDR-capable display and player when judging color.

Hover over a clip to preview it. Open it for playback, scrubbing and
bookmarks. The dashboard uses AVFoundation and can decode unsupported
video with the bundled FFmpeg tools. Use the [editor](usage.md#trim-and-share-a-clip)
to trim a copy, export an MP4 or copy a file to the clipboard. The recorder
continues accepted exports if you close the dashboard.

## Shortcuts and the menu bar

Mac keyboards may need **Fn** or the Globe key for function keys.
In **Keyboard shortcuts**, use a letter, digit or F1–F20 except F12,
with optional Control, Option, Shift or Command. If another app or macOS
owns a shortcut, choose a different combination.

Closing the dashboard leaves the recorder and its shortcuts active.
The video icon in the menu bar reopens the dashboard, saves a replay,
controls sessions, adds bookmarks and takes screenshots. To stop the
recorder and finish pending saves, choose **Quit clipp-rs**. If you want
save alerts, allow clipp-rs in **System Settings → Notifications**.

To start the recorder in the background when you log in, turn on **Settings
→ General → Start recorder at sign-in**. If macOS requests approval, check
**System Settings → General → [Login Items & Extensions](https://support.apple.com/guide/mac-help/mtusr003/mac)**.
The switch stays on while approval is pending. The recorder can only start at
sign-in after approval. Turn the switch off to cancel the request or remove
the login item.

## Updates, recovery and removal

The default library is `~/Library/Application Support/clipp-rs`. For a backup,
quit the recorder and copy the [whole library](data-and-privacy.md#back-up-and-restore).
After an interruption, reopen the app and allow requested saves to recover.
Footage left only in the rolling buffer is temporary.

**Settings → Updates** checks for a signed disk image for the installed
architecture. Finish recording before installing. The updater verifies
the download, stages the new app beside the old copy and swaps them. If
either app component fails its startup checks or the new dashboard process
cannot start, the updater attempts to restore the previous app. If a problem
appears later, quit the recorder and replace only the app in Finder.

To uninstall, turn off startup at sign-in, choose **Quit clipp-rs** and
move the app to Trash. The library remains in place. Check your backup
before removing any recordings or settings yourself.
