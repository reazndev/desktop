//! One Nimbra at a time for each user. Two copies would open the same encrypted stores and
//! settings at once. A Mac never starts a second copy of an app (Launch Services brings
//! the running one forward). On Windows a second launch (the Start menu, a shortcut) would,
//! so it brings the running one's window forward and ends, handing it the link it was
//! started with (a click on a notification) if it was. Linux does the same over a socket.

/// Whether this is the only Nimbra running for this user. When it is not, the running one
/// has been brought forward and this one should end without opening anything.
pub fn claim() -> bool {
    platform::claim()
}

#[cfg(target_os = "windows")]
mod platform {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    use windows::core::w;

    pub fn claim() -> bool {
        // Named in this sign-in session only (`Local\`): another user on the PC runs their own.
        // SAFETY: plain Win32 calls with constant strings.
        let mutex = unsafe { CreateMutexW(None, true, w!("Local\\Nimbra.OneInstance")) };
        // The handle is never closed: the mutex is held until the process ends, when Windows
        // lets it go.
        if mutex.is_err() || unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            // The only one, or cannot tell: better to run than to refuse to start.
            return true;
        }
        let handed = crate::notify::launch_link().is_some_and(|link| crate::notify::forward(&link));
        if !handed {
            bring_forward();
        }
        false
    }

    /// The running Nimbra's main window (GPUI's window class, titled Nimbra), restored if
    /// minimized and put in front. A launch from the Start menu may put a window in front.
    fn bring_forward() {
        // SAFETY: plain Win32 calls on a window handle Windows just gave.
        unsafe {
            let Ok(window) = FindWindowW(w!("Zed::Window"), w!("Nimbra")) else {
                return;
            };
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            let _ = SetForegroundWindow(window);
        }
    }
}

/// Linux: the running Nimbra listens on a Unix socket in the user's runtime folder (only
/// they can reach it); a second one hands it the `mailto:` links it was started with (from
/// the desktop's mail handler), which also brings its window forward, and ends.
#[cfg(target_os = "linux")]
mod platform {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    use crate::integration::{Event, post};

    /// At most this much is read from a second Nimbra: a few links.
    const MOST: u64 = 64 * 1024;
    const MOST_LINKS: usize = 16;

    pub fn claim() -> bool {
        // `args` would end the app on one that isn't UTF-8, which Linux allows.
        let links = links_in(std::env::args_os().skip(1).filter_map(|a| a.into_string().ok()));
        let Some(socket) = socket() else {
            // Cannot tell: better to run than to refuse to start.
            post(Event::OpenUrls(links));
            return true;
        };
        // Held until this one listens: two launches at once each found none listening,
        // and the second removed the first's socket, so both ran.
        let _turn = take_turn(&socket);
        if hand_over(&socket, &links) {
            return false;
        }
        // None listening there: what is left is from a Nimbra that has ended.
        let _ = std::fs::remove_file(&socket);
        match UnixListener::bind(&socket) {
            Ok(listener) => listen(listener),
            // Another one started at the same moment and took it.
            Err(_) if hand_over(&socket, &links) => return false,
            Err(_) => {}
        }
        if !links.is_empty() {
            post(Event::OpenUrls(links));
        }
        true
    }

    /// The `mailto:` links among a launch's arguments.
    pub(super) fn links_in(args: impl Iterator<Item = String>) -> Vec<String> {
        args.filter(|arg| arg.len() <= 8 * 1024 && crate::mailto::is_mailto(arg))
            .take(MOST_LINKS)
            .collect()
    }

    /// Sends `links` (none: only to come forward) to the Nimbra listening at `socket`.
    /// Whether one was.
    fn hand_over(socket: &std::path::Path, links: &[String]) -> bool {
        let Ok(mut stream) = UnixStream::connect(socket) else {
            return false;
        };
        let mut message = links.join("\n");
        message.push('\n');
        stream.write_all(message.as_bytes()).is_ok()
    }

    /// Waits for the other launches to have claimed or handed over, then holds the lock
    /// beside `socket` until dropped. `None` when it can't be taken: the launch goes on.
    fn take_turn(socket: &std::path::Path) -> Option<std::fs::File> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .mode(0o600)
            .open(socket.with_extension("lock"))
            .ok()?;
        // SAFETY: a file descriptor this function owns, open until `file` is dropped.
        (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0).then_some(file)
    }

    fn listen(listener: UnixListener) {
        std::thread::Builder::new()
            .name("nimbra-one-instance".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut text = String::new();
                    if stream.take(MOST).read_to_string(&mut text).is_err() {
                        continue;
                    }
                    post(Event::OpenUrls(links_in(text.lines().map(str::to_string))));
                }
            })
            .ok();
    }

    /// The socket's path, in a folder of this user's only. Inside Flatpak, the app's own
    /// folder there, which every copy of the app shares.
    fn socket() -> Option<PathBuf> {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        if !runtime.is_absolute() {
            return None;
        }
        let folder = if std::path::Path::new("/.flatpak-info").exists() {
            runtime.join("app").join(crate::freedesktop::APP_ID)
        } else {
            runtime.join(crate::freedesktop::APP_ID)
        };
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)
            .ok()?;
        // Ours, and no one else's to open.
        let meta = std::fs::metadata(&folder).ok()?;
        // SAFETY: getuid has no preconditions and cannot fail.
        if meta.uid() != unsafe { libc::getuid() } || meta.permissions().mode() & 0o077 != 0 {
            return None;
        }
        Some(folder.join("instance"))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod platform {
    /// macOS keeps one copy itself.
    pub fn claim() -> bool {
        true
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn only_mail_links_are_taken_from_a_launch() {
        let args = ["--foo", "mailto:a@b.c", "https://x.y", "MAILTO:c@d.e"].map(String::from);
        assert_eq!(
            super::platform::links_in(args.into_iter()),
            vec!["mailto:a@b.c".to_string(), "MAILTO:c@d.e".to_string()]
        );
    }
}
