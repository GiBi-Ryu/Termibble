use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use termibble::install::BINARY_NAME;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestRoot {
    path: PathBuf,
}

impl TestRoot {
    fn new(label: &str) -> Self {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "termibble-install-test-{label}-{}-{counter}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create isolated test root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn isolated_command(root: &Path, program: &Path) -> Command {
    let empty_path = root.join("empty-path");
    fs::create_dir_all(&empty_path).expect("create isolated PATH dir");
    let fake_home = root.join("fake-home");
    fs::create_dir_all(&fake_home).expect("create fake HOME");
    let fake_local_app_data = root.join("fake-localappdata");
    fs::create_dir_all(&fake_local_app_data).expect("create fake LOCALAPPDATA");

    let mut command = Command::new(program);
    command
        .env("PATH", &empty_path)
        .env("HOME", &fake_home)
        .env("USERPROFILE", &fake_home)
        .env("LOCALAPPDATA", &fake_local_app_data);
    command
}

fn run_termibble(root: &Path, args: &[&str]) -> Output {
    let mut command = isolated_command(root, Path::new(env!("CARGO_BIN_EXE_termibble")));
    command.args(args);
    command
        .stdin(Stdio::null())
        .output()
        .expect("run termibble")
}

fn installed_binary(dir: &Path) -> PathBuf {
    dir.join(BINARY_NAME)
}

fn cleanup_command_path(binary: &Path) -> PathBuf {
    PathBuf::from(format!("{}.old", binary.display()))
}

#[test]
fn install_copies_binary_into_temp_dir_and_installed_binary_runs() {
    let root = TestRoot::new("copy");
    let install_dir = root.path().join("bin");
    let install_dir_text = install_dir.to_string_lossy().into_owned();

    let output = run_termibble(
        root.path(),
        &["install", "--dir", &install_dir_text, "--no-path"],
    );
    assert!(
        output.status.success(),
        "install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Installed Termibble"));
    assert!(stdout.contains(&install_dir_text));
    assert!(stdout.contains("PATH: unchanged (--no-path)"));

    let installed = installed_binary(&install_dir);
    assert!(installed.is_file(), "installed binary missing");
    let version = Command::new(&installed)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("run installed binary");
    assert!(
        version.status.success(),
        "installed binary --version failed: stdout={} stderr={}",
        String::from_utf8_lossy(&version.stdout),
        String::from_utf8_lossy(&version.stderr)
    );
    assert!(String::from_utf8_lossy(&version.stdout).contains("termibble"));
}

