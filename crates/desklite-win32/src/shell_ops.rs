use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use desklite_core::{FenceItem, ItemKind};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMMKDIR, FOF_NOERRORUI, FOF_SIMPLEPROGRESS,
    FOLDERID_Desktop, FOLDERID_PublicDesktop, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
    IFileOpenDialog, ILFree, KNOWN_FOLDER_FLAG, SEE_MASK_IDLIST, SEE_MASK_INVOKEIDLIST,
    SEE_MASK_NOASYNC, SHCNE_UPDATEDIR, SHCNF_PATHW, SHChangeNotify, SHELLEXECUTEINFOW,
    SHFILEINFOW, SHFILEOPSTRUCTW, SHFileOperationW, SHGFI_DISPLAYNAME, SHGetFileInfoW,
    SHGetKnownFolderPath, SHParseDisplayName, SIGDN_FILESYSPATH, ShellExecuteExW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{IsWindow, SW_SHOWNORMAL};
use windows::core::{GUID, HSTRING, PCWSTR, w};

use crate::{Win32Error, win_err};

struct ComStaScope(bool);

impl ComStaScope {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self(hr.is_ok())
    }
}

impl Drop for ComStaScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct OwnedLaunchPidl(*mut ITEMIDLIST);

impl Drop for OwnedLaunchPidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ILFree(Some(self.0)) };
            self.0 = std::ptr::null_mut();
        }
    }
}

fn is_cancelled_win_err(err: &windows::core::Error) -> bool {
    err.code() == windows::core::HRESULT::from_win32(ERROR_CANCELLED.0)
        || err.code().0 == ERROR_CANCELLED.0 as i32
}

fn owner_hwnd_from_raw(owner_hwnd: isize) -> HWND {
    if owner_hwnd == 0 {
        return HWND::default();
    }
    let hwnd = HWND(owner_hwnd as *mut _);
    if unsafe { IsWindow(Some(hwnd)).as_bool() } {
        hwnd
    } else {
        HWND::default()
    }
}

fn invoke_shell_execute_ex(
    path: &str,
    verb: Option<PCWSTR>,
    owner_hwnd: isize,
    ignore_post_shell_ui_error: bool,
) -> Result<(), Win32Error> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(Win32Error::Status {
            op: "launch_item(empty_path)",
            code: 87,
        });
    }

    let _com = ComStaScope::enter();
    let hwnd = owner_hwnd_from_raw(owner_hwnd);
    let lp_verb = verb.unwrap_or(PCWSTR::null());

    let res = if trimmed.starts_with("::{") {
        let wpath = HSTRING::from(trimmed);
        let mut raw_pidl = std::ptr::null_mut();
        unsafe { SHParseDisplayName(&wpath, None, &mut raw_pidl, 0, None) }
            .map_err(|e| win_err("SHParseDisplayName", e))?;
        if raw_pidl.is_null() {
            return Err(Win32Error::Status {
                op: "SHParseDisplayName(null)",
                code: 2,
            });
        }
        let pidl = OwnedLaunchPidl(raw_pidl);
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_IDLIST | SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC,
            hwnd,
            lpVerb: lp_verb,
            lpIDList: pidl.0.cast(),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut sei) }
    } else {
        let wpath = HSTRING::from(trimmed);
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC,
            hwnd,
            lpVerb: lp_verb,
            lpFile: PCWSTR(wpath.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut sei) }
    };

    match res {
        Ok(()) => Ok(()),
        Err(err) if is_cancelled_win_err(&err) => Ok(()),
        Err(_) if ignore_post_shell_ui_error => Ok(()),
        Err(err) => Err(win_err("ShellExecuteExW", err)),
    }
}

/// Launches `path` via Windows Shell (`ShellExecuteExW` with `SEE_MASK_INVOKEIDLIST`),
/// preserving native Explorer dialogs (e.g. broken `.lnk` resolution UI).
pub fn launch_item_with_hwnd(path: &str, owner_hwnd: isize) -> Result<(), Win32Error> {
    invoke_shell_execute_ex(path, None, owner_hwnd, false)
}

