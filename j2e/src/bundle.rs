//! Single-file support: materialize embedded model assets beside the normal data paths.
//!
//! Normal builds compile with an empty table and do nothing. A `--features bundle` exe embeds the
//! model files and onnxruntime.dll and extracts them once into `data_dir()` (or again when the
//! embedded build changes). Runtime state stays in the normal `%LOCALAPPDATA%\J2E` location.
use std::fs;
use std::io::Write;
use std::path::{Component, Path};

include!(concat!(env!("OUT_DIR"), "/bundle.rs"));

const ICON: &[u8] = include_bytes!("../assets/j2e.ico");

fn safe_relative(rel: &str) -> bool {
    let p = Path::new(rel);
    !p.is_absolute()
        && p.components().next().is_some()
        && p.components().all(|c| matches!(c, Component::Normal(_)))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = path.file_name().and_then(|s| s.to_str()).ok_or("bad asset path")?;
    let tmp = path.with_file_name(format!(".{name}.j2e-tmp-{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("write {}: {e}", path.display())
    })
}

/// Ensure bundled files exist under `dir`; no-op for non-bundled builds. Returns whether files were
/// written. The version marker is written last, so an interrupted extraction is retried next run.
pub fn ensure_assets(dir: &Path) -> Result<bool, String> {
    if !BUNDLED {
        return Ok(false);
    }
    let marker_path = dir.join(".j2e-bundle-version");
    let same_version = fs::read_to_string(&marker_path).is_ok_and(|v| v == BUNDLE_VERSION);
    let all_present = BUNDLE_FILES.iter().all(|(rel, bytes)| {
        safe_relative(rel)
            && fs::metadata(dir.join(rel))
                .is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64)
    });
    if same_version && all_present {
        return Ok(false);
    }
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let total: u64 = BUNDLE_FILES.iter().map(|(_, b)| b.len() as u64).sum();
    eprintln!(
        "J2E: extracting bundled models to {} ({:.0} MB, first run only)",
        dir.display(),
        total as f64 / 1_048_576.0
    );
    for (rel, bytes) in BUNDLE_FILES {
        if !safe_relative(rel) {
            return Err(format!("unsafe bundled asset path: {rel}"));
        }
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        if same_version && path.metadata().is_ok_and(|m| m.len() == bytes.len() as u64) {
            // The marker already confirmed this build; only repair the missing/short entry.
            continue;
        }
        write_atomic(&path, bytes)?;
    }
    write_atomic(&marker_path, BUNDLE_VERSION.as_bytes())?;
    Ok(true)
}

/// Add the current executable to the per-user Start Menu (no admin needed). Only the single-file
/// app registers itself; portable/non-bundled builds keep their existing install story.
pub fn install_start_menu(dir: &Path) -> Result<(), String> {
    if !BUNDLED || std::env::var_os("J2E_NO_START_MENU").is_some() {
        return Ok(());
    }
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        IPersistFile,
    };
    use windows::Win32::UI::Shell::{FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink};
    use windows::core::{HRESULT, Interface, PCWSTR};

    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    let exe_dir = exe.parent().ok_or("executable has no parent folder")?;
    let icon = dir.join("j2e.ico");
    if icon.metadata().ok().map(|m| m.len() as usize) != Some(ICON.len()) {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        write_atomic(&icon, ICON)?;
    }

    let wide = |p: &Path| -> Result<Vec<u16>, String> {
        use std::os::windows::ffi::OsStrExt;
        let mut v: Vec<u16> = p.as_os_str().encode_wide().collect();
        v.push(0);
        Ok(v)
    };
    let exe_w = wide(&exe)?;
    let icon_w = wide(&icon)?;
    let dir_w = wide(exe_dir)?;
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let result = (|| -> Result<(), String> {
        let programs = unsafe {
            SHGetKnownFolderPath(&FOLDERID_Programs, Default::default(), None)
                .map_err(|e| format!("Start Menu folder: {e}"))?
        };
        let programs_str = unsafe { programs.to_string().map_err(|e| e.to_string()) };
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(programs.0 as *const _)) };
        let lnk = Path::new(&programs_str?).join("J2E.lnk");
        let lnk_w = wide(&lnk)?;
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("shell link: {e}"))?;
            link.SetPath(PCWSTR::from_raw(exe_w.as_ptr()))
                .map_err(|e| format!("shortcut target: {e}"))?;
            link.SetWorkingDirectory(PCWSTR::from_raw(dir_w.as_ptr()))
                .map_err(|e| format!("shortcut folder: {e}"))?;
            link.SetIconLocation(PCWSTR::from_raw(icon_w.as_ptr()), 0)
                .map_err(|e| format!("shortcut icon: {e}"))?;
            let desc: Vec<u16> = "J2E live captions and English translation".encode_utf16().chain(Some(0)).collect();
            link.SetDescription(PCWSTR::from_raw(desc.as_ptr()))
                .map_err(|e| format!("shortcut description: {e}"))?;
            let persist: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            persist
                .Save(PCWSTR::from_raw(lnk_w.as_ptr()), true)
                .map_err(|e| format!("save shortcut: {e}"))?;
        }
        Ok(())
    })();
    if initialized >= HRESULT(0) {
        unsafe { CoUninitialize() };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_paths_outside_the_data_directory() {
        assert!(safe_relative("models/ja.tzf"));
        assert!(!safe_relative("../state.db"));
        assert!(!safe_relative("/tmp/x"));
        assert!(!safe_relative("C:\\Windows\\x"));
        assert!(!safe_relative(""));
        assert!(!safe_relative("models/../../x"));
    }
}
