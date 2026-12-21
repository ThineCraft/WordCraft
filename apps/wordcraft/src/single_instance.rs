//! One WordCraft per Windows sign-in or Linux/BSD display, in the ThineCraft bundle: a launch that
//! only names files hands them to the WordCraft that is already running, where they open as
//! documents, and exits. Ported from PdfCraft's `single_instance`, with the same protocol.
//!
//! DriveCraft's Open with starts `wordcraft.exe -- "<file>"`, once per file, so without this every
//! file would get its own process and window. The first WordCraft listens on a Unix domain socket.
//! On Windows (10 1803 and later) it is in `%LOCALAPPDATA%\WordCraft` and is named after the Windows
//! session (`instance-s1.sock` for session 1), so two sign-ins of the same user never open files in
//! each other's windows. On Linux and the BSDs it is in `$XDG_RUNTIME_DIR/wordcraft` and is named
//! after the display. Either way it lives in a folder only the user can reach. The exchange is one
//! line each way: a JSON request naming absolute paths (`{"open":[…]}`), and `ok`.
//!
//! Every failure falls back to the old behaviour: a launch that can't hand its files over within a
//! few seconds opens its own window. `--new-window`, any other option, or no files at all also
//! starts a window of its own. macOS keeps its behaviour (Finder opens reach the running app through
//! Apple events).
//!
//! On Windows the socket comes from `uds_windows`: `std` has no Unix sockets on Windows, and calling
//! Winsock directly would need `unsafe`, which the workspace forbids.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use std::time::Duration;

#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

use craft::platform::open::IntakeSender;

/// Longest request read: one line of JSON, far longer than any real list of paths.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
const MAX_REQUEST: u64 = 1 << 20;

/// How long either side waits for the other before giving up.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
const TIMEOUT: Duration = Duration::from_secs(5);

/// What this launch should do.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
pub enum Claim {
    /// The running WordCraft took the files: exit without a window.
    HandedOff,
    /// This is the first WordCraft: open a window and accept later launches' files.
    Primary(Server),
    /// Open a window of its own and accept nothing.
    Alone,
}

/// Files that arrived before the window's intake existed, then the intake's sender.
#[derive(Default)]
struct Delivery {
    sender: Option<IntakeSender>,
    waiting: Vec<Vec<PathBuf>>,
}

/// The first WordCraft's end of the socket. A background thread accepts launches until the process
/// exits and queues their files; [`Server::attach`] connects them to the window's intake. Files a
/// launch hands over before that are kept, in order, until the window attaches.
pub struct Server {
    delivery: Arc<Mutex<Delivery>>,
}

impl Server {
    #[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
    fn new() -> Self {
        Self { delivery: Arc::default() }
    }

    /// Sends what is waiting to `sender`, and everything that arrives later.
    pub fn attach(&self, sender: &IntakeSender) {
        let mut delivery = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        for batch in delivery.waiting.drain(..) {
            sender.open(batch);
        }
        delivery.sender = Some(sender.clone());
    }
}

/// Queue files from another launch: on the intake once the window attached, otherwise until then.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
fn deliver(delivery: &Mutex<Delivery>, paths: Vec<String>) {
    let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    let mut delivery = delivery.lock().unwrap_or_else(PoisonError::into_inner);
    match &delivery.sender {
        // `open` makes each path absolute.
        Some(sender) => sender.open(paths),
        None => delivery.waiting.push(paths),
    }
}

/// The request a launch sends: `{"open":[…]}` and a newline.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
pub fn request(paths: &[String]) -> String {
    let mut line = serde_json::json!({ "open": paths }).to_string();
    line.push('\n');
    line
}

/// The paths a request names, or `None` when it isn't a request: anything but one JSON object whose
/// `open` is a non-empty list of non-empty strings.
#[cfg_attr(not(any(windows, all(unix, not(target_os = "macos")))), allow(dead_code))]
pub fn parse_request(line: &str) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).ok()?;
    let open = value.get("open")?.as_array()?;
    let paths = open.iter().map(|p| p.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect::<Option<Vec<String>>>()?;
    (!paths.is_empty()).then_some(paths)
}

/// File arguments made absolute against this launch's working folder, which the running app doesn't
/// share. A path that can't be made absolute is sent as it is.
pub fn absolute(paths: &[String]) -> Vec<String> {
    paths.iter().map(|p| std::path::absolute(p).map_or_else(|_| p.clone(), |a| a.to_string_lossy().into_owned())).collect()
}

/// Whether a launch may hand its files over: it names files, all of them valid text, and asks for
/// nothing else (no `--new-window`, no `--sample`, no control channel).
pub fn may_hand_off(files: &[String], non_unicode_files: bool, new_window: bool, other_options: bool) -> bool {
    !files.is_empty() && !non_unicode_files && !new_window && !other_options
}

