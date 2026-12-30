use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::core_state::AgentSource;
use crate::ipc_bus::protocol::{CURRENT_WIRE_VERSION, IpcError, validate_session_id};

pub const RUNTIME_DIR_ENV: &str = "TERMIBBLE_RUNTIME_DIR";
const SESSIONS_DIR_NAME: &str = "termibble";
const EVENTS_FILE_NAME: &str = "events.jsonl";
const SESSION_FILE_NAME: &str = "session.json";
const LATEST_FILE_NAME: &str = "latest.json";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAgent {
    #[default]
    Any,
    Codex,
    Gemini,
}

impl From<AgentSource> for SessionAgent {
    fn from(value: AgentSource) -> Self {
        match value {
            AgentSource::Codex => Self::Codex,
            AgentSource::Gemini => Self::Gemini,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDescriptor {
    pub v: u8,
    pub session_id: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_addr: Option<String>,
    pub jsonl_path: PathBuf,
    #[serde(default)]
    pub agent: SessionAgent,
    pub started_at_ms: u64,
}

impl SessionDescriptor {
    pub fn validate(&self) -> Result<(), IpcError> {
        if self.v != CURRENT_WIRE_VERSION {
            return Err(IpcError::UnsupportedVersion {
                found: self.v,
                expected: CURRENT_WIRE_VERSION,
            });
        }
        validate_session_id(&self.session_id)?;
        if self.pid == 0 {
            return Err(IpcError::invalid_field("pid", "must be non-zero"));
        }
        if let Some(addr) = &self.tcp_addr {
            let parsed: SocketAddr = addr
                .parse()
                .map_err(|_| IpcError::invalid_field("tcp_addr", "must be a socket address"))?;
            if !parsed.ip().is_loopback() || parsed.port() == 0 {
                return Err(IpcError::invalid_field(
                    "tcp_addr",
                    "must be a non-zero loopback address",
                ));
            }
        }
        if self.jsonl_path.file_name() != Some(OsStr::new(EVENTS_FILE_NAME)) {
            return Err(IpcError::invalid_field(
                "jsonl_path",
                "must point to events.jsonl",
            ));
        }
        Ok(())
    }

    pub fn tcp_socket_addr(&self) -> Result<Option<SocketAddr>, IpcError> {
        self.tcp_addr
            .as_deref()
            .map(|raw| {
                raw.parse::<SocketAddr>()
                    .map_err(|_| IpcError::invalid_field("tcp_addr", "must be a socket address"))
            })
            .transpose()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatestSession {
    pub v: u8,
    pub session_id: String,
    pub session_json: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPaths {
    sessions_root: PathBuf,
    session_id: String,
}

impl SessionPaths {
    pub fn new(
        sessions_root: impl Into<PathBuf>,
        session_id: impl Into<String>,
    ) -> Result<Self, IpcError> {
        let session_id = session_id.into();
        validate_session_id(&session_id)?;
        Ok(Self {
            sessions_root: normalize_root(sessions_root.into()),
            session_id,
        })
    }

    pub fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn session_dir(&self) -> PathBuf {
        self.sessions_root.join(&self.session_id)
    }

    pub fn session_json_path(&self) -> PathBuf {
        self.session_dir().join(SESSION_FILE_NAME)
    }

    pub fn events_jsonl_path(&self) -> PathBuf {
        self.session_dir().join(EVENTS_FILE_NAME)
    }

    pub fn latest_json_path(&self) -> PathBuf {
        self.sessions_root.join(LATEST_FILE_NAME)
    }
}

pub fn normalize_root(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match std::env::current_dir() {
        Ok(current_dir) => current_dir.join(path),
        Err(_) => path,
    }
}

/// Resolves the platform sessions root directory. `TERMIBBLE_RUNTIME_DIR`
/// overrides the sessions root directly (session directories are children of it).
pub fn default_sessions_root() -> PathBuf {
    resolve_sessions_root_from(|key| std::env::var_os(key))
}

pub fn resolve_sessions_root_from<F>(lookup: F) -> PathBuf
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(override_dir) = non_empty_os(lookup(RUNTIME_DIR_ENV)) {
        return normalize_root(PathBuf::from(override_dir));
    }

    #[cfg(windows)]
    {
        if let Some(local_app_data) = non_empty_os(lookup("LOCALAPPDATA")) {
            return normalize_root(
                PathBuf::from(local_app_data)
                    .join(SESSIONS_DIR_NAME)
                    .join("sessions"),
            );
        }
        if let Some(temp) = non_empty_os(lookup("TEMP")) {
            return normalize_root(PathBuf::from(temp).join(SESSIONS_DIR_NAME).join("sessions"));
        }
    }

    #[cfg(unix)]
    {
        if let Some(xdg_runtime) = non_empty_os(lookup("XDG_RUNTIME_DIR")) {
            return normalize_root(
                PathBuf::from(xdg_runtime)
                    .join(SESSIONS_DIR_NAME)
                    .join("sessions"),
            );
        }
        if let Some(tmp_dir) = non_empty_os(lookup("TMPDIR")) {
            return normalize_root(
                PathBuf::from(tmp_dir)
                    .join(SESSIONS_DIR_NAME)
                    .join("sessions"),
            );
        }
    }

    normalize_root(
        std::env::temp_dir()
            .join(SESSIONS_DIR_NAME)
            .join("sessions"),
    )
}

fn non_empty_os(value: Option<OsString>) -> Option<OsString> {
    value.filter(|candidate| !candidate.is_empty())
}

pub fn now_unix_ms() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

pub fn generate_session_id(now_ms: u64, pid: u32) -> String {
    let total_seconds = now_ms / 1_000;
    let days = (total_seconds / 86_400) as i64;
    let seconds_of_day = total_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("termibble-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{pid}")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

pub fn generate_unique_session_id(sessions_root: &Path, now_ms: u64, pid: u32) -> String {
    let base = generate_session_id(now_ms, pid);
    if !sessions_root.join(&base).exists() {
        return base;
    }
    for suffix in 1..=9_999_u32 {
        let candidate = format!("{base}-{suffix}");
        if !sessions_root.join(&candidate).exists() {
            return candidate;
        }
    }
    format!(
        "{base}-{}",
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn ensure_sessions_root(sessions_root: &Path) -> Result<(), IpcError> {
    create_dir_all_private(sessions_root)
        .map_err(|source| IpcError::io("creating sessions root directory", source))
}

pub fn create_owned_session_dir(
    sessions_root: &Path,
    session_id: &str,
) -> Result<SessionPaths, IpcError> {
    validate_session_id(session_id)?;
    let root = normalize_root(sessions_root.to_path_buf());
    ensure_sessions_root(&root)?;
    let session_dir = root.join(session_id);

    for attempt in 0..3 {
        match create_dir_private(&session_dir) {
            Ok(()) => return SessionPaths::new(root, session_id),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if attempt == 2 {
                    return Err(IpcError::io(
                        "creating session directory that already exists",
                        error,
                    ));
                }
                let descriptor_path = session_dir.join(SESSION_FILE_NAME);
                if !descriptor_path.exists() {
                    // Give a concurrently starting listener a moment to publish its descriptor.
                    std::thread::sleep(Duration::from_millis(20));
                }
                if let Ok(descriptor) = load_descriptor_from_dir(&root, session_id)
                    && is_descriptor_live(&descriptor)
                {
                    return Err(IpcError::SessionInUse {
                        session_id: session_id.to_owned(),
                        pid: descriptor.pid,
                    });
                }
                // Stale or corrupt descriptor: remove only the validated child directory.
                remove_session_dir(&root, session_id)?;
            }
            Err(source) => {
                return Err(IpcError::io("creating session directory", source));
            }
        }
    }

    Err(IpcError::invalid_field(
        "session_id",
        "unable to claim session directory",
    ))
}

pub fn load_descriptor_from_dir(
    sessions_root: &Path,
    session_id: &str,
) -> Result<SessionDescriptor, IpcError> {
    validate_session_id(session_id)?;
    let root = normalize_root(sessions_root.to_path_buf());
    let session_dir = root.join(session_id);
    let path = session_dir.join(SESSION_FILE_NAME);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(IpcError::NoActiveSession);
        }
        Err(source) => {
            return Err(IpcError::io("reading session descriptor", source));
        }
    };
    let descriptor: SessionDescriptor = serde_json::from_slice(&bytes)?;
    descriptor.validate()?;
    if descriptor.session_id != session_id {
        return Err(IpcError::invalid_field(
            "session_id",
            "descriptor session id does not match its directory",
        ));
    }
    let expected_jsonl = session_dir.join(EVENTS_FILE_NAME);
    if descriptor.jsonl_path != expected_jsonl {
        return Err(IpcError::invalid_field(
            "jsonl_path",
            "must point to this session's events.jsonl",
        ));
    }
    Ok(descriptor)
}

pub fn write_descriptor(
    paths: &SessionPaths,
    descriptor: &SessionDescriptor,
) -> Result<(), IpcError> {
    descriptor.validate()?;
    atomic_write_json(&paths.session_json_path(), descriptor)
}

pub fn write_latest_pointer(paths: &SessionPaths) -> Result<(), IpcError> {
    let latest = LatestSession {
        v: CURRENT_WIRE_VERSION,
        session_id: paths.session_id().to_owned(),
        session_json: paths.session_json_path(),
    };
    atomic_write_json(&paths.latest_json_path(), &latest)
}

pub fn read_latest_pointer(sessions_root: &Path) -> Option<LatestSession> {
    let root = normalize_root(sessions_root.to_path_buf());
    let path = root.join(LATEST_FILE_NAME);
    let bytes = fs::read(path).ok()?;
    let latest: LatestSession = serde_json::from_slice(&bytes).ok()?;
    if latest.v != CURRENT_WIRE_VERSION {
        return None;
    }
    if validate_session_id(&latest.session_id).is_err() {
        return None;
    }
    let expected = root.join(&latest.session_id).join(SESSION_FILE_NAME);
    if latest.session_json != expected {
        return None;
    }
    Some(latest)
}

pub fn resolve_active_session(
    sessions_root: &Path,
    session_id_override: Option<&str>,
) -> Result<SessionDescriptor, IpcError> {
    let root = normalize_root(sessions_root.to_path_buf());
    if let Some(session_id) = session_id_override {
        validate_session_id(session_id)?;
        let descriptor = load_descriptor_from_dir(&root, session_id)?;
        if !is_descriptor_live(&descriptor) {
            return Err(IpcError::NoActiveSession);
        }
        return Ok(descriptor);
    }

    if let Some(latest) = read_latest_pointer(&root)
        && let Ok(descriptor) = load_descriptor_from_dir(&root, &latest.session_id)
        && is_descriptor_live(&descriptor)
    {
        return Ok(descriptor);
    }

    scan_live_sessions(&root)
}

fn scan_live_sessions(sessions_root: &Path) -> Result<SessionDescriptor, IpcError> {
    let entries = match fs::read_dir(sessions_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(IpcError::NoActiveSession);
        }
        Err(source) => {
            return Err(IpcError::io("scanning sessions directory", source));
        }
    };

    let mut best: Option<SessionDescriptor> = None;
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_session_id(&name).is_err() {
            continue;
        }
        let Ok(descriptor) = load_descriptor_from_dir(sessions_root, &name) else {
            continue;
        };
        if !is_descriptor_live(&descriptor) {
            continue;
        }
        let is_better = match &best {
            None => true,
            Some(current) => {
                (descriptor.started_at_ms, descriptor.session_id.as_str())
                    > (current.started_at_ms, current.session_id.as_str())
            }
        };
        if is_better {
            best = Some(descriptor);
        }
    }
    best.ok_or(IpcError::NoActiveSession)
}

pub fn is_descriptor_live(descriptor: &SessionDescriptor) -> bool {
    descriptor.pid != 0 && is_process_alive(descriptor.pid)
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        windows_process_alive(pid)
    }
    #[cfg(unix)]
    {
        unix_process_alive(pid)
    }
    #[cfg(not(any(windows, unix)))]
    {
        true
    }
}

#[cfg(windows)]
fn windows_process_alive(pid: u32) -> bool {
    use std::ffi::c_void;

    type Handle = *mut c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    #[allow(non_snake_case)]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }

    // SAFETY: all pointers passed to Win32 are valid stack locals and the handle
    // returned by OpenProcess is closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0_u32;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        let _ = CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

#[cfg(unix)]
fn unix_process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }

    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }

