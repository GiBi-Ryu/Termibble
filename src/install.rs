use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub const MANAGED_BLOCK_START: &str = "# >>> termibble >>>";
pub const MANAGED_BLOCK_END: &str = "# <<< termibble <<<";

#[cfg(windows)]
pub const BINARY_NAME: &str = "termibble.exe";
#[cfg(not(windows))]
pub const BINARY_NAME: &str = "termibble";

const DEFAULT_WINDOWS_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum InstallError {
    Io { context: String, source: io::Error },
    Message(String),
}

impl InstallError {
    fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Message(_) => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallOptions {
    pub dir: Option<PathBuf>,
    pub no_path: bool,
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathUpdate {
    Skipped,
    Updated { target: Option<PathBuf> },
    AlreadyConfigured { target: Option<PathBuf> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub installed_path: PathBuf,
    pub copied: bool,
    pub path_update: PathUpdate,
    pub shadowing: Vec<PathBuf>,
    pub leftover_old: Option<PathBuf>,
}

impl InstallReport {
    pub fn render(&self) -> String {
        let mut output = String::new();
        output.push_str(&format!(
            "Installed Termibble: {}\n",
            self.installed_path.display()
        ));
        if self.copied {
            output.push_str("Binary: copied current executable\n");
        } else {
            output.push_str("Binary: already current at destination (copy skipped)\n");
        }
        match &self.path_update {
            PathUpdate::Skipped => output.push_str("PATH: unchanged (--no-path)\n"),
            PathUpdate::AlreadyConfigured { target } => {
                output.push_str(&format!(
                    "PATH: already configured ({})\n",
                    describe_path_target(target.as_deref())
                ));
            }
            PathUpdate::Updated { target } => {
                output.push_str(&format!(
                    "PATH: updated ({})\n",
                    describe_path_target(target.as_deref())
                ));
                output.push_str("  Open a new terminal tab to use `termibble` from PATH.\n");
                if let Some(install_dir) = self.installed_path.parent() {
                    output.push_str(&format!(
                        "  Refresh this session: {}\n",
                        refresh_path_command(install_dir, target.as_deref())
                    ));
                }
            }
        }
        if let Some(old) = &self.leftover_old {
            output.push_str(&format!(
                "[WARN] Leftover backup could not be removed: {}\n       It will be cleaned up on the next install or uninstall.\n",
                old.display()
            ));
        }
        for shadow in &self.shadowing {
            output.push_str(&format!(
                "[WARN] Shadowing termibble binary found earlier on PATH: {}\n       Remove it so the new install wins: {}\n",
                shadow.display(),
                removal_command(shadow, cfg!(windows))
            ));
        }
        output
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallOptions {
    pub dir: Option<PathBuf>,
    pub keep_path: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub binary_path: PathBuf,
    pub binary_removed: bool,
    pub renamed_to_old: Option<PathBuf>,
    pub cleanup_command: Option<String>,
    pub old_removed: bool,
    pub old_leftover: Option<PathBuf>,
    pub path_updated: bool,
    pub path_kept: bool,
    pub path_targets: Vec<PathBuf>,
}

impl UninstallReport {
    pub fn render(&self) -> String {
        let mut output = String::new();
        if let Some(old) = &self.renamed_to_old {
            output.push_str(&format!(
                "Binary: renamed running executable to {}\n",
                old.display()
            ));
            if let Some(command) = &self.cleanup_command {
                output.push_str(&format!(
                    "  Remove it after this process exits: {command}\n"
                ));
            }
        } else if self.binary_removed {
            output.push_str(&format!("Removed binary: {}\n", self.binary_path.display()));
        } else if let Some(command) = &self.cleanup_command {
            output.push_str(&format!(
                "Binary: could not delete locked executable {}\n  Clean up after exit: {command}\n",
                self.binary_path.display()
            ));
        } else {
            output.push_str(&format!(
                "Binary: not present at {}\n",
                self.binary_path.display()
            ));
        }
        if self.old_removed {
            output.push_str(&format!(
                "Removed leftover backup: {}\n",
                path_with_suffix(&self.binary_path, ".old").display()
            ));
        }
        if let Some(old) = &self.old_leftover
            && self.renamed_to_old.as_ref() != Some(old)
        {
            output.push_str(&format!(
                "[WARN] Leftover backup could not be removed: {}\n       Clean up with: {}\n",
                old.display(),
                removal_command(old, cfg!(windows))
            ));
        }
        if self.path_kept {
            output.push_str("PATH: kept (--keep-path)\n");
        } else if self.path_updated {
            if self.path_targets.is_empty() {
                output.push_str("PATH: removed from User PATH (HKCU\\Environment\\Path)\n");
            } else {
                for target in &self.path_targets {
                    output.push_str(&format!(
                        "PATH: removed managed block from {}\n",
                        target.display()
                    ));
                }
            }
        } else {
            output.push_str("PATH: unchanged (no managed termibble entry found)\n");
        }
        output
    }
}

pub const fn binary_name() -> &'static str {
    BINARY_NAME
}

pub fn default_install_dir() -> Result<PathBuf, InstallError> {
    let local_app_data = env::var_os("LOCALAPPDATA");
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    default_install_dir_with(cfg!(windows), local_app_data.as_deref(), home.as_deref())
}

pub fn default_install_dir_with(
    windows: bool,
    local_app_data: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, InstallError> {
    if windows {
        let base = local_app_data
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                home.filter(|value| !value.is_empty())
                    .map(|value| PathBuf::from(value).join("AppData").join("Local"))
            })
            .ok_or_else(|| {
                InstallError::message(
                    "%LOCALAPPDATA% is not set; pass --dir <PATH> to choose an install directory",
                )
            })?;
        Ok(base.join("termibble").join("bin"))
    } else {
        let home = home
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                InstallError::message(
                    "$HOME is not set; pass --dir <PATH> to choose an install directory",
                )
            })?;
        Ok(home.join(".local").join("bin"))
    }
}

pub fn resolve_install_dir(dir: Option<&Path>) -> Result<PathBuf, InstallError> {
    match dir {
        Some(dir) => {
            if dir.as_os_str().is_empty() {
                return Err(InstallError::message("install directory cannot be empty"));
            }
            if dir.is_absolute() {
                Ok(dir.to_path_buf())
            } else {
                let current = env::current_dir().map_err(|error| {
                    InstallError::io("failed to resolve current directory", error)
                })?;
                Ok(current.join(dir))
            }
        }
        None => default_install_dir(),
    }
}

pub fn install(options: &InstallOptions) -> Result<InstallReport, InstallError> {
    let current = env::current_exe()
        .map_err(|error| InstallError::io("failed to locate the running executable", error))?;
    let install_dir = resolve_install_dir(options.dir.as_deref())?;
    fs::create_dir_all(&install_dir).map_err(|error| {
        InstallError::io(
            format!(
                "failed to create install directory {}",
                install_dir.display()
            ),
            error,
        )
    })?;
    let installed_path = install_dir.join(binary_name());
    let (copied, leftover_old) = place_binary(&current, &installed_path, options.force)?;
    let path_update = if options.no_path {
        PathUpdate::Skipped
    } else {
        register_path(&install_dir)?
    };
    let shadowing = find_shadowing_binaries(
        &install_dir,
        env::var_os("PATH").as_deref(),
        env::var("PATHEXT").ok().as_deref(),
        cfg!(windows),
    );
    Ok(InstallReport {
        installed_path,
        copied,
        path_update,
        shadowing,
        leftover_old,
    })
}

pub fn uninstall(options: &UninstallOptions) -> Result<UninstallReport, InstallError> {
    let install_dir = resolve_install_dir(options.dir.as_deref())?;
    let binary_path = install_dir.join(binary_name());
    let old_path = path_with_suffix(&binary_path, ".old");
    let mut report = UninstallReport {
        binary_path: binary_path.clone(),
        binary_removed: false,
        renamed_to_old: None,
        cleanup_command: None,
        old_removed: false,
        old_leftover: None,
        path_updated: false,
        path_kept: options.keep_path,
        path_targets: Vec::new(),
    };

    match fs::remove_file(&binary_path) {
        Ok(()) => report.binary_removed = true,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) if cfg!(windows) && is_windows_lock_error(&error) => {
            let _ = remove_file_best_effort(&old_path, true);
            match fs::rename(&binary_path, &old_path) {
                Ok(()) => {
                    report.renamed_to_old = Some(old_path.clone());
                    report.cleanup_command = Some(removal_command(&old_path, true));
                }
                Err(_) => {
                    report.cleanup_command = Some(removal_command(&binary_path, true));
                }
            }
        }
        Err(error) => {
            return Err(InstallError::io(
                format!("failed to remove {}", binary_path.display()),
                error,
            ));
        }
    }