pub fn launch_item(path: &str) -> Result<(), Win32Error> {
    launch_item_with_hwnd(path, 0)
}

/// Launches `path` on a dedicated background STA thread so Shell link tracking and native
/// Windows dialogs (*Problem with Shortcut*, UAC, *Open With*) never stall the UI message loop.
pub fn launch_item_async(
    path: &str,
    owner_hwnd: isize,
    on_error: Option<Box<dyn FnOnce(String) + Send>>,
) {
    let owned_path = path.to_string();
    let _ = std::thread::Builder::new()
        .name("desklite-launch".to_string())
        .spawn(move || {
            if let Err(err) = invoke_shell_execute_ex(&owned_path, None, owner_hwnd, true)
                && let Some(cb) = on_error
            {
                cb(err.to_string());
            }
        });
}

pub fn reveal_in_explorer(path: &str) -> Result<(), Win32Error> {
    let args = HSTRING::from(format!("/select,\"{path}\""));
    let hinst =
        unsafe { ShellExecuteW(None, w!("open"), w!("explorer.exe"), &args, None, SW_SHOWNORMAL) };
    if (hinst.0 as isize) <= 32 {
        return Err(Win32Error::Status {
            op: "ShellExecuteW(explorer /select)",
            code: hinst.0 as usize as u32,
        });
    }
    Ok(())
}

pub fn resolve_dropped_item(path: &Path, order: i32) -> FenceItem {
    let raw_path = path.to_string_lossy().into_owned();
    let kind = if raw_path.starts_with("::{") {
        ItemKind::VirtualShell
    } else if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
    {
        ItemKind::Shortcut
    } else if path.is_dir() {
        ItemKind::Folder
    } else {
        ItemKind::File
    };

    let display_name = query_shell_display_name(&raw_path).unwrap_or_else(|| {
        if has_hidden_shortcut_extension(path) {
            path.file_stem()
                .or_else(|| path.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw_path.clone())
        } else {
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw_path.clone())
        }
    });

    FenceItem {
        display_name,
        order,
        kind,
        path: raw_path,
    }
}

pub fn shell_display_name(path: &Path) -> Option<String> {
    query_shell_display_name(&path.to_string_lossy())
}

fn query_shell_display_name(path: &str) -> Option<String> {
    let wpath = HSTRING::from(path);
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            &wpath,
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_DISPLAYNAME,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = sfi
        .szDisplayName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(sfi.szDisplayName.len());
    let name = String::from_utf16_lossy(&sfi.szDisplayName[..end]);
    if name.is_empty() { None } else { Some(name) }
}

pub fn scan_portal_directory(dir: &Path) -> Vec<FenceItem> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.eq_ignore_ascii_case("desktop.ini")
            || name.eq_ignore_ascii_case("thumbs.db")
            || name.starts_with("~$")
        {
            continue;
        }
        entries.push(path);
    }
    entries.sort_by(|a, b| {
        let a_dir = a.is_dir();
        let b_dir = b.is_dir();
        b_dir.cmp(&a_dir).then_with(|| {
            a.file_name()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .cmp(&b.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase()))
        })
    });
    entries
        .into_iter()
        .enumerate()
        .map(|(i, p)| resolve_dropped_item(&p, i as i32))
        .collect()
}

pub fn pick_folder_dialog(owner: HWND) -> Result<Option<String>, Win32Error> {
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| win_err("CoCreateInstance(FileOpenDialog)", e))?;
        let opts = dlg.GetOptions().map_err(|e| win_err("GetOptions", e))?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .map_err(|e| win_err("SetOptions", e))?;
        dlg.SetTitle(w!("选择要映射的文件夹"))
            .map_err(|e| win_err("SetTitle", e))?;
        if dlg.Show(Some(owner)).is_err() {
            return Ok(None);
        }
        let item = dlg.GetResult().map_err(|e| win_err("GetResult", e))?;
        let psz = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|e| win_err("GetDisplayName", e))?;
        let path = psz.to_string().unwrap_or_default();
        CoTaskMemFree(Some(psz.0.cast()));
        if path.is_empty() {
            Ok(None)
        } else {
            Ok(Some(path))
        }
    }
}

