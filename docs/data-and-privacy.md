# Data and privacy

Recordings, screenshots, imported videos, thumbnails and settings stay on your computer.
On Windows, the installer and portable ZIP default to `%LOCALAPPDATA%\clipp-rs`.
On [Linux](linux.md), the default is `$XDG_DATA_HOME/clipp-rs` or
`~/.local/share/clipp-rs`. On [macOS](macos.md), the default is
`~/Library/Application Support/clipp-rs`. Use forward slashes for the paths
below on Linux and macOS.

| Path | Contents |
| --- | --- |
| `media\` | Saved videos, screenshots and bookmark files |
| `shares\` | Temporary MP4 files prepared by **Copy file** in the editor |
| `thumbnails\` | Library previews |
| `game-icons\` | Small icon images extracted from recognized executables |
| `discord-games-v1.json` | Public game names, IDs, executable names and artwork references from Discord |
| `custom-games.json` | Executable paths and names for games you added |
| `library.sqlite3` | Clip titles, dates, file references and when each item entered Trash |
| `settings.json` | Capture target, audio devices, encoding settings and shortcuts |
| `update-settings.json` | Launch checks and prerelease preference |
| `spool\` | Recent encoded footage and unfinished saves |

[Auto-empty Trash](usage.md#recording-settings) permanently deletes items after
30 days in Trash by default. Choose **Never** in **Settings ? Storage** to turn
off timed deletion. A storage limit can still remove items to free space.

On Wayland the desktop may issue a restore token for the selected display.
The recorder saves it in `display-token` and never requests persistence for
windows. **Choose again next time** deletes this local token. A screenshot
already waiting for approval can still finish, but it cannot restore the
forgotten display. Your desktop manages permissions. Linux sign-in startup uses
`$XDG_CONFIG_HOME/autostart/clipp-rs.desktop` (usually under `~/.config`).

On macOS, clipp-rs saves a display identifier so reconnecting monitors in
a different order cannot switch Replay to another display. Window selections
expire with the recorder. Window titles appear in the picker. Recognized
games, presets and selected audio apps can store local executable paths.
Control screen recording and microphone access separately in **System Settings
→ Privacy & Security**. **System audio** can record other apps even during
window capture. Use **Selected applications** to limit the sound.

## Back up and restore

For one video or screenshot, choose **Export** in the library.

1. **Back up** — Check **Settings → Storage** for the current library path.
   Quit from the tray and copy the whole default data folder. If you chose
   another folder, also copy its `clipp-rs-library-app` subfolder. Include
   the SQLite files, bookmarks and `spool` for each library so the recorder
   can recover interrupted saves.
2. **Restore** — Quit the recorder, move the current data and library folders
   aside and restore each backup to its original location.
3. **Verify** — Open the dashboard and check your clips before removing the
   old copies.

To reconnect a library after reinstalling, go to **Settings → Storage**.
Use **Choose folder** to select the folder containing `clipp-rs-library-app`,
then quit from the tray and reopen the dashboard.

## Clipboard

**Copy file** puts a file reference on the desktop clipboard. Other apps with
clipboard access can read it. Originals point directly to the library file.
The editor creates temporary MP4s for trimmed copies. Library recovery or a
new copy removes temporary files at least 24 hours old. Neither action uploads footage.

## Discord Rich Presence

Both switches in [Settings → General](images/discord-presence.png) start on.

| To share… | Choose |
| --- | --- |
| Status, game name and icon | Leave both on. Game details appear during replay buffering or session recording. |
| Only the Clipp-RS logo and status | Turn off **Show game name and icon**. |
| Nothing | Turn off **Discord Rich Presence** or quit from the tray. Closing the dashboard keeps the recorder running. |

During display capture, minimizing a game or switching apps keeps its name,
icon and timer visible while the game runs. Another recognized game on that
display takes over. Stopping capture or changing targets clears the game.

With both options enabled, a connected Discord client and a detected game,
the recorder can fetch Discord's public game catalog. It checks for a refresh
after seven days. Matching happens locally. Discord receives the matched name
and public icon URL when available. Local artwork, paths, custom labels,
window titles and footage stay private.

## Network and input

- Recording, playback, import and export work offline. The installed dashboard
  checks GitHub on launch unless disabled under [Updates](installation.md#updates).
  Only **Download** fetches an installer.
- **Free Download** in Discord opens the [project site](https://ohne-b.github.io/clipp-rs/).
  [Join Discord](images/join-discord.png) and the GitHub button open your browser.
- Windows, macOS and X11 register your configured shortcuts. On macOS,
  push to talk checks the chosen key or mouse button during microphone capture.
  It uses a system count of modifier changes or auxiliary mouse button presses
  to detect brief releases. Multiple modifier changes or another auxiliary
  button press can briefly mute the microphone while you hold the talk button.
  Wayland asks the desktop to grant global shortcuts. Linux capture needs no
  access to raw input devices.
- Window capture targets the chosen window. Display capture includes everything
  visible on that screen.