    if report.renamed_to_old.is_some() {
        report.old_leftover = Some(old_path);
    } else if old_path.exists() {
        match fs::remove_file(&old_path) {
            Ok(()) => report.old_removed = true,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) if cfg!(windows) && is_windows_lock_error(&error) => {
                report.cleanup_command = Some(removal_command(&old_path, true));
                report.old_leftover = Some(old_path);
            }
            Err(error) => {
                return Err(InstallError::io(
                    format!("failed to remove leftover backup {}", old_path.display()),
                    error,
                ));
            }
        }
    }

    if !options.keep_path {
        let path_result = unregister_path(&install_dir)?;
        report.path_updated = path_result.changed;
        report.path_targets = path_result.targets;
    }
    Ok(report)
}

fn place_binary(
    current: &Path,
    destination: &Path,
    force: bool,
) -> Result<(bool, Option<PathBuf>), InstallError> {
    if same_file_path(current, destination) {
        return Ok((false, None));
    }
    let parent = destination.parent().ok_or_else(|| {
        InstallError::message(format!(
            "invalid install destination {}",
            destination.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        InstallError::io(
            format!("failed to create install directory {}", parent.display()),
            error,
        )
    })?;
    let temp = temp_sibling_path(destination);
    let _ = fs::remove_file(&temp);
    let result = (|| -> Result<(bool, Option<PathBuf>), InstallError> {
        fs::copy(current, &temp).map_err(|error| {
            InstallError::io(
                format!(
                    "failed to copy running executable {} to {}",
                    current.display(),
                    temp.display()
                ),
                error,
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o755)).map_err(|error| {
                InstallError::io(
                    format!("failed to set executable permissions on {}", temp.display()),
                    error,
                )
            })?;
        }
        clear_readonly(&temp)?;
        let leftover_old = replace_binary(destination, &temp, force)?;
        Ok((true, leftover_old))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(windows)]
fn replace_binary(
    destination: &Path,
    temp: &Path,
    force: bool,
) -> Result<Option<PathBuf>, InstallError> {
    let old = path_with_suffix(destination, ".old");
    if old.exists() {
        if force {
            let _ = clear_readonly(&old);
        }
        fs::remove_file(&old).map_err(|error| {
            InstallError::io(
                format!(
                    "failed to clean up leftover backup {} (close any running termibble process and retry)",
                    old.display()
                ),
                error,
            )
        })?;
    }
    let had_destination = destination.exists();
    if had_destination {
        if force {
            let _ = clear_readonly(destination);
        }
        fs::rename(destination, &old).map_err(|error| {
            InstallError::io(
                format!(
                    "failed to move existing binary {} to {}",
                    destination.display(),
                    old.display()
                ),
                error,
            )
        })?;
    }
    if let Err(error) = fs::rename(temp, destination) {
        if had_destination && !destination.exists() && old.exists() {
            let _ = fs::rename(&old, destination);
        }
        return Err(InstallError::io(
            format!("failed to move new binary into {}", destination.display()),
            error,
        ));
    }
    let leftover = if old.exists() && fs::remove_file(&old).is_err() {
        Some(old)
    } else {
        None
    };
    Ok(leftover)
}

#[cfg(not(windows))]
fn replace_binary(
    destination: &Path,
    temp: &Path,
    force: bool,
) -> Result<Option<PathBuf>, InstallError> {
    if force && destination.exists() {
        let _ = clear_readonly(destination);
    }
    fs::rename(temp, destination).map_err(|error| {
        InstallError::io(
            format!("failed to install binary at {}", destination.display()),
            error,
        )
    })?;
    Ok(None)
}

fn clear_readonly(path: &Path) -> Result<(), InstallError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(InstallError::io(
                format!("failed to inspect {}", path.display()),
                error,
            ));
        }
    };
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions).map_err(|error| {
            InstallError::io(
                format!("failed to clear read-only flag on {}", path.display()),
                error,
            )
        })?;
    }
    Ok(())
}