fn query_known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let psz = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = psz.to_string().unwrap_or_default();
        CoTaskMemFree(Some(psz.0.cast()));
        if s.is_empty() {
            None
        } else {
            Some(PathBuf::from(s))
        }
    }
}

static USER_DESKTOP_CACHE: OnceLock<Option<PathBuf>> = OnceLock::new();
static ALL_DESKTOP_DIRS_CACHE: OnceLock<Vec<PathBuf>> = OnceLock::new();
static ALL_DESKTOP_KEYS_CACHE: OnceLock<Vec<String>> = OnceLock::new();

pub fn user_desktop_dir() -> Option<PathBuf> {
    USER_DESKTOP_CACHE
        .get_or_init(|| query_known_folder(&FOLDERID_Desktop))
        .clone()
}

pub fn all_desktop_dirs() -> Vec<PathBuf> {
    ALL_DESKTOP_DIRS_CACHE
        .get_or_init(|| {
            let mut dirs = Vec::new();
            if let Some(ud) = user_desktop_dir() {
                dirs.push(ud);
            }
            if let Some(pd) = query_known_folder(&FOLDERID_PublicDesktop)
                && !dirs
                    .iter()
                    .any(|d| normalize_path_key(d) == normalize_path_key(&pd))
            {
                dirs.push(pd);
            }
            dirs
        })
        .clone()
}

fn all_desktop_keys() -> &'static [String] {
    ALL_DESKTOP_KEYS_CACHE.get_or_init(|| {
        all_desktop_dirs()
            .iter()
            .map(|d| normalize_path_key(d))
            .collect()
    })
}

pub fn desktop_vault_dir() -> PathBuf {
    let appdata = std::env::var_os("APPDATA").unwrap_or_default();
    PathBuf::from(appdata).join("DeskLite").join("Vault")
}

fn normalize_path_key(p: &Path) -> String {
    p.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

pub fn is_vault_path(path: &Path) -> bool {
    let vault = normalize_path_key(&desktop_vault_dir());
    let cand = normalize_path_key(path);
    cand == vault || cand.starts_with(&format!("{vault}\\"))
}

pub fn is_desktop_dir_path(path: &Path) -> bool {
    let key = normalize_path_key(path);
    all_desktop_keys().iter().any(|k| k == &key)
}

pub fn is_directly_on_desktop(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    is_desktop_dir_path(parent)
}

fn unique_dest_path(dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let name_path = Path::new(file_name);
    let stem = name_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());
    let ext = name_path.extension().map(|e| e.to_string_lossy().into_owned());
    for idx in 2..1000 {
        let next_name = match ext {
            Some(ref e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let next = dir.join(next_name);
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!(
        "{}_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        file_name.to_string_lossy()
    ))
}

fn io_error_to_win32_code(err: &std::io::Error) -> u32 {
    if let Some(raw) = err.raw_os_error() {
        return raw as u32;
    }
    match err.kind() {
        std::io::ErrorKind::NotFound => 2,
        std::io::ErrorKind::PermissionDenied => 5,
        std::io::ErrorKind::InvalidInput => 87,
        std::io::ErrorKind::AlreadyExists => 183,
        std::io::ErrorKind::Unsupported => 50,
        _ => 1,
    }
}

fn is_same_or_descendant(parent: &Path, candidate: &Path) -> bool {
    let pkey = normalize_path_key(parent);
    let ckey = normalize_path_key(candidate);
    ckey == pkey || ckey.starts_with(&format!("{pkey}\\"))
}

fn notify_shell_dir_updated(dir: &Path) {
    if is_desktop_dir_path(dir) {
        // Never send SHCNE_UPDATEDIR on Desktop: Explorer's CDefView rebuilds the entire
        // ListView and un-hides every managed DeskLite icon on the Desktop.
        return;
    }
    let wdir = HSTRING::from(dir.to_string_lossy().as_ref());
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEDIR,
            SHCNF_PATHW,
            Some(wdir.as_ptr().cast()),
            None,
        );
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if is_same_or_descendant(src, dst) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot copy directory into itself",
        ));
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ftype = entry.file_type()?;
        let src_child = entry.path();
        let dst_child = dst.join(entry.file_name());
        if ftype.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "refusing cross-volume recursive move across symlink",
            ));
        } else if ftype.is_dir() {
            copy_dir_recursive(&src_child, &dst_child)?;
        } else {
            std::fs::copy(&src_child, &dst_child)?;
        }
    }
    Ok(())
}