/// Decide what this launch does. `files` are absolute ([`absolute`]); `may_hand_off` is false when
/// the launch asked for anything besides opening files, so it gets its own window.
pub fn claim(files: &[String], may_hand_off: bool, profile_root: Option<&std::path::Path>) -> Claim {
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    {
        match socket_path(profile_root) {
            Some(path) => claim_at(&path, files, may_hand_off),
            None => Claim::Alone,
        }
    }
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    {
        let _ = (files, may_hand_off, profile_root);
        Claim::Alone
    }
}

/// The socket in `%LOCALAPPDATA%\WordCraft`, or inside the nightly profile's `single-instance`
/// folder when running isolated; none when `%LOCALAPPDATA%` is unset.
#[cfg(windows)]
fn socket_path(profile_root: Option<&std::path::Path>) -> Option<PathBuf> {
    let name = socket_name(session_id(), std::env::var("SESSIONNAME").ok().as_deref());
    if let Some(root) = profile_root {
        return Some(root.join("single-instance").join(name));
    }
    // %LOCALAPPDATA% is private to the user's sign-in, so other accounts can't receive this user's
    // file paths or send it files to open.
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|d| PathBuf::from(d).join("WordCraft").join(name))
}

/// The socket in `$XDG_RUNTIME_DIR/wordcraft`, or inside the nightly profile's `single-instance`
/// folder when running isolated; none when `$XDG_RUNTIME_DIR` is unset.
#[cfg(all(unix, not(target_os = "macos")))]
fn socket_path(profile_root: Option<&std::path::Path>) -> Option<PathBuf> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let name = display_socket_name(var("WAYLAND_DISPLAY").or_else(|| var("DISPLAY")).as_deref());
    if let Some(root) = profile_root {
        return Some(root.join("single-instance").join(name));
    }
    // The XDG base directory spec makes it the user's own (mode 0700).
    var("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("wordcraft").join(name))
}

/// The socket's file name for a display (`WAYLAND_DISPLAY`, else `DISPLAY`): a launch opens its
/// files on the display it was started on. Letters, digits, `-`, `_` and `.` are kept, and of those
/// the last 32.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn display_socket_name(display: Option<&str>) -> String {
    let kept: Vec<char> = display.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
    let display: String = kept.get(kept.len().saturating_sub(32)..).unwrap_or_default().iter().collect();
    if display.is_empty() { "instance.sock".to_string() } else { format!("instance-{display}.sock") }
}

/// The Windows session this process runs in, from its access token. `None` if Windows won't say.
#[cfg(windows)]
fn session_id() -> Option<u32> {
    use winsafe::{HACCESSTOKEN, TokenInfo, co::TOKEN_INFORMATION_CLASS};
    match HACCESSTOKEN::GetCurrentProcessToken().GetTokenInformation(TOKEN_INFORMATION_CLASS::SessionId) {
        Ok(TokenInfo::SessionId(id)) => Some(*id),
        _ => None,
    }
}

/// The socket's file name for a Windows session: the token's session id, and only if that can't be
/// read, `SESSIONNAME` with letters, digits and `-` kept.
#[cfg_attr(not(windows), allow(dead_code))]
fn socket_name(session: Option<u32>, session_name: Option<&str>) -> String {
    if let Some(id) = session {
        return format!("instance-s{id}.sock");
    }
    let name: String = session_name.unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(32).collect();
    if name.is_empty() { "instance.sock".to_string() } else { format!("instance-{name}.sock") }
}

/// Held while a launch finds out whether it is the first, so launches that start together take
/// turns: the first one is listening before the next one looks. The lock is on a file beside the
/// socket, which is never deleted; the system releases it when the process ends. Best effort.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn election(socket: &std::path::Path) -> Option<std::fs::File> {
    if let Some(dir) = socket.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(socket.with_extension("lock")).ok()?;
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                log::info!("single instance: no election lock ({e})");
                return None;
            }
        }
    }
}