fn remove_file_best_effort(path: &Path, clear_flag: bool) -> bool {
    if clear_flag {
        let _ = clear_readonly(path);
    }
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn temp_sibling_path(destination: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(".");
    name.push(
        destination
            .file_name()
            .unwrap_or_else(|| OsStr::new(binary_name())),
    );
    name.push(format!(".tmp-{}-{counter}", std::process::id()));
    destination.with_file_name(name)
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(
        path.file_name()
            .unwrap_or_else(|| OsStr::new(binary_name())),
    );
    name.push(suffix);
    path.with_file_name(name)
}

fn same_file_path(first: &Path, second: &Path) -> bool {
    let first = fs::canonicalize(first).unwrap_or_else(|_| first.to_path_buf());
    let second = fs::canonicalize(second).unwrap_or_else(|_| second.to_path_buf());
    if cfg!(windows) {
        first
            .to_string_lossy()
            .eq_ignore_ascii_case(&second.to_string_lossy())
    } else {
        first == second
    }
}

fn is_windows_lock_error(error: &io::Error) -> bool {
    error.kind() == ErrorKind::PermissionDenied || matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

struct PathRegistration {
    changed: bool,
    targets: Vec<PathBuf>,
}

#[cfg(windows)]
fn register_path(install_dir: &Path) -> Result<PathUpdate, InstallError> {
    let existing = read_windows_user_path()?;
    let (updated, changed) = windows_path_add(&existing, &install_dir.to_string_lossy());
    if changed {
        write_windows_user_path(&updated)?;
        Ok(PathUpdate::Updated { target: None })
    } else {
        Ok(PathUpdate::AlreadyConfigured { target: None })
    }
}

#[cfg(not(windows))]
fn register_path(install_dir: &Path) -> Result<PathUpdate, InstallError> {
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            InstallError::message("$HOME is not set; pass --no-path to skip PATH setup")
        })?;
    let shell = env::var("SHELL").ok();
    let rc_file = unix_rc_path(&home, shell.as_deref());
    if let Some(parent) = rc_file.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            InstallError::io(
                format!(
                    "failed to create shell config directory {}",
                    parent.display()
                ),
                error,
            )
        })?;
    }
    let existing = match fs::read_to_string(&rc_file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(InstallError::io(
                format!("failed to read shell config {}", rc_file.display()),
                error,
            ));
        }
    };
    let block = unix_managed_block(install_dir, is_fish_rc_file(&rc_file));
    let updated = upsert_managed_block(&existing, &block);
    if updated == existing && rc_file.exists() {
        Ok(PathUpdate::AlreadyConfigured {
            target: Some(rc_file),
        })
    } else {
        fs::write(&rc_file, updated).map_err(|error| {
            InstallError::io(
                format!("failed to update shell config {}", rc_file.display()),
                error,
            )
        })?;
        Ok(PathUpdate::Updated {
            target: Some(rc_file),
        })
    }
}