fn move_path_cross_volume(src: &Path, dst: &Path) -> std::io::Result<()> {
    if is_same_or_descendant(src, dst) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot move directory into itself",
        ));
    }
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) => {
            let meta = std::fs::symlink_metadata(src)?;
            if meta.file_type().is_symlink() {
                return Err(err);
            }
            if meta.is_dir() {
                if let Err(e) = copy_dir_recursive(src, dst) {
                    let _ = std::fs::remove_dir_all(dst);
                    return Err(e);
                }
                std::fs::remove_dir_all(src)
            } else {
                let wsrc = HSTRING::from(src.to_string_lossy().as_ref());
                let wdst = HSTRING::from(dst.to_string_lossy().as_ref());
                unsafe {
                    MoveFileExW(
                        &wsrc,
                        &wdst,
                        MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH,
                    )
                }
                .map_err(|e| {
                    let code = e.code().0 as u32 & 0xFFFF;
                    if code != 0 {
                        std::io::Error::from_raw_os_error(code as i32)
                    } else {
                        std::io::Error::last_os_error()
                    }
                })
            }
        }
    }
}

/// Restores any legacy Vault-stashed item back to `FOLDERID_Desktop`, returning the
/// restored path on success so Desktop files remain directly on Desktop.
pub fn migrate_vault_item_to_desktop(path: &Path) -> Option<PathBuf> {
    if !is_vault_path(path) || !path.exists() {
        return None;
    }
    let file_name = path.file_name()?;
    let desktop = user_desktop_dir()?;
    let dst = unique_dest_path(&desktop, file_name);
    match move_path_cross_volume(path, &dst) {
        Ok(()) => {
            notify_shell_dir_updated(&desktop);
            Some(dst)
        }
        Err(_) => None,
    }
}

const HIDDEN_SHORTCUT_EXTENSIONS: &[&str] = &["lnk", "url", "pif", "scf", "website"];

/// Returns `true` when `path` carries a Windows shortcut extension (`NeverShowExt`)
/// that Explorer hides in display labels and inline rename controls.
pub fn has_hidden_shortcut_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        HIDDEN_SHORTCUT_EXTENSIONS
            .iter()
            .any(|hidden| ext.eq_ignore_ascii_case(hidden))
    })
}

/// Returns the initial text shown in an inline rename editor: the stem without `.lnk`/`.url`
/// for shortcuts, or the full file name for normal files/folders.
pub fn editable_rename_stem(path: &Path) -> String {
    if has_hidden_shortcut_extension(path)
        && let Some(stem) = path.file_stem()
    {
        return stem.to_string_lossy().into_owned();
    }
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn is_invalid_windows_filename(name: &str) -> bool {
    name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with('.')
        || name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
}

/// Computes the target filename on disk when renaming `old_path` to `input`, preserving
/// hidden shortcut extensions (`.lnk`, `.url`, etc.) unless already present case-insensitively.
pub fn effective_rename_target(old_path: &Path, input: &str) -> String {
    let trimmed = input.trim();
    if is_invalid_windows_filename(trimmed) {
        return trimmed.to_string();
    }
    if has_hidden_shortcut_extension(old_path)
        && let Some(orig_ext) = old_path.extension().and_then(|e| e.to_str())
    {
        let dot_ext = format!(".{orig_ext}");
        if trimmed.len() > dot_ext.len()
            && trimmed
                .get(trimmed.len() - dot_ext.len()..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(&dot_ext))
        {
            return trimmed.to_string();
        }
        return format!("{trimmed}{dot_ext}");
    }
    trimmed.to_string()
}

pub fn launch_as_admin(path: &str) -> Result<(), Win32Error> {
    invoke_shell_execute_ex(path, Some(w!("runas")), 0, false)
}

pub fn show_file_properties(path: &str) -> Result<(), Win32Error> {
    let wpath = HSTRING::from(path);
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        lpVerb: w!("properties"),
        lpFile: PCWSTR(wpath.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut sei) }.map_err(|e| win_err("ShellExecuteExW(properties)", e))
}

