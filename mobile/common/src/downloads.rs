//! The main WebView's own downloads on iOS. WKWebView cancels an
//! `<a download>` unless the app names the file it goes to, so each one is
//! saved in a directory of its own under the app's temporary directory,
//! which no device backup carries and the system may clear, and the
//! finished file is offered through the platform's share sheet, where Save
//! to Files keeps it where the user picks. A finished download stays an
//! hour for its share sheet, counted from its finish; the next download, or
//! the next start, removes older ones. One download of an address runs at a
//! time: wry names a finished download by its address alone.
//!
//! The page asks for a download two ways: a file of the server by its
//! http(s) address, and bytes it made (a PDF export, a metadata archive) by
//! a `blob:` address. WebKit fetches both with the WebView's own session,
//! so a gateway's cookies go with the request. Any other scheme is refused.
//! No address is logged: a loopback page's carries its bearer token.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tauri::webview::DownloadEvent;
use tauri::Url;

/// How long a finished download is kept for its share sheet.
const KEEP: Duration = Duration::from_secs(60 * 60);

/// The name a download is saved under when WebKit proposes none.
const FALLBACK_NAME: &str = "download";

pub(crate) struct Downloads {
    root: PathBuf,
    /// Downloads WebKit is writing: the address asked for and its file.
    started: Mutex<Vec<(Url, PathBuf)>>,
    next: AtomicU64,
}

/// What the app does with one download event.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Let WebKit save the requested download where the event now names.
    Save,
    /// Cancel the requested download.
    Refuse,
    /// Offer a finished download's file.
    Share(PathBuf),
    /// Nothing to offer: a failed download, or one this app did not start.
    Done,
}

impl Downloads {
    /// Downloads saved under `root`, made on the first one. A previous
    /// run's downloads past their hour go now.
    pub(crate) fn new(root: PathBuf) -> Self {
        let downloads = Self {
            root,
            started: Mutex::new(Vec::new()),
            next: AtomicU64::new(0),
        };
        downloads.prune(SystemTime::now());
        downloads
    }

    /// Answer one WebKit download event: a request gets a file of its own,
    /// written into its `destination`, or is refused; a finished download's
    /// file is offered, and a failed one's removed.
    pub(crate) fn answer(&self, event: DownloadEvent<'_>) -> Answer {
        match event {
            DownloadEvent::Requested { url, destination } => {
                match self.requested(&url, destination) {
                    Some(path) => {
                        *destination = path;
                        Answer::Save
                    }
                    None => Answer::Refuse,
                }
            }
            DownloadEvent::Finished { url, success, .. } => match self.finished(&url, success) {
                Some(path) => Answer::Share(path),
                None => Answer::Done,
            },
            _ => Answer::Done,
        }
    }