#[cfg(windows)]
fn unregister_path(install_dir: &Path) -> Result<PathRegistration, InstallError> {
    let existing = read_windows_user_path()?;
    let (updated, changed) = windows_path_remove(&existing, &install_dir.to_string_lossy());
    if changed {
        write_windows_user_path(&updated)?;
    }
    Ok(PathRegistration {
        changed,
        targets: Vec::new(),
    })
}

#[cfg(not(windows))]
fn unregister_path(_install_dir: &Path) -> Result<PathRegistration, InstallError> {
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| InstallError::message("$HOME is not set; PATH removal skipped"))?;
    let mut targets = Vec::new();
    for rc_file in unix_rc_candidates(&home) {
        if !rc_file.is_file() {
            continue;
        }
        let existing = match fs::read_to_string(&rc_file) {
            Ok(contents) => contents,
            Err(_) => continue,
        };
        let updated = remove_managed_block(&existing);
        if updated != existing {
            fs::write(&rc_file, updated).map_err(|error| {
                InstallError::io(
                    format!("failed to update shell config {}", rc_file.display()),
                    error,
                )
            })?;
            targets.push(rc_file);
        }
    }
    Ok(PathRegistration {
        changed: !targets.is_empty(),
        targets,
    })
}

fn describe_path_target(target: Option<&Path>) -> String {
    if cfg!(windows) {
        "User PATH in HKCU\\Environment\\Path".to_owned()
    } else {
        target
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "shell profile".to_owned())
    }
}

fn refresh_path_command(install_dir: &Path, target: Option<&Path>) -> String {
    if cfg!(windows) {
        "$env:Path = [Environment]::GetEnvironmentVariable('Path','Machine') + ';' + [Environment]::GetEnvironmentVariable('Path','User')".to_owned()
    } else if target.is_some_and(is_fish_rc_file) {
        format!(
            "set -gx PATH {} $PATH",
            fish_single_quote(&install_dir.to_string_lossy())
        )
    } else {
        format!(
            "export PATH={}:\"$PATH\"",
            posix_single_quote(&install_dir.to_string_lossy())
        )
    }
}

