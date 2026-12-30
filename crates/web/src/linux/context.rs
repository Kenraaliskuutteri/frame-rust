//! The `WebKitWebContext` of one wallpaper folder: its own storage, sandboxed web processes.
//!
//! Web wallpapers are untrusted content, so each folder gets a separate data and cache directory
//! and WebKit's process sandbox is enabled before the first web process exists. Where the
//! sandbox cannot start, no wallpaper is loaded unless the user opts out explicitly.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::glib::object::ObjectExt;
use webkit2gtk::{
    CacheModel, DownloadExt, WebContext, WebContextExt, WebView, WebViewExt, WebsiteDataManager,
};

use crate::error::{Result, WebError};

/// Returns `base/frame-rust/webview-wallpaper/<id>`, falling back to the temporary directory.
fn storage_dir(base: Option<PathBuf>, id: &str) -> PathBuf {
    base.unwrap_or_else(std::env::temp_dir)
        .join("frame-rust")
        .join("webview-wallpaper")
        .join(id)
}

/// Returns the data directory of wallpaper `id`, creating it.
pub(super) fn data_dir(id: &str) -> PathBuf {
    let dir = storage_dir(frame_scene::linux_paths::data_home(), id);
    private_dir(&dir);
    dir
}

/// Setting this to `1` lets web wallpapers run without the sandbox where it cannot start.
const OPT_OUT_VARIABLE: &str = "FRAME_ALLOW_UNSANDBOXED_WEB";

/// Longest the probe may take; it normally needs a few milliseconds.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether `bwrap` can create the namespaces WebKit's sandbox needs: the same binary and kinds of
/// namespace, so Ubuntu's AppArmor profile for `/usr/bin/bwrap` applies to both.
fn probe(bwrap: &Path, timeout: Duration) -> bool {
    run_probe(
        Command::new(bwrap)
            .args(["--unshare-user", "--unshare-pid", "--unshare-net"])
            .args(["--ro-bind", "/", "/", "true"]),
        timeout,
    )
}

// WebKitGTK inside Flatpak uses the portal to start a nested sandbox. Check the
// optional path exposure support that WebKit probes before launching a process.
fn probe_flatpak() -> bool {
    run_probe(
        Command::new("/usr/bin/flatpak-spawn").args([
            "--watch-bus",
            "--sandbox",
            "--no-network",
            "--sandbox-expose-path-ro-try=/this_path_doesnt_exist",
            "/usr/bin/true",
        ]),
        PROBE_TIMEOUT,
    )
}

fn run_probe(command: &mut Command, timeout: Duration) -> bool {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(2));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Decides whether to enable the sandbox, or to refuse to run at all.
fn sandbox_policy(works: bool, opted_out: bool) -> Result<bool> {
    match (works, opted_out) {
        (true, _) => Ok(true),
        (false, true) => Ok(false),
        (false, false) => Err(WebError::WebView(format!(
            "web wallpapers need the WebKit sandbox: install bubblewrap and xdg-dbus-proxy and \
             allow unprivileged user namespaces (or set {OPT_OUT_VARIABLE}=1 to run them \
             unsandboxed)"
        ))),
    }
}

/// Whether `path` resolves to an executable regular file (following symlinks).
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

/// Finds a sandbox helper at `primary_dir/<name>` first, falling back to absolute directories in
/// `path_env`.
fn find_tool_in(name: &str, primary_dir: &Path, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let primary = primary_dir.join(name);
    if is_executable_file(&primary) {
        return Some(primary);
    }
    let path = path_env?;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

/// Finds a sandbox helper at `/usr/bin/<name>` first (preserving Ubuntu's AppArmor profile for
/// `/usr/bin/bwrap`), falling back to `PATH` for NixOS and other non-FHS distributions.
fn find_tool(name: &str) -> Option<PathBuf> {
    find_tool_in(
        name,
        Path::new("/usr/bin"),
        std::env::var_os("PATH").as_deref(),
    )
}

/// Returns whether to sandbox web processes, probing once per process.
fn sandbox_enabled() -> Result<bool> {
    static WORKS: OnceLock<bool> = OnceLock::new();
    let flatpak = Path::new("/.flatpak-info").is_file();
    let works = *WORKS.get_or_init(|| {
        // WebKit's own kill switch would silently override `set_sandbox_enabled`.
        if std::env::var_os("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS").is_some() {
            return false;
        }
        if flatpak {
            return probe_flatpak();
        }
        find_tool("xdg-dbus-proxy").is_some()
            && find_tool("bwrap").is_some_and(|bwrap| probe(&bwrap, PROBE_TIMEOUT))
    });
    let opted_out = std::env::var_os(OPT_OUT_VARIABLE).is_some_and(|v| v == "1");
    if flatpak && !works && !opted_out {
        return Err(WebError::WebView(
            "web wallpapers need the WebKit sandbox. Check that the Flatpak portal can launch flatpak-spawn --sandbox".into(),
        ));
    }
    let enabled = sandbox_policy(works, opted_out)?;
    static WARNED: Once = Once::new();
    if !enabled {
        WARNED.call_once(|| {
            let message = format!("{OPT_OUT_VARIABLE}=1: web wallpapers run WITHOUT the sandbox");
            tracing::warn!("{message}");
            // `frame-tools` installs no log subscriber.
            eprintln!("Warning: {message}");
        });
    }
    Ok(enabled)
}

/// Creates `dir` (and parents) readable by this user only.
pub(super) fn private_dir(dir: &Path) {
    if let Err(err) = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        tracing::warn!(error = %err, dir = %dir.display(), "cannot create a web storage directory");
    }
}

