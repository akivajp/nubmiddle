//! Locating, loading and saving the settings file.
//!
//! `nubmiddle.ini` next to the exe wins if it exists (portable use, e.g. an exe kept in a
//! synced folder); otherwise the file lives in `%APPDATA%\nubmiddle\`, which also works when the
//! exe is installed in a read-only location such as Program Files. From the Microsoft Store
//! (an MSIX package) it lives in the package's `LocalState` folder instead: a packaged app's
//! writes to `%APPDATA%` are redirected to a private copy that Notepad would not see.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use crate::autostart::decode_output;
use crate::config::Settings;

/// File name of the settings file.
pub const FILE_NAME: &str = "nubmiddle.ini";

/// Chooses the settings file from the exe folder and the per-user application data folder.
pub fn choose(exe_dir: Option<&Path>, appdata: Option<&Path>) -> PathBuf {
    if let Some(dir) = exe_dir {
        let portable = dir.join(FILE_NAME);
        if portable.is_file() {
            return portable;
        }
    }
    match appdata {
        Some(dir) => dir.join("nubmiddle").join(FILE_NAME),
        // No APPDATA (unusual): fall back to the exe folder
        None => exe_dir.unwrap_or(Path::new(".")).join(FILE_NAME),
    }
}

/// The settings file for the running exe.
pub fn default_path() -> PathBuf {
    #[cfg(windows)]
    if let Some(dir) = crate::package::local_state() {
        return dir.join(FILE_NAME);
    }
    let exe = std::env::current_exe().ok();
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    choose(exe.as_deref().and_then(Path::parent), appdata.as_deref())
}