/// [`claim`] with the socket at `path`.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn claim_at(path: &std::path::Path, files: &[String], may_hand_off: bool) -> Claim {
    // Released when this function returns: by then this launch listens, or has handed over.
    let _election = election(path);
    // Two launches can start together: the one that loses the race to bind hands over to the one
    // that won. A third round is for a socket that vanishes in between.
    for _ in 0..3 {
        match UnixStream::connect(path) {
            Ok(stream) => {
                if !may_hand_off {
                    return Claim::Alone;
                }
                return match hand_off(&stream, files) {
                    Ok(()) => Claim::HandedOff,
                    Err(e) => {
                        log::warn!("couldn't hand the files to the running WordCraft ({e}); opening a new window");
                        Claim::Alone
                    }
                };
            }
            // Nobody is listening: no socket yet, or one left by a WordCraft that didn't exit
            // cleanly. Clear it and become the first. Removed without asking `path.exists()`
            // first: on Windows that follows the socket's reparse point, which can fail.
            Err(_) => match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                // Another launch has bound the socket and is about to listen: try it again.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => {
                    log::info!("single instance off: can't clear {} ({e})", path.display());
                    return Claim::Alone;
                }
            },
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match UnixListener::bind(path) {
            Ok(listener) => return serve(listener),
            // Another launch bound it first: hand over to that one on the next round.
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            // Older Windows, a path too long for a socket address, a file system without socket
            // support: this launch works as before.
            Err(e) => {
                log::info!("single instance off: can't listen at {} ({e})", path.display());
                return Claim::Alone;
            }
        }
    }
    Claim::Alone
}

/// Send `files` over `stream` and wait for the running app's `ok`.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn hand_off(stream: &UnixStream, files: &[String]) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut writer = stream;
    writer.write_all(request(files).as_bytes())?;
    let mut reply = String::new();
    std::io::BufReader::new(stream.take(16)).read_line(&mut reply)?;
    if reply == "ok\n" { Ok(()) } else { Err(std::io::Error::other("the running WordCraft didn't confirm")) }
}