pub fn rename_file_in_place(old_path: &Path, new_name: &str) -> Result<FenceItem, Win32Error> {
    let resolved = effective_rename_target(old_path, new_name);
    if is_invalid_windows_filename(&resolved) {
        return Err(Win32Error::Status {
            op: "rename_file_in_place(invalid_name)",
            code: 87,
        });
    }
    let parent = old_path.parent().ok_or(Win32Error::Status {
        op: "rename_file_in_place(no_parent)",
        code: 2,
    })?;
    let new_path = parent.join(&resolved);
    let same_ci = old_path
        .to_string_lossy()
        .eq_ignore_ascii_case(&new_path.to_string_lossy());
    if !same_ci && new_path.exists() {
        return Err(Win32Error::Status {
            op: "rename_file_in_place(already_exists)",
            code: 183,
        });
    }
    std::fs::rename(old_path, &new_path).map_err(|e| Win32Error::Status {
        op: "fs::rename",
        code: io_error_to_win32_code(&e),
    })?;
    notify_shell_dir_updated(parent);
    Ok(resolve_dropped_item(&new_path, 0))
}

pub fn move_path_in_place(src: &Path, dst: &Path) -> Result<(), Win32Error> {
    if !src.exists() {
        return Err(Win32Error::Status {
            op: "move_path_in_place(missing_src)",
            code: 2,
        });
    }
    if src.to_string_lossy().eq_ignore_ascii_case(&dst.to_string_lossy()) {
        return Ok(());
    }
    if dst.exists() {
        return Err(Win32Error::Status {
            op: "move_path_in_place(already_exists)",
            code: 183,
        });
    }
    move_path_cross_volume(src, dst).map_err(|e| Win32Error::Status {
        op: "move_path_in_place",
        code: io_error_to_win32_code(&e),
    })?;
    if let Some(sp) = src.parent() {
        notify_shell_dir_updated(sp);
    }
    if let Some(dp) = dst.parent() {
        notify_shell_dir_updated(dp);
    }
    Ok(())
}

pub fn paste_files_to_directory_detailed(
    sources: &[String],
    target_dir: &Path,
    is_cut: bool,
) -> Result<Vec<(PathBuf, PathBuf)>, Win32Error> {
    if !target_dir.is_dir() {
        return Err(Win32Error::Status {
            op: "paste_files_to_directory_detailed(not_a_dir)",
            code: 3,
        });
    }
    let mut pairs = Vec::new();
    let mut last_err: Option<Win32Error> = None;
    for raw in sources {
        let src = Path::new(raw);
        if !src.exists() {
            continue;
        }
        let Some(fname) = src.file_name() else {
            continue;
        };
        if is_cut && src.parent().is_some_and(|p| normalize_path_key(p) == normalize_path_key(target_dir)) {
            continue;
        }
        if src.is_dir() && is_same_or_descendant(src, target_dir) {
            last_err = Some(Win32Error::Status {
                op: "paste_files_to_directory_detailed(self_descendant)",
                code: 87,
            });
            continue;
        }
        let dst = unique_dest_path(target_dir, fname);
        let res = if is_cut {
            move_path_cross_volume(src, &dst)
        } else if src.is_dir() {
            copy_dir_recursive(src, &dst)
        } else {
            std::fs::copy(src, &dst).map(|_| ())
        };
        match res {
            Ok(()) => pairs.push((src.to_path_buf(), dst)),
            Err(e) => {
                last_err = Some(Win32Error::Status {
                    op: if is_cut { "paste_move" } else { "paste_copy" },
                    code: io_error_to_win32_code(&e),
                });
            }
        }
    }
    if !pairs.is_empty() {
        notify_shell_dir_updated(target_dir);
    } else if let Some(err) = last_err {
        return Err(err);
    }
    Ok(pairs)
}