/// Like [`read`], but tries again for up to 2 seconds: at logon, a backup, sync or antivirus
/// program can hold the file for a moment.
pub fn read_patiently(path: &Path) -> std::io::Result<(Settings, Vec<String>)> {
    for _ in 0..10 {
        if let Ok(loaded) = read(path) {
            return Ok(loaded);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    read(path)
}

/// Loads settings from `path` over the defaults. A missing file just means defaults, but a file
/// that exists and cannot be read is an error: saving the defaults later would destroy it.
/// Returns the settings and warnings about lines that were skipped.
pub fn read(path: &Path) -> std::io::Result<(Settings, Vec<String>)> {
    let mut settings = Settings::default();
    let warnings = match std::fs::read(path) {
        // Editors on Windows also save UTF-8 with a BOM, UTF-16 and ANSI
        Ok(bytes) => {
            let text = decode_output(&bytes);
            settings.apply_ini(text.strip_prefix('\u{feff}').unwrap_or(&text))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(e),
    };
    Ok((settings, warnings))
}

/// Saves settings to `path`, creating its folder if needed.
pub fn save(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write a new file and put it in place of the old one, so that quitting, a crash or a full
    // disk halfway through never leaves an empty or cut-off settings file. If the file is a link,
    // replace what it points to
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = settings.to_ini();
    let temp = path.with_extension("ini.tmp");
    let result = write_synced(&temp, &text).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    match result {
        // The folder may not allow new files although the settings file itself is writable
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => std::fs::write(path, text),
        result => result,
    }
}

/// Writes `text` to `path` and waits until it is on the disk.
fn write_synced(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Saves settings on its own thread (the file may sit in a slow, synced folder), one after the
/// other: with a thread per change, an older change could be written last.
pub struct Saver {
    jobs: Sender<(PathBuf, Settings)>,
    /// Disconnected when the thread has saved everything
    done: Receiver<()>,
}

impl Saver {
    /// Starts the thread. `report` is called on it with the result of every save.
    pub fn start(
        report: impl Fn(&Path, std::io::Result<()>) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (jobs, rx) = mpsc::channel::<(PathBuf, Settings)>();
        let (finished, done) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("settings-save".into())
            .spawn(move || {
                for (path, settings) in rx {
                    report(&path, save(&path, &settings));
                }
                drop(finished);
            })?;
        Ok(Self { jobs, done })
    }

    /// Queues one save.
    pub fn save(&self, path: PathBuf, settings: Settings) {
        let _ = self.jobs.send((path, settings));
    }

    /// Waits until everything queued is saved, at most for `timeout`. To be called before the
    /// process exits, which would end the thread halfway.
    pub fn finish(self, timeout: Duration) {
        drop(self.jobs);
        let _ = self.done.recv_timeout(timeout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gesture::MoveMode;

    /// A fresh, empty temporary folder for one test
    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nubmiddle-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn portable_file_wins_over_appdata() {
        let dir = temp_dir("choose");
        let (exe_dir, appdata) = (dir.join("exe"), dir.join("appdata"));
        std::fs::create_dir_all(&exe_dir).unwrap();
        // Without a file next to the exe: the per-user folder
        assert_eq!(
            choose(Some(&exe_dir), Some(&appdata)),
            appdata.join("nubmiddle").join(FILE_NAME)
        );
        std::fs::write(exe_dir.join(FILE_NAME), "").unwrap();
        assert_eq!(
            choose(Some(&exe_dir), Some(&appdata)),
            exe_dir.join(FILE_NAME)
        );
        assert_eq!(choose(Some(&exe_dir), None), exe_dir.join(FILE_NAME));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_accepts_what_windows_editors_write() {
        let dir = temp_dir("encodings");
        let path = dir.join(FILE_NAME);
        let mut expected = Settings::default();
        expected.gesture.mode = MoveMode::Drag;
        let text = "mode = drag\r\n; 速さ\r\n";
        // UTF-8 with a BOM ("UTF-8 with BOM" in Notepad, Set-Content in Windows PowerShell)
        std::fs::write(&path, format!("\u{feff}{text}")).unwrap();
        assert_eq!(read(&path).unwrap(), (expected.clone(), vec![]));
        // UTF-16LE with a BOM ("UTF-16 LE" in Notepad, `>` in Windows PowerShell)
        let utf16: Vec<u8> = format!("\u{feff}{text}")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(&path, utf16).unwrap();
        assert_eq!(read(&path).unwrap(), (expected.clone(), vec![]));
        // UTF-16BE with a BOM ("UTF-16 BE" in Notepad)
        let utf16: Vec<u8> = format!("\u{feff}{text}")
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        std::fs::write(&path, utf16).unwrap();
        assert_eq!(read(&path).unwrap(), (expected.clone(), vec![]));
        // ANSI (here Shift_JIS): only the comment is unreadable, not the settings
        std::fs::write(&path, b"; \x91\xac\x82\xb3\r\nmode = drag\r\n").unwrap();
        assert_eq!(read(&path).unwrap(), (expected, vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_never_truncates_the_file_in_place() {
        use std::io::Read;

        let dir = temp_dir("atomic");
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, "mode = drag\n").unwrap();
        // Whoever has the old file open still sees all of it: it was replaced, not rewritten
        let mut old = std::fs::File::open(&path).unwrap();
        // The file may be a link into a synced folder: the link stays
        let link = dir.join("link.ini");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        save(&link, &Settings::default()).unwrap();
        let mut text = String::new();
        old.read_to_string(&mut text).unwrap();
        assert_eq!(text, "mode = drag\n");
        assert!(link.is_symlink());
        assert_eq!(read(&path).unwrap(), (Settings::default(), vec![]));
        // Nothing is left behind
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saver_keeps_the_last_change_and_finishes() {
        let dir = temp_dir("saver");
        let path = dir.join(FILE_NAME);
        let saver = Saver::start(|_, result| result.unwrap()).unwrap();
        let mut s = Settings::default();
        for threshold in 0..50 {
            s.gesture.threshold = threshold;
            saver.save(path.clone(), s.clone());
        }
        saver.finish(Duration::from_secs(30));
        assert_eq!(read(&path).unwrap(), (s, vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_reports_an_unreadable_file() {
        let dir = temp_dir("unreadable");
        // A folder in place of the file: it exists but cannot be read
        assert!(read(&dir).is_err());
        // A missing file is not an error
        assert!(read(&dir.join(FILE_NAME)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_then_load() {
        let dir = temp_dir("save");
        let path = dir.join("sub").join(FILE_NAME);
        // A missing file gives the defaults without warnings
        assert_eq!(read(&path).unwrap(), (Settings::default(), vec![]));
        let mut s = Settings::default();
        s.gesture.mode = MoveMode::Drag;
        s.gesture.sensitivity_h = 5.0;
        save(&path, &s).unwrap();
        assert_eq!(read(&path).unwrap(), (s, vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