#[test]
fn install_replaces_existing_binary_cleanly_on_rerun() {
    let root = TestRoot::new("replace");
    let install_dir = root.path().join("bin");
    let install_dir_text = install_dir.to_string_lossy().into_owned();

    let first = run_termibble(
        root.path(),
        &["install", "--dir", &install_dir_text, "--no-path"],
    );
    assert!(first.status.success(), "first install failed");
    let installed = installed_binary(&install_dir);
    fs::write(&installed, b"corrupted old binary").expect("overwrite destination with garbage");

    let second = run_termibble(
        root.path(),
        &["install", "--dir", &install_dir_text, "--no-path"],
    );
    assert!(
        second.status.success(),
        "second install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(String::from_utf8_lossy(&second.stdout).contains("Binary: copied current executable"));
    assert!(fs::read(&installed).expect("read installed").len() > b"corrupted old binary".len());
    assert!(
        !cleanup_command_path(&installed).exists(),
        "backup should be cleaned after a normal replacement"
    );
    let version = Command::new(&installed)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("run installed binary");
    assert!(version.status.success());
}

#[test]
fn install_warns_about_shadowing_binary_earlier_on_path() {
    let root = TestRoot::new("shadow-cli");
    let install_dir = root.path().join("bin");
    let install_dir_text = install_dir.to_string_lossy().into_owned();
    let shadow_dir = root.path().join("shadow");
    fs::create_dir_all(&shadow_dir).expect("create shadow dir");
    let shadow_binary = shadow_dir.join(BINARY_NAME);
    fs::write(&shadow_binary, b"old").expect("write shadow binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&shadow_binary, fs::Permissions::from_mode(0o755))
            .expect("chmod shadow binary");
    }

    let mut command = isolated_command(root.path(), Path::new(env!("CARGO_BIN_EXE_termibble")));
    command
        .args(["install", "--dir", &install_dir_text, "--no-path"])
        .env("PATH", &shadow_dir)
        .stdin(Stdio::null());
    let output = command.output().expect("run install with shadow");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[WARN]"));
    assert!(stdout.contains("Shadowing"));
    assert!(stdout.contains(&shadow_binary.to_string_lossy().to_string()));
}

#[test]
fn uninstall_removes_binary_and_preserves_path_with_keep_path() {
    let root = TestRoot::new("uninstall");
    let install_dir = root.path().join("bin");
    let install_dir_text = install_dir.to_string_lossy().into_owned();
    let install = run_termibble(
        root.path(),
        &["install", "--dir", &install_dir_text, "--no-path"],
    );
    assert!(install.status.success());
    let installed = installed_binary(&install_dir);
    assert!(installed.is_file());

    let uninstall = run_termibble(
        root.path(),
        &["uninstall", "--dir", &install_dir_text, "--keep-path"],
    );
    assert!(
        uninstall.status.success(),
        "uninstall failed: stdout={} stderr={}",
        String::from_utf8_lossy(&uninstall.stdout),
        String::from_utf8_lossy(&uninstall.stderr)
    );
    let stdout = String::from_utf8_lossy(&uninstall.stdout);
    assert!(stdout.contains("PATH: kept (--keep-path)"));
    assert!(!installed.exists(), "installed binary should be removed");
    assert!(!cleanup_command_path(&installed).exists());
}

#[test]
fn uninstall_from_itself_handles_windows_lock_without_crashing() {
    let root = TestRoot::new("self-uninstall");
    let install_dir = root.path().join("bin");
    let install_dir_text = install_dir.to_string_lossy().into_owned();
    let install = run_termibble(
        root.path(),
        &["install", "--dir", &install_dir_text, "--no-path"],
    );
    assert!(install.status.success());
    let installed = installed_binary(&install_dir);
    let old = cleanup_command_path(&installed);

    let mut command = isolated_command(root.path(), &installed);
    command
        .args(["uninstall", "--dir", &install_dir_text, "--keep-path"])
        .stdin(Stdio::null());
    let output = command.output().expect("run installed binary uninstall");
    assert!(
        output.status.success(),
        "self-uninstall failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    #[cfg(windows)]
    {
        assert!(stdout.contains("renamed running executable"), "{stdout}");
        assert!(stdout.contains("Remove-Item -LiteralPath"), "{stdout}");
        assert!(old.is_file(), "running exe should be renamed to .old");
        let _ = fs::remove_file(&old);
    }
    #[cfg(not(windows))]
    {
        assert!(!installed.exists(), "unix uninstall should unlink itself");
        let _ = old;
    }
}

#[test]
fn uninstall_removes_leftover_old_backup() {
    let root = TestRoot::new("old-backup");
    let install_dir = root.path().join("bin");
    let install_dir_text = install_dir.to_string_lossy().into_owned();
    fs::create_dir_all(&install_dir).expect("install dir");
    let old = cleanup_command_path(&installed_binary(&install_dir));
    fs::write(&old, b"stale backup").expect("write stale backup");

    let output = run_termibble(
        root.path(),
        &["uninstall", "--dir", &install_dir_text, "--keep-path"],
    );
    assert!(output.status.success());
    assert!(!old.exists(), "uninstall should clean leftover .old backup");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Removed leftover backup"),
        "unexpected output: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}
