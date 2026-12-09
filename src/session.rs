//! A session is a background `fin` that holds the database key for a while after one Touch ID,
//! so later commands, including ones run inside a sandbox that can't show Touch ID, skip it.
//! It listens on a Unix socket in the config folder and gives the key only to the fin that
//! started it: a process run from the same file, whose code signature meets the session's own
//! designated requirement (the same certificate when fin is signed, see the README, or else the
//! very same binary). A build elsewhere, even one signed with the same certificate, gets nothing
//! and asks for Touch ID itself.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use core_foundation::base::TCFType;
use core_foundation::data::CFData;
use security_framework::os::macos::code_signing::{
    Flags, GuestAttributes, SecCode, SecRequirement,
};

use crate::config::{Config, duration_text};
use crate::error::{Error, Result};
use crate::keychain::{self, Key};
use crate::touchid;

const GET_KEY: u8 = b'k';
const LOCK: u8 = b'l';
const READY: &[u8] = b"ready\n";

/// The key, from the running session if there is one, or else after Touch ID, which also starts
/// a session.
pub fn key(cfg: &Config) -> Result<Key> {
    if let Some(key) = from_session(cfg)? {
        return Ok(key);
    }
    let key = unlock(cfg)?;
    if !cfg.session.is_zero() {
        start(cfg, &key)?;
    }
    Ok(key)
}

fn unlock(cfg: &Config) -> Result<Key> {
    touchid::confirm("open your finances").map_err(|e| {
        Error::msg(format!(
            "{e}. Where Touch ID can't appear, run `fin unlock` in a terminal first."
        ))
    })?;
    keychain::load(cfg.env)?.ok_or_else(|| {
        Error::msg(format!(
            "the Keychain has no key for the {} database",
            cfg.env
        ))
    })
}

/// `fin unlock`
pub fn unlock_command(cfg: &Config) -> Result<()> {
    if cfg.session.is_zero() {
        return Err(Error::msg(
            "session = \"0\" in the config, so each command asks for Touch ID",
        ));
    }
    if from_session(cfg)?.is_some() {
        println!("fin is already unlocked.");
        return Ok(());
    }
    start(cfg, &unlock(cfg)?)?;
    println!("Unlocked for {}.", duration_text(cfg.session));
    Ok(())
}

/// `fin lock`
pub fn lock_command(cfg: &Config) -> Result<()> {
    if lock(&cfg.session_socket()?) {
        println!("Locked.");
    } else {
        println!("fin wasn't unlocked.");
    }
    Ok(())
}

fn connect(socket: &Path) -> Result<Option<UnixStream>> {
    match UnixStream::connect(socket) {
        Ok(stream) => {
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            Ok(Some(stream))
        }
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            Ok(None)
        }
        Err(e) => Err(Error::msg(format!(
            "can't reach fin's session at {} ({e}); a sandbox has to allow that socket",
            socket.display()
        ))),
    }
}

/// `None` when nothing is listening, or when the session refuses this binary (one built
/// before a change, say); starting a new session replaces it.
fn from_session(cfg: &Config) -> Result<Option<Key>> {
    let Some(mut stream) = connect(&cfg.session_socket()?)? else {
        return Ok(None);
    };
    stream.write_all(&[GET_KEY])?;
    let mut hex = Vec::with_capacity(64);
    stream.read_to_end(&mut hex)?;
    if hex.is_empty() {
        return Ok(None);
    }
    Key::from_hex(hex).map(Some)
}

fn lock(socket: &Path) -> bool {
    match connect(socket) {
        Ok(Some(mut stream)) => {
            let _ = stream.write_all(&[LOCK]);
            let _ = stream.read(&mut [0]);
            true
        }
        _ => false,
    }
}