pub fn paste_files_to_directory(
    sources: &[String],
    target_dir: &Path,
    is_cut: bool,
) -> Result<Vec<PathBuf>, Win32Error> {
    Ok(paste_files_to_directory_detailed(sources, target_dir, is_cut)?
        .into_iter()
        .map(|(_, dst)| dst)
        .collect())
}

fn run_delete_file_op(
    paths: &[String],
    flags: u16,
    op_name: &'static str,
) -> Result<bool, Win32Error> {
    let valid: Vec<String> = paths
        .iter()
        .map(|s| s.trim_end_matches(['\\', '/']).to_string())
        .filter(|p| !p.is_empty() && Path::new(p.as_str()).exists())
        .collect();
    if valid.is_empty() {
        return Ok(false);
    }
    let mut double_null: Vec<u16> = Vec::new();
    for p in valid {
        double_null.extend(p.encode_utf16());
        double_null.push(0);
    }
    double_null.push(0);

    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(double_null.as_ptr()),
        fFlags: flags,
        ..Default::default()
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if op.fAnyOperationsAborted.as_bool() || rc == 1223 || rc == 0x75 {
        return Ok(false);
    }
    if rc != 0 {
        return Err(Win32Error::Status {
            op: op_name,
            code: rc as u32,
        });
    }
    Ok(true)
}

/// Sends `paths` to the Windows Recycle Bin (`SHFileOperationW` with `FO_DELETE | FOF_ALLOWUNDO`).
/// Returns `Ok(true)` if executed without user abort.
pub fn trash_files(paths: &[String]) -> Result<bool, Win32Error> {
    run_delete_file_op(
        paths,
        (FOF_ALLOWUNDO | FOF_NOERRORUI).0 as u16,
        "SHFileOperationW(FO_DELETE)",
    )
}