    // SAFETY: signal 0 performs only existence/permission checking and does not
    // deliver a signal. EPERM (1) means the process exists but is not ours.
    let result = unsafe { kill(pid, 0) };
    if result == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(1)
}

pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), IpcError> {
    let parent = path
        .parent()
        .ok_or_else(|| IpcError::invalid_field("path", "target has no parent directory"))?;
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| IpcError::invalid_field("path", "target has no valid file name"))?;
    let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp-{}-{counter}", std::process::id()));
    let bytes = serde_json::to_vec(value)?;

    let write_result = (|| -> io::Result<()> {
        let mut file = create_private_file(&tmp_path)?;
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(source) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(IpcError::io("writing temporary descriptor", source));
    }

    let mut last_error = None;
    for attempt in 0..4 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(error) if attempt < 3 && windows_rename_retryable(&error) => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(source) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(IpcError::io("atomically replacing descriptor", source));
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    match last_error {
        Some(source) => Err(IpcError::io("atomically replacing descriptor", source)),
        None => Err(IpcError::invalid_field(
            "path",
            "unable to replace descriptor",
        )),
    }
}

fn windows_rename_retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::AlreadyExists
    )
}

pub fn remove_session_dir(sessions_root: &Path, session_id: &str) -> Result<(), IpcError> {
    validate_session_id(session_id)?;
    let root = normalize_root(sessions_root.to_path_buf());
    let session_dir = root.join(session_id);
    if session_dir.parent() != Some(root.as_path()) {
        return Err(IpcError::InvalidSessionId {
            reason: "session directory escapes sessions root",
        });
    }
    match fs::remove_dir_all(&session_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(IpcError::io("removing session directory", source)),
    }
}

