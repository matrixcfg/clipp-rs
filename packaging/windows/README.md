# clipp-rs

For x64 PCs running Windows 11 or Windows 10 22H2 (experimental). Keep both executables and the `media` folder together.

1. Open **clipp-dashboard.exe**. The recorder appears in the notification area.
2. In **Settings**, choose a display or window. Select your system audio or microphone. Changes apply immediately.
3. Turn on **Replay** in the title bar. Press **F8** to save recent footage.
   **Alt+F7** starts or stops a full session. During a session, **F8** saves recent
   footage and adds a bookmark. You can change these under **Keyboard shortcuts**.
4. Open a thumbnail to play it. **Export** copies the selected MP4 to a new file.

Closing the dashboard leaves recording and shortcuts active. Reopen it from
the tray or choose **Quit** there to stop the recorder. Wait for saves to
finish before making a backup or replacing the executables.

Copy all of `%LOCALAPPDATA%\clipp-rs` to back up your settings and default
library. If you chose another folder in **Settings → Storage**, also copy its
`clipp-rs-library-app` subfolder. Existing clips stay in their original folder.
Keep each `spool` folder so the recorder can recover interrupted saves.

clipp-rs is licensed under the GNU General Public License, version 3 only.
See `LICENSE` for the terms and [GitHub](https://github.com/ohne-b/clipp-rs) for the source.
Third-party credits are in `THIRD-PARTY-NOTICES.txt`. The bundled FFmpeg build
and its sources are listed in `media/media-tools.md`.
