mod ui;

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use eframe::egui;

use fixtester_desktop::{Result, invalid};

fn main() -> std::process::ExitCode {
    if let Err(error) = run() {
        eprintln!("FIXTester: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmokeMode {
    None,
    Frame,
    Resize,
}

fn arguments() -> Result<(PathBuf, SmokeMode)> {
    let mut args = std::env::args_os().skip(1);
    let mut directory = None;
    let mut smoke = SmokeMode::None;
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            directory = Some(PathBuf::from(
                args.next()
                    .ok_or_else(|| invalid("--data-dir requires a path."))?,
            ));
        } else if arg == "--smoke" {
            smoke = SmokeMode::Frame;
        } else if arg == "--smoke-resize" {
            smoke = SmokeMode::Resize;
        } else {
            return Err(invalid(
                "Usage: fixtester [--data-dir PATH] [--smoke | --smoke-resize]",
            ));
        }
    }
    if smoke != SmokeMode::None && directory.is_none() {
        return Err(invalid("--smoke requires a separate --data-dir."));
    }
    let default_directory = || {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .map(|base| base.join("fixtester"))
    };
    Ok((
        directory
            .or_else(default_directory)
            .ok_or_else(|| invalid("Set --data-dir, XDG_DATA_HOME, or HOME."))?,
        smoke,
    ))
}

fn lock_database(path: &Path) -> Result<(PathBuf, File)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let database = match std::fs::canonicalize(path) {
        Ok(database) => database,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
            std::fs::canonicalize(path)?
        }
        Err(error) => return Err(error.into()),
    };
    if std::fs::metadata(&database)?.nlink() != 1 {
        return Err(invalid("The database must not have hard links."));
    }
    let mut lock_path = database.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    lock.try_lock()
        .map_err(|error| invalid(format!("Cannot lock the database: {error}")))?;
    Ok((database, lock))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnixBackend {
    Wayland,
    X11,
}

fn is_wsl_osrelease(osrelease: &str) -> bool {
    let lower = osrelease.to_ascii_lowercase();
    lower.contains("microsoft") || lower.contains("wsl")
}

fn is_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::env::var_os("WSL_INTEROP").is_some()
        || Path::new("/mnt/wslg").is_dir()
        || std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|content| is_wsl_osrelease(&content))
}

fn select_unix_backend(
    explicit_override: Option<&str>,
    has_x11_display: bool,
    wsl: bool,
) -> Option<UnixBackend> {
    if let Some(value) = explicit_override.map(str::trim) {
        if value.eq_ignore_ascii_case("x11") {
            return Some(UnixBackend::X11);
        }
        if value.eq_ignore_ascii_case("wayland") {
            return Some(UnixBackend::Wayland);
        }
    }
    // WSLg runs Weston with a Pixman software compositor that segfaults
    // (libpixman-1.so.0) when winit's Wayland CSD SlotPool grows via
    // wl_shm_pool::resize on maximize. Routing through WSLg's XWayland
    // avoids the compositor crash and provides native Windows decorations.
    if wsl && has_x11_display {
        return Some(UnixBackend::X11);
    }
    None
}

fn configured_unix_backend() -> Option<UnixBackend> {
    let explicit = std::env::var("WINIT_UNIX_BACKEND").ok();
    let has_display = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
    select_unix_backend(explicit.as_deref(), has_display, is_wsl())
}

fn run() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    use winit::platform::wayland::EventLoopBuilderExtWayland as _;
    use winit::platform::x11::EventLoopBuilderExtX11 as _;

    let (directory, smoke) = arguments()?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let (database, _lock) = lock_database(&directory.join("fixtester.sqlite3"))?;
    let rendered = Arc::new(AtomicBool::new(false));
    let smoke_config = match smoke {
        SmokeMode::None => None,
        SmokeMode::Frame => Some(ui::SmokeConfig::frame(Arc::clone(&rendered))),
        SmokeMode::Resize => Some(ui::SmokeConfig::resize(Arc::clone(&rendered))),
    };
    let app = ui::Workspace::open(&database, smoke_config)?;
    let backend = configured_unix_backend();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 820.0])
            .with_min_inner_size([960.0, 600.0]),
        renderer: eframe::Renderer::Glow,
        event_loop_builder: backend.map(|selected| {
            Box::new(
                move |builder: &mut eframe::EventLoopBuilder<_>| match selected {
                    UnixBackend::X11 => {
                        builder.with_x11();
                    }
                    UnixBackend::Wayland => {
                        builder.with_wayland();
                    }
                },
            ) as eframe::EventLoopBuilderHook
        }),
        ..Default::default()
    };
    eframe::run_native(
        "FIXTester",
        options,
        Box::new(move |context| {
            ui::style(&context.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| invalid(error.to_string()))?;
    if smoke != SmokeMode::None {
        if !rendered.load(Ordering::Relaxed) {
            return Err(invalid("The FIXTester frame was not verified."));
        }
        println!("Verified a rendered FIXTester workspace.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn aliases_share_the_database_lock_and_preserve_path_bytes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let name = std::ffi::OsStr::from_bytes(b"fix-\xff.sqlite3");
        let path = directory.path().join(name);
        let alias = directory.path().join("alias.sqlite3");
        let (database, lock) = lock_database(&path)?;
        let store = fixtester_desktop::store::Store::open(&database)?;
        std::os::unix::fs::symlink(&database, &alias)?;
        assert!(lock_database(&alias).is_err());
        drop(store);
        drop(lock);
        assert_eq!(lock_database(&alias)?.0, database);
        Ok(())
    }

    #[test]
    fn wsl_prefers_x11_when_display_is_available_and_respects_overrides() {
        assert_eq!(
            select_unix_backend(None, true, true),
            Some(UnixBackend::X11)
        );
        assert_eq!(select_unix_backend(None, false, true), None);
        assert_eq!(select_unix_backend(None, true, false), None);
        assert_eq!(
            select_unix_backend(Some("wayland"), true, true),
            Some(UnixBackend::Wayland)
        );
        assert_eq!(
            select_unix_backend(Some("X11"), true, false),
            Some(UnixBackend::X11)
        );
        assert!(is_wsl_osrelease("5.15.167.4-microsoft-standard-WSL2"));
        assert!(is_wsl_osrelease("6.6.36.3-WSL2"));
        assert!(!is_wsl_osrelease("7.3.6-11-omarchy"));
        assert!(!is_wsl_osrelease("4.18.0-553.el8_10.x86_64"));
    }
}