pub fn remove_latest_if_owned(sessions_root: &Path, session_id: &str) {
    let root = normalize_root(sessions_root.to_path_buf());
    if let Some(latest) = read_latest_pointer(&root)
        && latest.session_id == session_id
    {
        let _ = fs::remove_file(root.join(LATEST_FILE_NAME));
    }
}

pub fn cleanup_session(paths: &SessionPaths) {
    let _ = remove_session_dir(paths.sessions_root(), paths.session_id());
    remove_latest_if_owned(paths.sessions_root(), paths.session_id());
}

pub fn ensure_events_file(path: &Path) -> Result<(), IpcError> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    apply_private_file_mode(&mut options);
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(source) => Err(IpcError::io("creating events.jsonl", source)),
    }
}

fn create_dir_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

fn create_dir_all_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    apply_private_file_mode(&mut options);
    options.open(path)
}

fn apply_private_file_mode(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    {
        let _ = options;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_root(label: &str) -> PathBuf {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "termibble-session-unit-{label}-{}-{counter}",
            std::process::id()
        ))
    }

    #[test]
    fn generates_prd_shaped_session_ids() {
        // 2026-12-29T13:22:00Z in epoch milliseconds.
        let id = generate_session_id(1_798_550_520_000, 4812);
        assert_eq!(id, "termibble-20261229-132200-4812");
        assert!(validate_session_id(&id).is_ok());
    }

    #[test]
    fn resolves_platform_roots_with_override_and_fallbacks() {
        let override_root = resolve_sessions_root_from(|key| {
            (key == RUNTIME_DIR_ENV).then(|| OsString::from("relative-root"))
        });
        assert!(override_root.ends_with("relative-root"));
        assert!(override_root.is_absolute());

        let temp = std::env::temp_dir();
        let fallback = resolve_sessions_root_from(|key| {
            (key == "TEMP" || key == "TMPDIR").then(|| temp.clone().into_os_string())
        });
        assert!(fallback.ends_with("sessions"));
    }

    #[test]
    fn descriptor_validation_rejects_bad_endpoints_and_paths() {
        let mut descriptor = SessionDescriptor {
            v: 1,
            session_id: "session-1".to_owned(),
            pid: std::process::id(),
            tcp_addr: Some("127.0.0.1:5000".to_owned()),
            jsonl_path: PathBuf::from("events.jsonl"),
            agent: SessionAgent::Codex,
            started_at_ms: 1,
        };
        assert!(descriptor.validate().is_ok());

        descriptor.tcp_addr = Some("0.0.0.0:5000".to_owned());
        assert!(descriptor.validate().is_err());
        descriptor.tcp_addr = Some("127.0.0.1:0".to_owned());
        assert!(descriptor.validate().is_err());
        descriptor.tcp_addr = Some("127.0.0.1:5000".to_owned());
        descriptor.pid = 0;
        assert!(descriptor.validate().is_err());
        descriptor.pid = 10;
        descriptor.jsonl_path = PathBuf::from("other.jsonl");
        assert!(descriptor.validate().is_err());
    }

    #[test]
    fn atomic_descriptor_and_latest_pointer_round_trip() {
        let root = unique_test_root("descriptor");
        let paths = SessionPaths::new(root.clone(), "session-1").expect("valid paths");
        ensure_sessions_root(paths.sessions_root()).expect("root");
        fs::create_dir_all(paths.session_dir()).expect("session dir");
        let descriptor = SessionDescriptor {
            v: CURRENT_WIRE_VERSION,
            session_id: "session-1".to_owned(),
            pid: std::process::id(),
            tcp_addr: Some("127.0.0.1:43210".to_owned()),
            jsonl_path: paths.events_jsonl_path(),
            agent: SessionAgent::Gemini,
            started_at_ms: 42,
        };
        write_descriptor(&paths, &descriptor).expect("writes descriptor");
        assert_eq!(
            load_descriptor_from_dir(&root, "session-1").expect("loads"),
            descriptor
        );
        write_latest_pointer(&paths).expect("writes latest");
        let latest = read_latest_pointer(&root).expect("reads latest");
        assert_eq!(latest.session_id, "session-1");
        assert_eq!(latest.session_json, paths.session_json_path());
        assert!(!root.join("session.json.tmp").exists());
        cleanup_session(&paths);
        assert!(!root.exists() || fs::read_dir(&root).expect("dir").next().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stale_session_directory_is_reclaimed_but_live_session_is_rejected() {
        let root = unique_test_root("stale");
        let paths = SessionPaths::new(root.clone(), "session-live").expect("paths");
        ensure_sessions_root(&root).expect("root");
        fs::create_dir_all(paths.session_dir()).expect("dir");
        let live = SessionDescriptor {
            v: 1,
            session_id: "session-live".to_owned(),
            pid: std::process::id(),
            tcp_addr: Some("127.0.0.1:43211".to_owned()),
            jsonl_path: paths.events_jsonl_path(),
            agent: SessionAgent::Any,
            started_at_ms: 1,
        };
        write_descriptor(&paths, &live).expect("descriptor");
        assert!(matches!(
            create_owned_session_dir(&root, "session-live"),
            Err(IpcError::SessionInUse { .. })
        ));

        let stale_root = unique_test_root("stale-dead");
        let stale_paths = SessionPaths::new(stale_root.clone(), "session-dead").expect("paths");
        ensure_sessions_root(&stale_root).expect("root");
        fs::create_dir_all(stale_paths.session_dir()).expect("dir");
        let stale = SessionDescriptor {
            session_id: "session-dead".to_owned(),
            pid: 0,
            jsonl_path: stale_paths.events_jsonl_path(),
            ..live.clone()
        };
        fs::write(stale_paths.session_json_path(), bytes_of(&stale)).expect("stale descriptor");
        let reclaimed =
            create_owned_session_dir(&stale_root, "session-dead").expect("reclaims stale session");
        assert!(reclaimed.session_dir().exists());

        cleanup_session(&paths);
        cleanup_session(&reclaimed);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(stale_root);
    }

    fn bytes_of(descriptor: &SessionDescriptor) -> Vec<u8> {
        serde_json::to_vec(descriptor).expect("serializes")
    }
}