pub fn removal_command(path: &Path, windows: bool) -> String {
    let text = path.to_string_lossy();
    if windows {
        format!("Remove-Item -LiteralPath '{}'", text.replace('\'', "''"))
    } else {
        format!("rm -- {}", posix_single_quote(&text))
    }
}

fn posix_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn fish_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

pub fn unix_rc_path(home: &Path, shell: Option<&str>) -> PathBuf {
    let shell_name = shell
        .and_then(|value| value.rsplit(['/', '\\']).next())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if shell_name.contains("zsh") {
        home.join(".zshrc")
    } else if shell_name.contains("bash") {
        home.join(".bashrc")
    } else if shell_name.contains("fish") {
        home.join(".config").join("fish").join("config.fish")
    } else {
        home.join(".profile")
    }
}

pub fn unix_rc_candidates(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".zshrc"),
        home.join(".bashrc"),
        home.join(".config").join("fish").join("config.fish"),
        home.join(".profile"),
    ]
}

fn is_fish_rc_file(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name == "config.fish")
}

pub fn unix_managed_block(install_dir: &Path, fish: bool) -> String {
    let dir = install_dir.to_string_lossy();
    let line = if fish {
        format!("set -gx PATH {} $PATH", fish_single_quote(&dir))
    } else {
        format!("export PATH={}:\"$PATH\"", posix_single_quote(&dir))
    };
    format!("{MANAGED_BLOCK_START}\n{line}\n{MANAGED_BLOCK_END}\n")
}

fn strip_managed_blocks(existing: &str) -> (String, bool) {
    let mut output = String::with_capacity(existing.len());
    let mut in_block = false;
    let mut removed = false;
    for line in existing.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        if text.trim() == MANAGED_BLOCK_START {
            in_block = true;
            removed = true;
            continue;
        }
        if in_block {
            if text.trim() == MANAGED_BLOCK_END {
                in_block = false;
            }
            continue;
        }
        output.push_str(line);
    }
    (output, removed)
}

pub fn upsert_managed_block(existing: &str, block: &str) -> String {
    let (mut base, _) = strip_managed_blocks(existing);
    let mut normalized_block = block.to_owned();
    if !normalized_block.ends_with('\n') {
        normalized_block.push('\n');
    }
    if base.is_empty() {
        return normalized_block;
    }
    if !base.ends_with('\n') {
        base.push('\n');
    }
    base.push_str(&normalized_block);
    base
}

pub fn remove_managed_block(existing: &str) -> String {
    strip_managed_blocks(existing).0
}

pub fn windows_path_add(existing: &str, directory: &str) -> (String, bool) {
    let target = normalize_windows_path(directory);
    let mut entries = Vec::new();
    let mut seen = false;
    for raw in existing.split(';') {
        if raw.trim().is_empty() {
            continue;
        }
        let normalized_raw = normalize_windows_path(raw);
        if normalized_raw.eq_ignore_ascii_case(&target) {
            if !seen {
                entries.push(normalized_raw);
                seen = true;
            }
            continue;
        }
        entries.push(raw.to_owned());
    }
    if !seen {
        entries.push(target);
    }
    let updated = entries.join(";");
    let changed = updated != existing;
    (updated, changed)
}

pub fn windows_path_remove(existing: &str, directory: &str) -> (String, bool) {
    let target = normalize_windows_path(directory);
    let mut removed = false;
    let mut entries = Vec::new();
    for raw in existing.split(';') {
        if raw.trim().is_empty() {
            continue;
        }
        if normalize_windows_path(raw).eq_ignore_ascii_case(&target) {
            removed = true;
            continue;
        }
        entries.push(raw.to_owned());
    }
    if !removed {
        return (existing.to_owned(), false);
    }
    (entries.join(";"), true)
}

fn normalize_windows_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim();
    let replaced = trimmed.replace('/', "\\");
    let mut normalized = replaced.trim_end_matches('\\').to_owned();
    // Preserve drive roots like `C:\` rather than collapsing them to `C:`.
    if normalized.len() == 2
        && normalized.as_bytes()[1] == b':'
        && normalized.as_bytes()[0].is_ascii_alphabetic()
    {
        normalized.push('\\');
    }
    if normalized.is_empty() {
        trimmed.to_owned()
    } else {
        normalized
    }
}