fn start(cfg: &Config, key: &Key) -> Result<()> {
    let socket = cfg.session_socket()?;
    lock(&socket);
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["session", &cfg.session.as_secs().to_string()])
        .arg(&socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Its own session, so closing the terminal or Ctrl-C there doesn't end it.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    child
        .stdin
        .take()
        .expect("piped")
        .write_all(key.hex().as_bytes())?;
    let mut ready = [0; READY.len()];
    let started = child.stdout.take().expect("piped").read_exact(&mut ready);
    if started.is_err() || ready != READY {
        let _ = child.kill();
        return Err(Error::msg("fin's session didn't start"));
    }
    Ok(())
}

/// `fin session SECONDS SOCKET`, run only by `start`: reads the key on stdin, says it's ready
/// once it listens, and exits when the time is up or someone locks it.
pub fn serve(seconds: &str, socket: &Path) -> Result<()> {
    let seconds: u64 = seconds
        .parse()
        .map_err(|_| Error::msg("fin session is started by fin itself"))?;
    let mut hex = Vec::with_capacity(64);
    std::io::stdin().take(64).read_to_end(&mut hex)?;
    let key = Key::from_hex(hex)?;
    let me = Me::new()?;

    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    let ours = std::fs::metadata(socket)?.ino();
    // A newer session may have taken the path over; leave its socket alone.
    let stop = move |socket: &Path| -> ! {
        if std::fs::metadata(socket).is_ok_and(|m| m.ino() == ours) {
            let _ = std::fs::remove_file(socket);
        }
        std::process::exit(0)
    };
    std::io::stdout().write_all(READY)?;

    let timed = socket.to_path_buf();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(seconds));
        stop(&timed)
    });

    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut request = [0];
        if stream.read_exact(&mut request).is_err() {
            continue;
        }
        match request[0] {
            LOCK => stop(socket),
            GET_KEY if me.is(&stream) => {
                let _ = stream.write_all(key.hex().as_bytes());
            }
            _ => {}
        }
    }
    Ok(())
}

/// What a process must match to get the key: this binary's file and signature.
struct Me {
    path: PathBuf,
    requirement: SecRequirement,
}

impl Me {
    fn new() -> Result<Me> {
        unsafe extern "C" {
            fn SecCodeCopyDesignatedRequirement(
                code: *const std::ffi::c_void,
                flags: u32,
                requirement: *mut *const std::ffi::c_void,
            ) -> i32;
        }
        let me = SecCode::for_self(Flags::NONE)
            .map_err(|e| Error::msg(format!("code signature: {e}")))?;
        let path = path_of(&me).ok_or_else(|| Error::msg("code signature: fin has no path"))?;
        let mut requirement = std::ptr::null();
        let status =
            unsafe { SecCodeCopyDesignatedRequirement(me.as_CFTypeRef(), 0, &mut requirement) };
        if status != 0 || requirement.is_null() {
            return Err(Error::msg(format!("code signature: error {status}")));
        }
        let requirement = unsafe { SecRequirement::wrap_under_create_rule(requirement as _) };
        Ok(Me { path, requirement })
    }

    /// Identifies the peer by its audit token rather than its pid, which could be reused.
    fn is(&self, stream: &UnixStream) -> bool {
        let mut token = [0u8; 32];
        let mut len = token.len() as libc::socklen_t;
        let found = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERTOKEN,
                token.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if found != 0 || len as usize != token.len() {
            return false;
        }
        let token = CFData::from_buffer(&token);
        let mut attrs = GuestAttributes::new();
        attrs.set_audit_token(token.as_concrete_TypeRef());
        SecCode::copy_guest_with_attribues(None, &attrs, Flags::NONE)
            .ok()
            .filter(|peer| peer.check_validity(Flags::NONE, &self.requirement).is_ok())
            .and_then(|peer| path_of(&peer))
            .is_some_and(|path| path == self.path)
    }
}

fn path_of(code: &SecCode) -> Option<PathBuf> {
    code.path(Flags::NONE).ok()?.to_path()
}