    /// A file for a download of `url`, named as WebKit proposed at
    /// `proposed`, in a directory of its own.
    fn requested(&self, url: &Url, proposed: &Path) -> Option<PathBuf> {
        if !matches!(url.scheme(), "http" | "https" | "blob") {
            tracing::warn!(
                scheme = url.scheme(),
                "a download by a scheme the page never asks for is refused"
            );
            return None;
        }
        if self
            .started
            .lock()
            .unwrap()
            .iter()
            .any(|(asked, _)| asked == url)
        {
            tracing::warn!("a download of an address already downloading is refused");
            return None;
        }
        let now = SystemTime::now();
        self.prune(now);
        // WebKit proposes its download directory joined with its suggested
        // name, so a proposal ending in a separator suggested none.
        let named = !proposed.as_os_str().to_string_lossy().ends_with('/');
        let name = proposed
            .file_name()
            .filter(|_| named)
            .map_or_else(|| FALLBACK_NAME.into(), ToOwned::to_owned);
        let stamp = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let serial = self.next.fetch_add(1, Ordering::Relaxed);
        let dir = self.root.join(format!("{stamp}-{serial}"));
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::warn!(%error, "a download's directory could not be made");
            return None;
        }
        let path = dir.join(name);
        self.started
            .lock()
            .unwrap()
            .push((url.clone(), path.clone()));
        Some(path)
    }

    /// The file a finished download of `url` saved, once; a failed
    /// download's directory is removed.
    fn finished(&self, url: &Url, success: bool) -> Option<PathBuf> {
        let path = {
            let mut started = self.started.lock().unwrap();
            let index = started.iter().position(|(asked, _)| asked == url)?;
            started.remove(index).1
        };
        if success && path.is_file() {
            // Its hour counts from now: the directory's time is when WebKit
            // made the file.
            if let Some(dir) = path.parent() {
                let _ =
                    std::fs::File::open(dir).and_then(|dir| dir.set_modified(SystemTime::now()));
            }
            return Some(path);
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
        None
    }

    /// Remove the downloads finished more than `KEEP` before `now`; one
    /// WebKit is still writing stays whatever its age.
    fn prune(&self, now: SystemTime) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        let started = self.started.lock().unwrap();
        for entry in entries.flatten() {
            let dir = entry.path();
            if started
                .iter()
                .any(|(_, path)| path.parent() == Some(dir.as_path()))
            {
                continue;
            }
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| now.duration_since(modified).is_ok_and(|age| age > KEEP));
            if old {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
}

/// Boot's download hook for the main WebView: answer WebKit, and offer a
/// finished download through the platform's share sheet.
#[cfg(target_os = "ios")]
pub(crate) fn on_download<R: tauri::Runtime>(
    downloads: &Downloads,
    webview: tauri::Webview<R>,
    event: DownloadEvent<'_>,
) -> bool {
    use tauri::Manager;
    match downloads.answer(event) {
        Answer::Save | Answer::Done => true,
        Answer::Refuse => false,
        Answer::Share(path) => {
            let state = webview
                .app_handle()
                .state::<std::sync::Arc<crate::AppState>>();
            let shared = state
                .platform()
                .and_then(|platform| platform.share_download(&path));
            if let Err(error) = shared {
                tracing::warn!(%error, "a finished download could not be offered");
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    /// Ask for a download as WebKit does, proposing `proposed`; the answer
    /// and the destination the event was left with.
    fn request(downloads: &Downloads, address: &str, proposed: &str) -> (Answer, PathBuf) {
        let mut destination = PathBuf::from(proposed);
        let answer = downloads.answer(DownloadEvent::Requested {
            url: url(address),
            destination: &mut destination,
        });
        (answer, destination)
    }

    fn finish(downloads: &Downloads, address: &str, success: bool) -> Answer {
        downloads.answer(DownloadEvent::Finished {
            url: url(address),
            path: None,
            success,
        })
    }

    const FILE: &str = "https://ws.example/api/fs/notes/a.md?download=1";
    const OTHER: &str = "https://ws.example/api/fs/old/a.md?download=1";
    const THIRD: &str = "https://ws.example/api/fs/c.md?download=1";

    #[test]
    fn a_file_of_the_server_gets_a_directory_of_its_own_under_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().join("downloads"));

        let (answer, path) = request(&downloads, FILE, "/Downloads/a.md");

        assert_eq!(answer, Answer::Save);
        assert_eq!(path.file_name().unwrap(), "a.md");
        let dir = path.parent().unwrap();
        assert_eq!(dir.parent().unwrap(), tmp.path().join("downloads"));
        assert!(dir.is_dir(), "WebKit writes into a directory that exists");
    }

    #[test]
    fn two_downloads_of_one_name_never_share_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());

        let (_, first) = request(&downloads, FILE, "/Downloads/a.md");
        let (_, second) = request(&downloads, OTHER, "/Downloads/a.md");

        assert_ne!(first.parent(), second.parent());
        assert_eq!(second.file_name().unwrap(), "a.md");
    }

    #[test]
    fn an_address_already_downloading_is_refused_until_it_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());
        let (_, first) = request(&downloads, FILE, "/Downloads/a.md");

        let (answer, path) = request(&downloads, FILE, "/Downloads/a.md");
        assert_eq!(answer, Answer::Refuse);
        assert_eq!(path, PathBuf::from("/Downloads/a.md"));

        std::fs::write(&first, "# a\n").unwrap();
        assert_eq!(finish(&downloads, FILE, true), Answer::Share(first));
        assert_eq!(request(&downloads, FILE, "/Downloads/a.md").0, Answer::Save);
    }

    #[test]
    fn bytes_the_page_made_are_saved_and_other_schemes_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());

        let (answer, path) = request(
            &downloads,
            "blob:https://ws.example/5d2c6f0e-1b7a-4c1e-9f55-0a7c5c2b9e11",
            "/Downloads/a.pdf",
        );
        assert_eq!(answer, Answer::Save);
        assert_eq!(path.file_name().unwrap(), "a.pdf");

        for address in [
            "data:text/plain,hi",
            "file:///etc/hosts",
            "tauri://localhost/x",
        ] {
            let (answer, path) = request(&downloads, address, "/Downloads/x");
            assert_eq!(answer, Answer::Refuse, "{address}");
            assert_eq!(
                path,
                PathBuf::from("/Downloads/x"),
                "{address} keeps WebKit's own"
            );
        }
    }

    #[test]
    fn a_download_webkit_names_nothing_gets_the_fallback_name() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());

        for (address, proposed) in [
            (FILE, "/"),
            (OTHER, "/Downloads/"),
            (THIRD, "/Downloads/.."),
        ] {
            let (answer, path) = request(&downloads, address, proposed);
            assert_eq!(answer, Answer::Save, "{proposed}");
            assert_eq!(path.file_name().unwrap(), FALLBACK_NAME, "{proposed}");
            assert_eq!(
                path.parent().unwrap().parent().unwrap(),
                tmp.path(),
                "{proposed}"
            );
        }
    }

    #[test]
    fn a_finished_download_is_offered_once() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());
        let (_, path) = request(&downloads, FILE, "/Downloads/a.md");
        std::fs::write(&path, "# a\n").unwrap();

        assert_eq!(finish(&downloads, FILE, true), Answer::Share(path.clone()));
        assert_eq!(finish(&downloads, FILE, true), Answer::Done);
        assert!(path.is_file(), "the offered file stays for its share sheet");
    }

    #[test]
    fn a_failed_download_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());
        let (_, path) = request(&downloads, FILE, "/Downloads/a.md");
        std::fs::write(&path, "partial").unwrap();

        assert_eq!(finish(&downloads, FILE, false), Answer::Done);
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn a_success_whose_file_is_missing_offers_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());
        request(&downloads, FILE, "/Downloads/a.md");

        assert_eq!(finish(&downloads, FILE, true), Answer::Done);
    }

    #[test]
    fn a_download_this_app_did_not_start_offers_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());

        assert_eq!(finish(&downloads, FILE, true), Answer::Done);
    }

    #[test]
    fn finished_downloads_go_after_an_hour_and_one_being_written_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());
        let other = OTHER;
        let (_, done) = request(&downloads, FILE, "/Downloads/a.md");
        std::fs::write(&done, "# a\n").unwrap();
        finish(&downloads, FILE, true);
        let (_, writing) = request(&downloads, other, "/Downloads/b.md");

        downloads.prune(SystemTime::now());
        assert!(done.is_file(), "a download within the hour stays");

        downloads.prune(SystemTime::now() + KEEP + Duration::from_secs(60));
        assert!(
            !done.parent().unwrap().exists(),
            "a finished download past the hour goes"
        );
        assert!(
            writing.parent().unwrap().is_dir(),
            "one WebKit is writing stays"
        );
    }

    #[test]
    fn a_downloads_hour_counts_from_its_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = Downloads::new(tmp.path().to_path_buf());
        let (_, path) = request(&downloads, FILE, "/Downloads/a.md");
        std::fs::write(&path, "# a\n").unwrap();
        let dir = path.parent().unwrap();
        let started = SystemTime::now() - KEEP - Duration::from_secs(60);
        std::fs::File::open(dir)
            .unwrap()
            .set_modified(started)
            .unwrap();

        finish(&downloads, FILE, true);
        downloads.prune(SystemTime::now());

        assert!(
            path.is_file(),
            "a download that ran past the hour stays for its sheet"
        );
    }

    #[test]
    fn a_start_removes_the_last_runs_old_downloads() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("1-0");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("a.md"), "# a\n").unwrap();
        let then = SystemTime::now() - KEEP - Duration::from_secs(60);
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(then)
            .unwrap();
        let recent = tmp.path().join("2-0");
        std::fs::create_dir_all(&recent).unwrap();

        Downloads::new(tmp.path().to_path_buf());

        assert!(!old.exists());
        assert!(recent.is_dir());
    }
}