pub fn find_shadowing_binaries(
    install_dir: &Path,
    path_env: Option<&OsStr>,
    pathext: Option<&str>,
    windows: bool,
) -> Vec<PathBuf> {
    let Some(path_env) = path_env else {
        return Vec::new();
    };
    let install_normalized = normalize_path_for_compare(&install_dir.to_string_lossy(), windows);
    let mut result: Vec<PathBuf> = Vec::new();
    for entry in split_path_entries(path_env, windows) {
        let entry_text = entry.to_string_lossy();
        let trimmed = entry_text.trim().trim_matches('"');
        if trimmed.is_empty() {
            continue;
        }
        let normalized = normalize_path_for_compare(trimmed, windows);
        if paths_equal(&normalized, &install_normalized, windows) {
            break;
        }
        let directory = PathBuf::from(trimmed);
        for candidate in binary_candidates_in_dir(&directory, pathext, windows) {
            if !result.iter().any(|existing| {
                paths_equal(
                    &normalize_path_for_compare(&existing.to_string_lossy(), windows),
                    &normalize_path_for_compare(&candidate.to_string_lossy(), windows),
                    windows,
                )
            }) {
                result.push(candidate);
            }
        }
    }
    result
}

pub fn find_termibble_on_path(
    path_env: Option<&OsStr>,
    pathext: Option<&str>,
    windows: bool,
) -> Vec<PathBuf> {
    let Some(path_env) = path_env else {
        return Vec::new();
    };
    let mut result: Vec<PathBuf> = Vec::new();
    for entry in split_path_entries(path_env, windows) {
        let entry_text = entry.to_string_lossy();
        let trimmed = entry_text.trim().trim_matches('"');
        if trimmed.is_empty() {
            continue;
        }
        for candidate in binary_candidates_in_dir(Path::new(trimmed), pathext, windows) {
            if !result.iter().any(|existing| {
                paths_equal(
                    &normalize_path_for_compare(&existing.to_string_lossy(), windows),
                    &normalize_path_for_compare(&candidate.to_string_lossy(), windows),
                    windows,
                )
            }) {
                result.push(candidate);
            }
        }
    }
    result
}

fn split_path_entries(path_env: &OsStr, windows: bool) -> Vec<PathBuf> {
    if windows == cfg!(windows) {
        env::split_paths(path_env).collect()
    } else {
        let separator = if windows { ';' } else { ':' };
        path_env
            .to_string_lossy()
            .split(separator)
            .map(PathBuf::from)
            .collect()
    }
}

fn binary_candidates_in_dir(
    directory: &Path,
    pathext: Option<&str>,
    windows: bool,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if windows {
        let mut names = vec!["termibble.exe".to_owned()];
        for extension in pathext.unwrap_or(DEFAULT_WINDOWS_PATHEXT).split(';') {
            let extension = extension.trim().trim_start_matches('.');
            if extension.is_empty() {
                continue;
            }
            let candidate = format!("termibble.{extension}");
            if !names
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&candidate))
            {
                names.push(candidate);
            }
        }
        for name in names {
            let path = directory.join(name);
            if path.is_file() {
                candidates.push(path);
            }
        }
    } else {
        let path = directory.join("termibble");
        if path.is_file() && is_executable(&path) {
            candidates.push(path);
        }
    }
    candidates
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

fn normalize_path_for_compare(raw: &str, windows: bool) -> String {
    let trimmed = raw.trim().trim_matches('"').trim();
    if windows {
        normalize_windows_path(trimmed)
    } else {
        let normalized = trimmed.trim_end_matches('/');
        if normalized.is_empty() {
            trimmed.to_owned()
        } else {
            normalized.to_owned()
        }
    }
}

fn paths_equal(first: &str, second: &str, windows: bool) -> bool {
    if windows {
        first.eq_ignore_ascii_case(second)
    } else {
        first == second
    }
}

#[cfg(windows)]
fn read_windows_user_path() -> Result<String, InstallError> {
    let script = "$p=[Environment]::GetEnvironmentVariable('Path','User'); if ($null -eq $p) { $p='' }; [Console]::Out.Write([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($p)))";
    let output = run_powershell(script, &[])?;
    let encoded = String::from_utf8_lossy(&output.stdout);
    let bytes = decode_base64(&encoded)?;
    String::from_utf8(bytes).map_err(|_| InstallError::message("User PATH is not valid UTF-8"))
}