/// Permanently deletes `paths` (`SHFileOperationW` `FO_DELETE` without `FOF_ALLOWUNDO`),
/// preserving the standard Windows confirmation prompt. Returns `Ok(true)` if executed
/// without user abort.
pub fn delete_files_permanently(paths: &[String]) -> Result<bool, Win32Error> {
    let existing_count = paths
        .iter()
        .map(|s| s.trim_end_matches(['\\', '/']))
        .filter(|p| !p.is_empty() && Path::new(p).exists())
        .take(2)
        .count();
    let mut flags = FOF_NOCONFIRMMKDIR;
    if existing_count > 1 {
        flags |= FOF_SIMPLEPROGRESS;
    }
    run_delete_file_op(paths, flags.0 as u16, "SHFileOperationW(FO_DELETE permanent)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_same_or_descendant_handles_prefix_trap() {
        assert!(is_same_or_descendant(
            Path::new("C:\\Users\\Alice\\Folder"),
            Path::new("C:\\Users\\Alice\\Folder")
        ));
        assert!(is_same_or_descendant(
            Path::new("C:\\Users\\Alice\\Folder"),
            Path::new("C:\\Users\\Alice\\Folder\\Sub\\a.txt")
        ));
        assert!(!is_same_or_descendant(
            Path::new("C:\\Users\\Alice\\Folder"),
            Path::new("C:\\Users\\Alice\\Folder2\\a.txt")
        ));
    }

    #[test]
    fn io_error_to_win32_code_maps_common_kinds() {
        let e = std::io::Error::new(std::io::ErrorKind::Unsupported, "symlink");
        assert_eq!(io_error_to_win32_code(&e), 50);
        let e2 = std::io::Error::new(std::io::ErrorKind::InvalidInput, "self");
        assert_eq!(io_error_to_win32_code(&e2), 87);
    }

    #[test]
    fn desktop_dir_cache_matches_direct_children() {
        if let Some(desktop) = user_desktop_dir() {
            assert!(is_desktop_dir_path(&desktop));
            let child = desktop.join("sample_test_item.txt");
            assert!(is_directly_on_desktop(&child));
            let nested = desktop.join("sub").join("sample_test_item.txt");
            assert!(!is_directly_on_desktop(&nested));
        }
    }

    #[test]
    fn hidden_shortcut_extension_helpers_preserve_lnk_and_url() {
        assert!(has_hidden_shortcut_extension(Path::new(r"C:\Desktop\AniCh.lnk")));
        assert!(has_hidden_shortcut_extension(Path::new(r"C:\Desktop\Site.URL")));
        assert!(!has_hidden_shortcut_extension(Path::new(r"C:\Desktop\notes.txt")));
        assert!(!has_hidden_shortcut_extension(Path::new(r"C:\Desktop\.lnk")));

        assert_eq!(editable_rename_stem(Path::new(r"C:\Desktop\AniCh.lnk")), "AniCh");
        assert_eq!(editable_rename_stem(Path::new(r"C:\Desktop\v1.0.lnk")), "v1.0");
        assert_eq!(editable_rename_stem(Path::new(r"C:\Desktop\Site.url")), "Site");
        assert_eq!(editable_rename_stem(Path::new(r"C:\Desktop\notes.txt")), "notes.txt");
        assert_eq!(editable_rename_stem(Path::new(r"C:\Desktop\.gitignore")), ".gitignore");

        assert_eq!(
            effective_rename_target(Path::new(r"C:\Desktop\AniCh.lnk"), "Ani"),
            "Ani.lnk"
        );
        assert_eq!(
            effective_rename_target(Path::new(r"C:\Desktop\AniCh.LNK"), "Ani.lnk"),
            "Ani.lnk"
        );
        assert_eq!(
            effective_rename_target(Path::new(r"C:\Desktop\v1.0.lnk"), "v2.0"),
            "v2.0.lnk"
        );
        assert_eq!(
            effective_rename_target(Path::new(r"C:\Desktop\Site.url"), "Home"),
            "Home.url"
        );
        assert_eq!(
            effective_rename_target(Path::new(r"C:\Desktop\notes.txt"), "notes.md"),
            "notes.md"
        );
        assert_eq!(
            effective_rename_target(Path::new(r"C:\Desktop\AniCh.lnk"), ".."),
            ".."
        );
    }

    #[test]
    fn rename_file_in_place_preserves_shortcut_extensions_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "desklite_rename_shortcut_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let lnk = dir.join("AniCh.lnk");
        std::fs::write(&lnk, b"stub").unwrap();

        let renamed = rename_file_in_place(&lnk, "Ani").unwrap();
        assert_eq!(Path::new(&renamed.path), dir.join("Ani.lnk"));
        assert!(dir.join("Ani.lnk").exists());
        assert!(!dir.join("Ani").exists());

        let multidot = rename_file_in_place(Path::new(&renamed.path), "v2.0").unwrap();
        assert_eq!(Path::new(&multidot.path), dir.join("v2.0.lnk"));
        assert!(dir.join("v2.0.lnk").exists());

        // Undo passes full original filename ("AniCh.lnk"): must not double-append .lnk.
        let undone = rename_file_in_place(Path::new(&multidot.path), "AniCh.lnk").unwrap();
        assert_eq!(Path::new(&undone.path), dir.join("AniCh.lnk"));
        assert!(dir.join("AniCh.lnk").exists());

        // Invalid input like ".." must fail rather than becoming "...lnk".
        assert!(rename_file_in_place(Path::new(&undone.path), "..").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