fn new_context(id: &str) -> Result<WebContext> {
    let sandbox = sandbox_enabled()?;
    let data = data_dir(id);
    let cache = storage_dir(frame_scene::linux_paths::cache_home(), id);
    private_dir(&cache);
    let manager = WebsiteDataManager::builder()
        .base_data_directory(data.to_string_lossy().as_ref())
        .base_cache_directory(cache.to_string_lossy().as_ref())
        .build();
    let context = WebContext::builder().website_data_manager(&manager).build();
    // Must precede the first web process.
    if sandbox {
        context.set_sandbox_enabled(true);
    }
    // Assets are local; a browser cache would only duplicate them.
    context.set_cache_model(CacheModel::DocumentViewer);
    context.connect_download_started(|_, download| download.cancel());
    Ok(context)
}

/// Returns a never-loaded web view carrying the context of wallpaper `id`.
///
/// `wry` can only be handed a custom context through a related view. Views of the same folder
/// share one context, and so one storage.
///
/// # Errors
///
/// Fails when the sandbox cannot start and `FRAME_ALLOW_UNSANDBOXED_WEB` is not `1`.
pub(crate) fn seed_view(id: &str) -> Result<WebView> {
    thread_local! {
        static SEEDS: RefCell<HashMap<String, glib::WeakRef<WebView>>> = RefCell::default();
    }
    SEEDS.with_borrow_mut(|seeds| {
        if let Some(seed) = seeds.get(id).and_then(glib::WeakRef::upgrade) {
            return Ok(seed);
        }
        let seed = WebView::builder().web_context(&new_context(id)?).build();
        debug_assert!(seed.context().is_some());
        seeds.insert(id.to_string(), seed.downgrade());
        Ok(seed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_sandbox_is_fatal_unless_the_user_opts_out() {
        assert!(sandbox_policy(true, false).is_ok_and(|on| on));
        assert!(sandbox_policy(true, true).is_ok_and(|on| on));
        assert!(sandbox_policy(false, true).is_ok_and(|on| !on));
        let message = sandbox_policy(false, false)
            .expect_err("closed")
            .to_string();
        assert!(message.contains("need the WebKit sandbox"));
        assert!(!message.contains('\n'), "must stay one line: {message}");
    }

    #[test]
    fn the_probe_reports_failure_and_never_hangs() {
        let timeout = Duration::from_millis(200);
        assert!(!probe(Path::new("/nonexistent/bwrap"), timeout));
        let dir = std::env::temp_dir().join(format!("frame_web_probe_{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let write_script = |name: &str, body: &str| {
            let path = dir.join(name);
            fs::write(&path, body).expect("script");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod");
            path
        };
        let ok = write_script("ok", "#!/bin/sh\nexit 0\n");
        let fail = write_script("fail", "#!/bin/sh\nexit 1\n");
        let hang = write_script("hang", "#!/bin/sh\nexec sleep 30\n");
        assert!(probe(&ok, PROBE_TIMEOUT));
        assert!(!probe(&fail, timeout));
        let start = Instant::now();
        assert!(!probe(&hang, timeout));
        assert!(start.elapsed() < Duration::from_secs(2));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_tool_prefers_primary_dir_and_falls_back_to_absolute_path_entries() {
        let root = std::env::temp_dir().join(format!("frame_web_find_tool_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let primary = root.join("primary");
        let bad_dir = root.join("bad");
        let store = root.join("store");
        let bin = root.join("bin");
        for dir in [&primary, &bad_dir, &store, &bin] {
            fs::create_dir_all(dir).expect("dir");
        }

        // Non-executable file and directory in earlier PATH entry must be skipped.
        let non_exec = bad_dir.join("bwrap");
        fs::write(&non_exec, "#!/bin/sh\n").expect("non_exec");
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("chmod");
        fs::create_dir(bad_dir.join("xdg-dbus-proxy")).expect("subdir");

        // Real executables in store, exposed through symlinks in `bin` (as on NixOS).
        let store_bwrap = store.join("bwrap");
        fs::write(&store_bwrap, "#!/bin/sh\n").expect("store_bwrap");
        fs::set_permissions(&store_bwrap, fs::Permissions::from_mode(0o755)).expect("chmod");
        let linked_bwrap = bin.join("bwrap");
        std::os::unix::fs::symlink(&store_bwrap, &linked_bwrap).expect("symlink");

        let path_env =
            std::env::join_paths([Path::new(""), Path::new("."), &bad_dir, &bin]).expect("join");

        // Missing from primary: resolves the executable symlink in PATH, skipping relative & non-exec entries.
        assert_eq!(
            find_tool_in("bwrap", &primary, Some(path_env.as_os_str())),
            Some(linked_bwrap)
        );
        // Only a directory exists in PATH: ignored.
        assert_eq!(
            find_tool_in("xdg-dbus-proxy", &primary, Some(path_env.as_os_str())),
            None
        );

        // Present in primary: preferred over PATH.
        let primary_bwrap = primary.join("bwrap");
        fs::write(&primary_bwrap, "#!/bin/sh\n").expect("primary_bwrap");
        fs::set_permissions(&primary_bwrap, fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(
            find_tool_in("bwrap", &primary, Some(path_env.as_os_str())),
            Some(primary_bwrap)
        );

        let _ = fs::remove_dir_all(&root);
    }
}