/// Accept launches on a background thread for as long as the process runs.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn serve(listener: UnixListener) -> Claim {
    let server = Server::new();
    let delivery = Arc::clone(&server.delivery);
    let started = std::thread::Builder::new().name("single-instance".into()).spawn(move || {
        for stream in listener.incoming() {
            let result = stream.and_then(|s| receive(&s, &delivery));
            if let Err(e) = result {
                log::warn!("single instance: a launch's request failed ({e})");
                // Don't spin if accepting keeps failing.
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
    match started {
        Ok(_) => Claim::Primary(server),
        Err(e) => {
            log::warn!("single instance off: no listener thread ({e})");
            Claim::Alone
        }
    }
}

/// Read one launch's request, queue its files and confirm.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn receive(stream: &UnixStream, delivery: &Mutex<Delivery>) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut line = String::new();
    std::io::BufReader::new(stream.take(MAX_REQUEST)).read_line(&mut line)?;
    // A launch that wanted its own window only checked that this one is running.
    if line.is_empty() {
        return Ok(());
    }
    let paths = parse_request(&line).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not an open request"))?;
    deliver(delivery, paths);
    let mut writer = stream;
    writer.write_all(b"ok\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    use craft::host::Wake;
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    use craft::platform::open::{FileIntake, Intake};

    #[test]
    fn a_request_names_the_paths_and_round_trips() {
        let paths = vec![r"C:\Users\me\Documents\Letter.docx".to_string(), r"D:\Notes\Plan „A“ 1.docx".to_string(), "-odd.name".to_string()];
        let line = request(&paths);
        assert!(line.ends_with('\n') && !line.trim_end().contains('\n'), "one line");
        assert_eq!(parse_request(&line), Some(paths));
    }

    #[test]
    fn anything_but_a_list_of_paths_is_refused() {
        for line in ["", "ok\n", "{}", r#"{"open":[]}"#, r#"{"open":[""]}"#, r#"{"open":["a.docx",3]}"#, r#"{"open":"a.docx"}"#, "[\"a.docx\"]"] {
            assert_eq!(parse_request(line), None, "{line:?}");
        }
    }

    #[test]
    fn relative_paths_are_made_absolute_against_this_launch() {
        let out = absolute(&["Letter.docx".to_string(), "-odd.name".to_string()]);
        let here = std::env::current_dir().unwrap_or_default();
        assert_eq!(out, vec![here.join("Letter.docx").to_string_lossy().into_owned(), here.join("-odd.name").to_string_lossy().into_owned()]);
    }

    #[test]
    fn only_a_launch_that_just_names_files_hands_them_over() {
        let files = vec!["a.docx".to_string()];
        assert!(may_hand_off(&files, false, false, false));
        assert!(!may_hand_off(&[], false, false, false), "no files");
        assert!(!may_hand_off(&files, false, true, false), "--new-window");
        assert!(!may_hand_off(&files, false, false, true), "another option");
        assert!(!may_hand_off(&files, true, false, false), "a name that is not text can't be sent");
    }

    #[test]
    fn each_display_gets_its_own_socket_name() {
        assert_eq!(display_socket_name(Some("wayland-0")), "instance-wayland-0.sock");
        assert_ne!(display_socket_name(Some("wayland-0")), display_socket_name(Some("wayland-1")));
        assert_eq!(display_socket_name(Some("../../x/y")), "instance-....xy.sock", "never a path");
        assert_eq!(display_socket_name(None), "instance.sock");
    }

    #[test]
    fn each_windows_session_gets_its_own_socket_name() {
        assert_eq!(socket_name(Some(1), None), socket_name(Some(1), Some("Console")));
        assert_ne!(socket_name(Some(2), None), socket_name(Some(1), None));
        assert_eq!(socket_name(None, Some(r"..\x/y:z")), "instance-xyz.sock", "never a path");
        assert_eq!(socket_name(None, None), "instance.sock");
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    fn socket(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wordcraft-instance-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(socket_name(None, None))
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    fn file(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn a_files_only_launch_hands_its_files_to_the_first() {
        let path = socket("hand-off");
        let Claim::Primary(first) = claim_at(&path, &[], true) else { panic!("the first launch listens") };
        let (intake, sender) = FileIntake::new(Wake::none());
        first.attach(&sender);
        let text = |name: &str| file(name).to_string_lossy().into_owned();
        // The reply `ok` is sent after the batch is queued, so it is there once the launch returns.
        assert!(matches!(claim_at(&path, &[text("a.docx"), text("-odd.name")], true), Claim::HandedOff));
        assert_eq!(intake.take(), vec![Intake::Open(vec![file("-odd.name"), file("a.docx")])]);
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn files_that_arrive_before_the_window_wait_for_it_in_order() {
        let path = socket("early");
        let Claim::Primary(first) = claim_at(&path, &[], true) else { panic!("the first launch listens") };
        assert!(matches!(claim_at(&path, &[file("one.docx").to_string_lossy().into_owned()], true), Claim::HandedOff));
        assert!(matches!(claim_at(&path, &[file("two.docx").to_string_lossy().into_owned()], true), Claim::HandedOff));
        let (intake, sender) = FileIntake::new(Wake::none());
        first.attach(&sender);
        assert_eq!(intake.take(), vec![Intake::Open(vec![file("one.docx")]), Intake::Open(vec![file("two.docx")])]);
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn no_files_or_a_new_window_keeps_its_own_window_and_hands_nothing_over() {
        let path = socket("alone");
        let Claim::Primary(first) = claim_at(&path, &[], true) else { panic!("the first launch listens") };
        let (intake, sender) = FileIntake::new(Wake::none());
        first.attach(&sender);
        // `may_hand_off` is false for no files, `--new-window` and any other option.
        assert!(matches!(claim_at(&path, &[file("b.docx").to_string_lossy().into_owned()], false), Claim::Alone));
        assert!(intake.take().is_empty());
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn a_running_instance_that_never_answers_is_given_up_on_within_the_timeout() {
        let path = socket("dead");
        std::fs::create_dir_all(path.parent().unwrap_or(&path)).unwrap_or_default();
        // Accepts and never replies: the connect works, the confirmation never comes.
        let listener = UnixListener::bind(&path).expect("bind");
        let held = std::thread::spawn(move || listener.accept().map(|(stream, _)| (stream, std::thread::sleep(TIMEOUT + Duration::from_secs(2)))));
        let started = std::time::Instant::now();
        let claimed = claim_at(&path, &[file("a.docx").to_string_lossy().into_owned()], true);
        assert!(matches!(claimed, Claim::Alone), "opens its own window");
        assert!(started.elapsed() < TIMEOUT + Duration::from_secs(3), "gave up in {:?}", started.elapsed());
        drop(held);
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn launches_started_together_share_one_window() {
        let path = socket("together");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let launches: Vec<_> = (0..8)
            .map(|i| {
                let (path, barrier) = (path.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    claim_at(&path, &[format!("C:\\{i}.docx")], true)
                })
            })
            .collect();
        let claims: Vec<Claim> = launches.into_iter().filter_map(|t| t.join().ok()).collect();
        assert_eq!(claims.iter().filter(|c| matches!(c, Claim::Primary(_))).count(), 1, "one window");
        assert_eq!(claims.iter().filter(|c| matches!(c, Claim::HandedOff)).count(), 7, "the rest hand over");
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[test]
    fn a_socket_left_by_a_crashed_instance_is_replaced() {
        let path = socket("stale");
        std::fs::create_dir_all(path.parent().unwrap_or(&path)).unwrap_or_default();
        // Bind and drop: the file stays, nobody listens.
        drop(UnixListener::bind(&path));
        assert!(matches!(claim_at(&path, &["C:\\a.docx".into()], true), Claim::Primary(_)));
    }
}