#[cfg(windows)]
fn write_windows_user_path(value: &str) -> Result<(), InstallError> {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = env::temp_dir().join(format!(
        "termibble-path-{}-{counter}.tmp",
        std::process::id()
    ));
    fs::write(&temp, value.as_bytes())
        .map_err(|error| InstallError::io("failed to stage User PATH update", error))?;
    let script = "$p=[IO.File]::ReadAllText($env:TERMIBBLE_PATH_FILE,[Text.Encoding]::UTF8); [Environment]::SetEnvironmentVariable('Path',$p,'User')";
    let result = run_powershell(script, &[("TERMIBBLE_PATH_FILE", temp.as_os_str())]);
    let _ = fs::remove_file(&temp);
    result.map(|_| ())
}

#[cfg(windows)]
fn run_powershell(
    script: &str,
    envs: &[(&str, &OsStr)],
) -> Result<std::process::Output, InstallError> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ]);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.creation_flags(CREATE_NO_WINDOW);
    let output = command.output().map_err(|error| {
        InstallError::io("failed to run PowerShell for User PATH update", error)
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(InstallError::message(format!(
            "PowerShell User PATH update failed ({}): {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(output)
}

#[cfg(windows)]
fn decode_base64(input: &str) -> Result<Vec<u8>, InstallError> {
    let mut output = Vec::new();
    let mut accumulator = 0_u32;
    let mut bits = 0_u32;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => {
                return Err(InstallError::message(
                    "PowerShell returned an invalid base64 User PATH",
                ));
            }
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push(((accumulator >> bits) & 0xFF) as u8);
            if bits == 0 {
                accumulator = 0;
            } else {
                accumulator &= (1_u32 << bits) - 1;
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = env::temp_dir().join(format!(
            "termibble-install-unit-{label}-{}-{counter}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn windows_path_add_is_idempotent_case_insensitive_and_normalizes_trailing_slashes() {
        let (added, changed) = windows_path_add(
            r"C:\Windows\System32;",
            r"C:\Users\Me\AppData\Local\termibble\bin\",
        );
        assert!(changed);
        assert_eq!(
            added,
            r"C:\Windows\System32;C:\Users\Me\AppData\Local\termibble\bin"
        );

        let (readded, changed) =
            windows_path_add(&added, r"c:\users\me\appdata\local\termibble\bin\\");
        assert!(!changed);
        assert_eq!(readded, added);

        let (deduped, changed) = windows_path_add(
            r"C:\Tools;c:\users\ME\appdata\local\termibble\bin\;C:\Other",
            r"C:\Users\Me\AppData\Local\termibble\bin",
        );
        assert!(changed);
        assert_eq!(
            deduped,
            r"C:\Tools;c:\users\ME\appdata\local\termibble\bin;C:\Other"
        );

        let (removed, changed) =
            windows_path_remove(&deduped, r"c:\users\me\appdata\local\termibble\bin\");
        assert!(changed);
        assert_eq!(removed, r"C:\Tools;C:\Other");

        let (unchanged, changed) =
            windows_path_remove(&removed, r"C:\Users\Me\AppData\Local\termibble\bin");
        assert!(!changed);
        assert_eq!(unchanged, removed);
    }

    #[test]
    fn unix_managed_block_is_delimited_idempotent_and_removable() {
        let home = Path::new("/home/me");
        assert_eq!(unix_rc_path(home, Some("/bin/zsh")), home.join(".zshrc"));
        assert_eq!(unix_rc_path(home, Some("/bin/bash")), home.join(".bashrc"));
        assert_eq!(
            unix_rc_path(home, Some("/usr/bin/fish")),
            home.join(".config").join("fish").join("config.fish")
        );
        assert_eq!(unix_rc_path(home, Some("/bin/sh")), home.join(".profile"));
        assert_eq!(unix_rc_path(home, None), home.join(".profile"));

        let install_dir = home.join(".local").join("bin");
        let block = unix_managed_block(&install_dir, false);
        assert!(block.contains(MANAGED_BLOCK_START));
        assert!(block.contains(MANAGED_BLOCK_END));

        let original = "export EDITOR=vim\n# keep me\nalias ll='ls -l'\n";
        let installed = upsert_managed_block(original, &block);
        assert_eq!(installed.matches(MANAGED_BLOCK_START).count(), 1);
        assert!(installed.starts_with(original));
        assert_eq!(upsert_managed_block(&installed, &block), installed);

        let replaced = upsert_managed_block(
            &installed,
            &unix_managed_block(Path::new("/opt/termibble"), false),
        );
        assert_eq!(replaced.matches(MANAGED_BLOCK_START).count(), 1);
        assert!(replaced.contains("/opt/termibble"));
        assert!(!replaced.contains("/home/me/.local/bin"));

        let removed = remove_managed_block(&replaced);
        assert_eq!(removed, original);
        assert!(!removed.contains(MANAGED_BLOCK_START));

        let no_newline = "export FOO=bar";
        let installed_no_newline = upsert_managed_block(no_newline, &block);
        assert_eq!(
            upsert_managed_block(&installed_no_newline, &block),
            installed_no_newline
        );
        assert!(
            remove_managed_block(&installed_no_newline)
                .lines()
                .any(|line| line == no_newline)
        );

        let fish_block = unix_managed_block(&install_dir, true);
        assert!(fish_block.contains("set -gx PATH"));
        assert_eq!(remove_managed_block(&fish_block), "");
    }

    #[test]
    fn shadowed_binary_detection_uses_path_order_and_temp_directories() {
        let root = temp_dir("shadow");
        let earlier = root.join("earlier");
        let install_dir = root.join("install");
        let later = root.join("later");
        fs::create_dir_all(&earlier).expect("earlier dir");
        fs::create_dir_all(&install_dir).expect("install dir");
        fs::create_dir_all(&later).expect("later dir");
        fs::write(earlier.join("termibble.exe"), b"old").expect("earlier exe");
        fs::write(install_dir.join("termibble.exe"), b"new").expect("install exe");
        fs::write(later.join("termibble.exe"), b"later").expect("later exe");

        let path = format!(
            "{};{};{}",
            earlier.display(),
            install_dir.display(),
            later.display()
        );
        let path_os = OsString::from(path);
        let shadowing = find_shadowing_binaries(
            &install_dir,
            Some(path_os.as_os_str()),
            Some(".EXE;.CMD"),
            true,
        );
        assert_eq!(shadowing, vec![earlier.join("termibble.exe")]);

        let path_without_install = format!("{};{}", earlier.display(), later.display());
        let path_os = OsString::from(path_without_install);
        let shadowing = find_shadowing_binaries(
            &install_dir,
            Some(path_os.as_os_str()),
            Some(".EXE;.CMD"),
            true,
        );
        assert_eq!(
            shadowing,
            vec![earlier.join("termibble.exe"), later.join("termibble.exe")]
        );

        #[cfg(unix)]
        {
            let unix_earlier = root.join("unix-earlier");
            let unix_install = root.join("unix-install");
            fs::create_dir_all(&unix_earlier).expect("unix earlier dir");
            fs::create_dir_all(&unix_install).expect("unix install dir");
            let unix_binary = unix_earlier.join("termibble");
            fs::write(&unix_binary, b"old").expect("unix binary");
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&unix_binary, fs::Permissions::from_mode(0o755))
                .expect("chmod unix binary");
            let path_os = OsString::from(format!(
                "{}:{}",
                unix_earlier.display(),
                unix_install.display()
            ));
            let shadowing =
                find_shadowing_binaries(&unix_install, Some(path_os.as_os_str()), None, false);
            assert_eq!(shadowing, vec![unix_binary]);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn default_install_dirs_are_user_local_and_cross_platform() {
        let windows =
            default_install_dir_with(true, Some(OsStr::new(r"C:\Users\Me\AppData\Local")), None)
                .expect("windows default");
        assert_eq!(
            windows,
            Path::new(r"C:\Users\Me\AppData\Local")
                .join("termibble")
                .join("bin")
        );
        let unix =
            default_install_dir_with(false, None, Some(OsStr::new("/home/me"))).expect("unix");
        assert_eq!(unix, Path::new("/home/me").join(".local").join("bin"));
        assert!(default_install_dir_with(false, None, None).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn decode_base64_handles_powershell_user_path_output() {
        assert_eq!(
            decode_base64("SEVMTE8=").expect("decode hello"),
            b"HELLO".to_vec()
        );
        assert_eq!(decode_base64("").expect("decode empty"), Vec::<u8>::new());
        assert!(decode_base64("not base64!").is_err());
    }
}
