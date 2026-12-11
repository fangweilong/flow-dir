#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(clippy::too_many_arguments)]

mod archive;
mod clipboard;
mod credentials;
mod compare;
mod dragdrop;
mod dragout;
mod elevated;
mod error;
mod folder_picker;
mod fonts;
mod fs;
mod git;
mod hash;
mod dup;
mod folder_size;
mod icons;
mod layout;
mod logging;
mod naming;
mod office;
mod ops;
mod pathkey;
mod pathlist;
mod preview;
mod privilege;
mod protect;
mod restore;
mod search;
mod settings;
mod shell_integration;
mod shell_menu;
mod shellfs;
mod store;
mod taskbar;
mod theme;
mod titlebar;
mod update;
mod watch;
mod webdav;
mod webdav_ops;
mod webview_mem;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use error::ApiError;
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{Emitter, Manager};

use windows::core::{w, PCWSTR};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const BATCH_SIZE: usize = 200;
/// Per-node cap for the sidebar tree.
const TREE_LIMIT: usize = 1000;
/// Records read before sorting: a folder such as `WinSxS` has tens of thousands of
/// subfolders and only the first `TREE_LIMIT` names are ever sent.
const TREE_SCAN_LIMIT: usize = 5_000;

type Scans = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

#[derive(Default)]
struct AppState {
    scans: Scans,
    closing: AtomicBool,
    /// Bumped for every deferred close attempt; a delay thread whose epoch is stale must
    /// not re-emit the busy prompt after the user dismissed it.
    close_epoch: AtomicU64,
}

impl AppState {
    /// Starts a scan for `tab_id`, cancelling the previous one for the same tab.
    fn begin(&self, tab_id: &str) -> Arc<AtomicBool> {
        let mut map = self.scans.lock().unwrap();
        if let Some(previous) = map.get(tab_id) {
            previous.store(true, Ordering::Relaxed);
        }
        let token = Arc::new(AtomicBool::new(false));
        map.insert(tab_id.to_string(), token.clone());
        token
    }

    fn cancel(&self, tab_id: &str) {
        if let Some(token) = self.scans.lock().unwrap().get(tab_id) {
            token.store(true, Ordering::Relaxed);
        }
    }
}

/// Removes the scan entry on drop, but only if it still belongs to this scan.
struct ScanGuard {
    scans: Scans,
    tab_id: String,
    token: Arc<AtomicBool>,
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        let mut map = self.scans.lock().unwrap();
        if let Some(current) = map.get(&self.tab_id) {
            if Arc::ptr_eq(current, &self.token) {
                map.remove(&self.tab_id);
            }
        }
    }
}

#[derive(Serialize, Clone)]
struct EntryDto(String, u64, u64, u32, u64, Option<String>);

#[derive(Serialize, Clone)]
struct DirBatch {
    gen: u64,
    scanned: u32,
    done: bool,
    /// The listing comes from inside an archive, not from the filesystem.
    archive: bool,
    /// True on the final batch when the entry cap cut the listing short.
    truncated: bool,
    items: Vec<EntryDto>,
    error: Option<ApiError>,
}

#[tauri::command(rename_all = "camelCase")]
fn list_dir(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    state: tauri::State<'_, AppState>,
    path: String,
    tab_id: String,
    gen: u64,
    sort: String,
    dir: String,
    hidden: bool,
    on_batch: Channel<DirBatch>,
) -> Result<(), ApiError> {
    let settings = cache.get(&app);
    let cancel = state.begin(&tab_id);
    let guard = ScanGuard {
        scans: state.scans.clone(),
        tab_id: tab_id.clone(),
        token: cancel.clone(),
    };

    drop(tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        let started = std::time::Instant::now();
        log::info!(
            target: "flowdir::fs",
            "list_dir start tab={tab_id} sort={sort}/{dir} hidden={hidden}"
        );
        // Full paths are opt-in: enable the debug level when a report needs them.
        log::debug!(target: "flowdir::fs", "list_dir path={path}");
        // Progress-only batches go out while the directory is still being read, so a slow
        // share grows the counter instead of leaving the pane on a spinner.
        let mut reported = 0usize;
        let remote_dir = webdav::is_webdav(&path);
        // Archives are local files; a virtual path is never probed on disk.
        let archive_target = if remote_dir {
            None
        } else {
            archive::resolve_archive_path(&path)
        };
        let archive_dir = archive_target.is_some();
        if archive_dir {
            // Listing an archive means enumerating all of it before the first row is
            // ready; announce it up front so the pane is guarded as "inside an archive"
            // during that window.
            let _ = on_batch.send(DirBatch {
                gen,
                scanned: 0,
                done: false,
                archive: true,
                truncated: false,
                items: Vec::new(),
                error: None,
            });
        }
        let shell_dir = !remote_dir && shellfs::is_shell_path(&path);
        let outcome = if remote_dir {
            webdav::list(&settings, &path, hidden, &cancel)
        } else if let Some((archive_path, inner_path)) = archive_target {
            archive::enumerate_virtual(&archive_path, &inner_path, &cancel)
        } else if shell_dir {
            shellfs::enumerate(&path, hidden, &cancel)
        } else {
            fs::enumerate_reporting(&path, hidden, &cancel, &mut |count| {
                if count < reported + 256 {
                    return;
                }
                reported = count;
                let _ = on_batch.send(DirBatch {
                    gen,
                    scanned: count as u32,
                    done: false,
                    archive: false,
                    truncated: false,
                    items: Vec::new(),
                    error: None,
                });
            })
        };
        let (mut entries, truncated) = match outcome {
            Ok(outcome) => (outcome.entries, outcome.truncated),
            Err(err) => {
                logging::error_once(
                    &format!("list_dir:{}:{}", err.code, path),
                    &format!("list_dir failed code={}", err.code),
                );
                log::debug!(
                    target: "flowdir::fs",
                    "list_dir error path={path}: {} {}",
                    err.code,
                    err.detail
                );
                let _ = on_batch.send(DirBatch {
                    gen,
                    scanned: 0,
                    done: true,
                    archive: archive_dir,
                    truncated: false,
                    items: Vec::new(),
                    error: Some(err),
                });
                return;
            }
        };
        reported = entries.len();
        fs::sort_entries(&mut entries, &sort, &dir);

        let mut batch: Vec<EntryDto> = Vec::with_capacity(BATCH_SIZE);
        let mut scanned: u32 = 0;
        for entry in entries {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            batch.push(EntryDto(
                entry.name,
                entry.size,
                entry.mtime,
                entry.attrs,
                entry.id,
                entry.href,
            ));
            if batch.len() == BATCH_SIZE {
                scanned += batch.len() as u32;
                let items = std::mem::take(&mut batch);
                if on_batch
                    .send(DirBatch {
                        gen,
                        // Keep the readout at the enumeration total while rows stream in.
                        scanned: (reported as u32).max(scanned),
                        done: false,
                        archive: archive_dir,
                        truncated: false,
                        items,
                        error: None,
                    })
                    .is_err()
                {
                    return;
                }
                batch = Vec::with_capacity(BATCH_SIZE);
            }
        }
        scanned += batch.len() as u32;
        log::info!(
            target: "flowdir::fs",
            "list_dir done rows={} truncated={truncated} in {}ms",
            (reported as u32).max(scanned),
            started.elapsed().as_millis(),
        );
        log::debug!(target: "flowdir::fs", "list_dir done path={path}");
        let _ = on_batch.send(DirBatch {
            gen,
            scanned: (reported as u32).max(scanned),
            done: true,
            archive: archive_dir,
            truncated,
            items: batch,
            error: None,
        });
    }));
    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
fn cancel_dir(state: tauri::State<'_, AppState>, tab_id: String) {
    state.cancel(&tab_id);
}

/// Relaunches the app; used after a setting that only applies to a fresh WebView2
/// environment (browser arguments such as GPU acceleration).
#[tauri::command]
fn restart_app(app: tauri::AppHandle) {
    shutdown(&app, true);
}

/// Asks the frontend how many operations are running so quitting can confirm first.
#[tauri::command]
fn active_ops(state: tauri::State<'_, ops::OpState>) -> Vec<String> {
    state.active()
}

/// Requests a graceful quit from the tray menu or the frontend.
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    shutdown(&app, false);
}

/// Restores the normal close path after the user dismisses the "operation running" prompt.
///
/// The prompt is emitted from a 900ms delay thread; dismissing it must also retire that
/// attempt, or it would pop up again on its own right after the user clicked cancel.
#[tauri::command]
fn cancel_quit(app: tauri::AppHandle) {
    let state = app.state::<AppState>();
    state.close_epoch.fetch_add(1, Ordering::SeqCst);
    state.closing.store(false, Ordering::SeqCst);
}

#[tauri::command]
fn config_path(app: tauri::AppHandle) -> Result<String, ApiError> {
    store::config_dir(&app).map(|dir| dir.to_string_lossy().into_owned())
}

#[tauri::command]
async fn pick_folder(
    window: tauri::WebviewWindow,
    title: String,
    initial: String,
) -> Result<Option<String>, ApiError> {
    let raw = window
        .hwnd()
        .map_err(|e| ApiError::new("WINDOW", e.to_string()))?
        .0 as isize;
    tauri::async_runtime::spawn_blocking(move || {
        let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
        folder_picker::pick(hwnd, &title, &initial)
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))
}

#[tauri::command]
async fn drives() -> Vec<fs::Drive> {
    // Reads `%APPDATA%` and parses shell links, which can sit on a redirected share.
    tauri::async_runtime::spawn_blocking(fs::drives)
        .await
        .unwrap_or_default()
}

/// Repository status for the folder, empty when it is not a work tree or git is absent.
#[tauri::command]
async fn git_status(path: String) -> Result<git::GitStatus, ApiError> {
    let started = std::time::Instant::now();
    let status = tauri::async_runtime::spawn_blocking(move || git::status(&path))
        .await
        .map_err(|e| ApiError::new("GIT_TASK", e.to_string()))?;
    log::debug!(
        target: "flowdir::git",
        "git_status root={} in {}ms",
        status.root,
        started.elapsed().as_millis()
    );
    Ok(status)
}

/// Subdirectory names of one folder, plus whether the caps cut them short.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreeListing {
    names: Vec<String>,
    /// True when either the scan cap or the row cap cut the folder's children.
    truncated: bool,
}

/// Children for the sidebar tree. Capped so a pathological folder cannot flood the panel;
/// the tree only asks for expanded nodes.
#[tauri::command(rename_all = "camelCase")]
async fn tree_dirs(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    path: String,
    hidden: bool,
) -> Result<TreeListing, ApiError> {
    let settings = cache.get(&app);
    tauri::async_runtime::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        let outcome = if webdav::is_webdav(&path) {
            webdav::tree_dirs(&settings, &path, hidden, TREE_LIMIT, &cancel)?
        } else {
            fs::enumerate_dirs(&path, hidden, TREE_SCAN_LIMIT, &cancel)?
        };
        let mut entries = outcome.entries;
        fs::sort_entries(&mut entries, "name", "asc");
        let truncated = outcome.truncated || entries.len() > TREE_LIMIT;
        entries.truncate(TREE_LIMIT);
        Ok(TreeListing {
            names: entries.into_iter().map(|entry| entry.name).collect(),
            truncated,
        })
    })
    .await
    .map_err(|e| ApiError::new("TREE_TASK", e.to_string()))?
}

/// Whether the path is an existing folder. The address bar checks a target before
/// leaving the current directory, so a typo cannot replace a working folder with an error.
#[tauri::command]
async fn expand_path(raw: String) -> String {
    let fallback = raw.clone();
    tauri::async_runtime::spawn_blocking(move || fs::expand_path(&raw))
        .await
        .unwrap_or(fallback)
}

#[tauri::command]
async fn path_is_dir(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    path: String,
    strict: Option<bool>,
) -> Result<bool, ApiError> {
    let settings = cache.get(&app);
    let is_dir = tauri::async_runtime::spawn_blocking(move || {
        if strict.unwrap_or(false) {
            if webdav::is_webdav(&path) {
                return webdav::stat(&settings, &path)?
                    .map(|stat| stat.is_dir)
                    .ok_or_else(|| ApiError::new("NOT_FOUND", path));
            }
            if shellfs::is_shell_path(&path) {
                return Err(ApiError::new("INVALID_PATH", path));
            }
            let expanded = fs::expand_path(&path);
            let metadata = std::fs::metadata(&expanded)
                .map_err(|err| ApiError::new("IO", err.to_string()))?;
            if !metadata.is_file() && !metadata.is_dir() {
                return Err(ApiError::new("INVALID_PATH", path));
            }
            return Ok(metadata.is_dir());
        }
        if webdav::is_webdav(&path) {
            return Ok(webdav::stat(&settings, &path)
                .ok()
                .flatten()
                .is_some_and(|stat| stat.is_dir));
        }
        if shellfs::is_shell_path(&path) {
            return Ok(shellfs::is_dir(&path));
        }
        let expanded = fs::expand_path(&path);
        let p = std::path::Path::new(&expanded);
        Ok(p.is_dir() || archive::is_archive_or_inner_dir(&expanded))
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?;
    is_dir
}

#[tauri::command]
async fn quick_access() -> Vec<fs::Place> {
    tauri::async_runtime::spawn_blocking(fs::quick_access)
        .await
        .unwrap_or_default()
}

/// Which of `paths` already exist, for a rename/move preview that must not overwrite.
#[tauri::command]
async fn paths_exist(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    paths: Vec<String>,
) -> Result<Vec<bool>, ApiError> {
    let settings = cache.get(&app);
    let count = paths.len();
    let flags = tauri::async_runtime::spawn_blocking(move || {
        let local: Vec<String> = paths
            .iter()
            .filter(|path| !webdav::is_webdav(path))
            .cloned()
            .collect();
        let mut local_flags = naming::existing(&local).into_iter();
        paths
            .iter()
            .map(|path| {
                if webdav::is_webdav(path) {
                    webdav::exists(&settings, path)
                } else {
                    local_flags.next().unwrap_or(false)
                }
            })
            .collect()
    })
    .await
    .unwrap_or_else(|_| vec![false; count]);
    Ok(flags)
}

/// Free "name (n)" variants of every path, in the same order as the input.
#[tauri::command]
async fn unique_paths(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    paths: Vec<String>,
    sources: Option<Vec<String>>,
) -> Result<Vec<String>, ApiError> {
    let settings = cache.get(&app);
    let fallback = paths.clone();
    let sources = sources.unwrap_or_default();
    let unique = tauri::async_runtime::spawn_blocking(move || {
        let mut out = webdav::unique_paths(&settings, &paths, &sources);
        // Local entries keep the existing filesystem-aware naming; only remote entries were
        // answered above.
        let indices: Vec<usize> = paths
            .iter()
            .enumerate()
            .filter(|(_, path)| !webdav::is_webdav(path))
            .map(|(index, _)| index)
            .collect();
        let local_paths: Vec<String> = indices.iter().map(|index| paths[*index].clone()).collect();
        let local_sources: Vec<String> = indices
            .iter()
            .map(|index| sources.get(*index).cloned().unwrap_or_default())
            .collect();
        let named = naming::unique(&local_paths, &local_sources);
        for (slot, index) in indices.into_iter().enumerate() {
            out[index] = named[slot].clone();
        }
        out
    })
    .await
    .unwrap_or(fallback);
    Ok(unique)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SortItemIn {
    name: String,
    path: Option<String>,
    size: u64,
    mtime: u64,
    is_dir: bool,
}

/// Display order for rows already in the frontend: changing the sort column must not
/// re-enumerate the folder. Uses the same comparator as a fresh scan, so the result is
/// identical to what `list_dir` would return.
#[tauri::command]
async fn sort_order(items: Vec<SortItemIn>, key: String, dir: String) -> Vec<u32> {
    let fallback: Vec<u32> = (0..items.len() as u32).collect();
    tauri::async_runtime::spawn_blocking(move || {
        let rows: Vec<fs::SortItem> = items
            .into_iter()
            .map(|item| fs::SortItem {
                name: item.name,
                path: item.path,
                size: item.size,
                mtime: item.mtime,
                is_dir: item.is_dir,
            })
            .collect();
        fs::sort_order(&rows, &key, &dir)
    })
    .await
    .unwrap_or(fallback)
}

#[tauri::command]
fn layout_save(app: tauri::AppHandle, workspace: serde_json::Value) -> Result<(), ApiError> {
    layout::save(&app, workspace)
}

#[tauri::command]
fn layout_load(app: tauri::AppHandle) -> Option<serde_json::Value> {
    layout::load(&app).map(|file| file.workspace)
}

/// Mirrors [`settings_unreadable`]: the frontend skips layout autosaves while true.
#[tauri::command]
fn layout_unreadable() -> bool {
    layout::load_failed()
}

#[tauri::command]
fn layout_preserve(app: tauri::AppHandle) -> Result<String, ApiError> {
    layout::preserve(&app).map(|path| path.display().to_string())
}

/// Installed font families for the settings pickers; enumeration touches the GDI font
/// table, so it runs off the UI thread.
#[tauri::command]
async fn system_fonts() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(fonts::installed_families)
        .await
        .unwrap_or_default()
}

#[tauri::command]
fn settings_load(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
) -> settings::Settings {
    let settings = settings::load(&app);
    cache.set(settings.clone());
    settings
}

/// Whether the last load returned defaults/backup because the real file could not be read.
/// The UI must not persist changes in that state: a full save would overwrite the file it
/// never managed to read.
#[tauri::command]
fn settings_unreadable() -> bool {
    settings::load_failed()
}

#[tauri::command]
fn settings_save(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    settings: settings::Settings,
) -> Result<Vec<String>, ApiError> {
    // Defensive counterpart to `settings_unreadable`: a stale/hand-rolled frontend save
    // must not replace a configuration file that was never read this run.
    if settings::load_failed() {
        return Err(ApiError::new(
            "CONFIG_UNREADABLE",
            "settings.toml could not be read; restart before saving",
        ));
    }
    let previous = cache.get(&app);
    let settings = settings.normalize();
    settings::save(&app, &settings)?;
    // Only after the file is safely written: deleting credentials before a failed save
    // would permanently lose the passwords of the connections that are still configured.
    // A removed connection must not leave its password behind in Credential Manager.
    for old in &previous.webdav {
        if !settings
            .webdav
            .iter()
            .any(|conn| conn.id.eq_ignore_ascii_case(&old.id))
        {
            let _ = credentials::delete(&old.id);
        }
    }
    crate::logging::set_level(&settings.log_level);
    // Integration switches apply immediately; the returned codes let the frontend toast a
    // hotkey that another program already owns.
    let warnings = shell_integration::apply(&app, &settings);
    cache.set(settings);
    Ok(warnings)
}

/// Saves (or clears, for an empty password) the WebDAV password in Credential Manager. The
/// value is never echoed back and never enters `settings.toml`. The username and URL come
/// from the form rather than the cached settings: saving a new connection is debounced, so
/// the credential write can arrive before the connection exists in the cache.
///
/// The URL's origin is stored with the credential; changing the address later makes the
/// old password unavailable instead of sending it to the new host.
#[tauri::command(rename_all = "camelCase")]
fn webdav_set_password(
    id: String,
    username: String,
    password: String,
    url: Option<String>,
) -> Result<(), ApiError> {
    let origin = url.as_deref().and_then(webdav::url_origin);
    credentials::save(&id, &username, &password, origin.as_deref())
}

#[tauri::command(rename_all = "camelCase")]
fn webdav_has_password(id: String) -> bool {
    credentials::has(&id)
}

/// Probes a saved connection, or an unsaved draft from the settings form. A supplied
/// password is used for this probe only; it is not stored until "save" is pressed.
#[tauri::command(rename_all = "camelCase")]
async fn webdav_test(
    connection: settings::WebdavConnection,
    password: Option<String>,
) -> Result<(), ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        webdav::test(&connection, password.as_deref())
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command]
fn take_launch_request(
    state: tauri::State<'_, shell_integration::Integration>,
) -> Option<shell_integration::LaunchRequest> {
    state.take_launch()
}

#[tauri::command]
fn tray_recent(app: tauri::AppHandle, dirs: Vec<String>) -> Result<(), ApiError> {
    shell_integration::set_recent(&app, dirs)
}

#[tauri::command]
async fn watch_set(
    app: tauri::AppHandle,
    pane_id: String,
    path: String,
) -> Result<(), ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        let watchers = app.state::<watch::Watchers>();
        watch::set(&app, &watchers, pane_id, path)
    })
    .await
    .map_err(|e| ApiError::new("WATCH_TASK", e.to_string()))?
}

#[tauri::command]
fn watch_clear(watchers: tauri::State<'_, watch::Watchers>, pane_id: String) {
    watch::clear(&watchers, &pane_id);
}

#[tauri::command(rename_all = "camelCase")]
fn clipboard_copy(paths: Vec<String>, cut: bool) -> Result<(), ApiError> {
    clipboard::copy_paths(&paths, cut)
}

#[tauri::command]
fn clipboard_paste() -> Result<clipboard::Clip, ApiError> {
    clipboard::read_paths()
}

/// Modifier keys held right now, as a bitmask (`1` ctrl, `2` shift, `4` alt).
///
/// A native (Explorer/OLE) drop carries no keyboard state and dragging from another
/// process leaves the webview without key events, so the last in-window `keydown` is
/// stale. Reading the actual key state at drop time is the only reliable source for the
/// copy-vs-move decision.
#[tauri::command]
fn drop_modifiers() -> u8 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU, VK_RCONTROL,
        VK_RMENU, VK_RSHIFT, VK_SHIFT, VIRTUAL_KEY,
    };
    let down = |key: VIRTUAL_KEY| {
        // The high bit means "currently down"; the low bit is the since-last-call flag.
        unsafe { GetAsyncKeyState(key.0 as i32) as u16 & 0x8000 != 0 }
    };
    let mut mask = 0;
    if down(VK_CONTROL) || down(VK_LCONTROL) || down(VK_RCONTROL) {
        mask |= 1;
    }
    if down(VK_SHIFT) || down(VK_LSHIFT) || down(VK_RSHIFT) {
        mask |= 2;
    }
    if down(VK_MENU) || down(VK_LMENU) || down(VK_RMENU) {
        mask |= 4;
    }
    mask
}

/// Starts an OLE drag for the given paths; resolves when the target accepts or cancels.
///
/// `DoDragDrop` must run on the UI thread (it is tied to that thread's window/input
/// state and pumps its own modal loop). Waiting for the main thread's result happens on a
/// blocking worker so the async runtime is never held for the length of the drag.
#[tauri::command(rename_all = "camelCase")]
async fn drag_out(app: tauri::AppHandle, paths: Vec<String>) -> Result<String, ApiError> {
    if paths.is_empty() {
        return Err(ApiError::new("EMPTY", "no paths"));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(dragout::drag_out(&paths));
    })
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?;
    tauri::async_runtime::spawn_blocking(move || {
        rx.recv()
            .map_err(|_| ApiError::new("THREAD", "main thread dropped the drag result"))?
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command(rename_all = "camelCase")]
async fn op_start(
    app: tauri::AppHandle,
    state: tauri::State<'_, ops::OpState>,
    cache: tauri::State<'_, settings::SettingsCache>,
    op_id: String,
    kind: String,
    sources: Vec<String>,
    target_dir: Option<String>,
    new_name: Option<String>,
    new_names: Option<Vec<String>>,
    permanent: bool,
    overwrite: bool,
    confirmed_protected: Option<Vec<String>>,
    on_progress: Channel<ops::OpProgress>,
) -> Result<(), ApiError> {
    let hwnd = app
        .get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
        .map(|hwnd| hwnd.0 as isize);
    log::info!(
        target: "flowdir::ops",
        "op_start kind={kind} items={} permanent={permanent}",
        sources.len(),
    );
    log::debug!(target: "flowdir::ops", "op target={target_dir:?}");
    let settings = cache.get(&app);
    let protection = protect::Protection {
        block: settings.protect_block.clone(),
        confirm: settings.protect_confirm.clone(),
    };
    // Validation calls `GetLongPathNameW`, which can block for the SMB timeout on a UNC
    // path. A synchronous command runs on the main thread, so keep that wait off it; the
    // result still reaches the caller through the awaited join.
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        ops::start(
            &state,
            ops::Request {
                op_id,
                kind,
                sources,
                target_dir,
                new_name,
                new_names,
                permanent,
                overwrite,
                confirmed_protected: confirmed_protected.unwrap_or_default(),
            },
            &protection,
            hwnd,
            on_progress,
            settings,
        )
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command]
fn op_cancel(state: tauri::State<'_, ops::OpState>, op_id: String) {
    state.cancel(&op_id);
}

/// Extracts one archive into `dest`; progress arrives on the channel and `op_cancel`
/// stops it, because extraction registers itself in the shared op state.
#[tauri::command(rename_all = "camelCase")]
async fn archive_extract(
    state: tauri::State<'_, ops::OpState>,
    job_id: String,
    archive: String,
    dest: String,
    password: Option<String>,
    on_progress: Channel<ops::OpProgress>,
) -> Result<(), ApiError> {
    // The preflight touches the filesystem (`is_file`, destination checks); on a dead
    // share that must not run on the WebView2 IPC thread.
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        archive::start(&state, job_id, archive, dest, password, on_progress)
    })
    .await
    .map_err(|err| ApiError::new("THREAD", err.to_string()))?
}

/// Creates an archive from the selection; progress arrives on the channel and `op_cancel`
/// stops it, because compression registers itself in the shared op state.
#[tauri::command(rename_all = "camelCase")]
async fn archive_compress(
    state: tauri::State<'_, ops::OpState>,
    job_id: String,
    paths: Vec<String>,
    dest: String,
    format: String,
    level: u32,
    password: Option<String>,
    on_progress: Channel<ops::OpProgress>,
) -> Result<(), ApiError> {
    // Same reason as `archive_extract`: every source is stat'ed before the job starts.
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        archive::write::start(
            &state,
            archive::write::Request {
                job_id,
                paths,
                dest,
                format,
                level,
                password,
            },
            on_progress,
        )
    })
    .await
    .map_err(|err| ApiError::new("THREAD", err.to_string()))?
}

#[tauri::command(rename_all = "camelCase")]
async fn archive_prepare_drag(paths: Vec<String>) -> Result<Vec<String>, ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut out = Vec::with_capacity(paths.len());
        for p in paths {
            if let Some((arc, inner)) = archive::resolve_archive_path(&p) {
                if !inner.is_empty() {
                    let cached = archive::extract_cached(&arc, &inner, None)?;
                    out.push(cached.to_string_lossy().into_owned());
                    continue;
                }
            }
            out.push(p);
        }
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command(rename_all = "camelCase")]
async fn archive_extract_items(
    items: Vec<String>,
    dest: String,
) -> Result<Vec<String>, ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        let dest_path = std::path::Path::new(&dest);
        let mut extracted = Vec::new();
        for item in items {
            if let Some((arc, inner)) = archive::resolve_archive_path(&item) {
                if inner.is_empty() {
                    continue;
                }
                let archive_str = arc.to_string_lossy().into_owned();
                // Propagate the listing error: `is_inner_dir` now refuses to guess when the
                // archive cannot be read completely, and treating that as "file" would write
                // a zero-byte member instead of extracting the folder.
                let is_dir = archive::is_inner_dir(&arc, &inner)?;
                if is_dir {
                    let folder_name = std::path::Path::new(&inner).file_name().unwrap_or_default();
                    // Never merge into an existing folder: pick a free name, like the copy path.
                    let folder = dest_path.join(folder_name).to_string_lossy().into_owned();
                    let target_folder = std::path::PathBuf::from(
                        naming::unique(std::slice::from_ref(&folder), &[]).remove(0),
                    );
                    std::fs::create_dir_all(&target_folder)
                        .map_err(|e| ApiError::from_io(&target_folder.to_string_lossy(), &e))?;
                    let written = match archive::backends::extract_dir(
                        &archive_str,
                        &inner,
                        &target_folder,
                        true,
                        // Explicit extraction is the user's chosen destination; only the
                        // preview-cache browse path applies a budget.
                        None,
                    ) {
                        Ok(written) => written,
                        Err(err) => {
                            // The folder was created a moment ago; leaving an empty or
                            // half-written tree would look like a successful extraction.
                            let _ = std::fs::remove_dir_all(&target_folder);
                            return Err(err);
                        }
                    };
                    extracted.extend(written);
                } else {
                    let file_name = std::path::Path::new(&inner).file_name().unwrap_or_default();
                    // A same-named file in the destination must not be truncated silently.
                    let file = dest_path.join(file_name).to_string_lossy().into_owned();
                    let target_file = std::path::PathBuf::from(
                        naming::unique(std::slice::from_ref(&file), &[]).remove(0),
                    );
                    if let Err(err) =
                        archive::backends::extract_single(&archive_str, &inner, &target_file, None, None)
                    {
                        // `extract_single` creates the file before streaming it.
                        let _ = std::fs::remove_file(&target_file);
                        return Err(err);
                    }
                    extracted.push(target_file.to_string_lossy().into_owned());
                }
            }
        }
        Ok(extracted)
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

/// Starts a checksum job; progress arrives on the channel and `tool_cancel` stops it.
#[tauri::command(rename_all = "camelCase")]
fn hash_start(
    state: tauri::State<'_, hash::ToolState>,
    job_id: String,
    paths: Vec<String>,
    algorithm: String,
    on_progress: Channel<hash::HashProgress>,
) -> Result<(), ApiError> {
    log::info!(target: "flowdir::hash", "hash_start items={} algo={algorithm}", paths.len());
    hash::start_hash(&state, job_id, paths, algorithm, on_progress)
}

/// Recursive file count and byte total for one folder. Progress arrives on the channel
/// and `tool_cancel` stops it; the result is a one-shot readout, not a stored column.
#[tauri::command(rename_all = "camelCase")]
fn folder_size_start(
    state: tauri::State<'_, hash::ToolState>,
    job_id: String,
    path: String,
    on_event: Channel<folder_size::FolderSizeProgress>,
) -> Result<(), ApiError> {
    folder_size::start(&state, job_id, path, on_event)
}

/// Lists one level of the two compare roots; the frontend expands a folder by asking for
/// that folder's level, so nothing below it is read until it is opened.
#[tauri::command(rename_all = "camelCase")]
async fn compare_level(
    left: String,
    right: String,
    prefix: String,
    options: compare::Options,
) -> Result<compare::Level, ApiError> {
    // Two `read_dir` passes plus a `metadata` call per entry: on a dead share this blocks
    // for the SMB timeout, so it must not run on the IPC thread.
    tauri::async_runtime::spawn_blocking(move || compare::level(&left, &right, &prefix, &options))
        .await
        .map_err(|e| ApiError::new("COMPARE_TASK", e.to_string()))?
}

/// Recursive difference counts for the shared child folders of one level; separately
/// cancellable so a slow network share cannot hold the first screen hostage.
#[tauri::command(rename_all = "camelCase")]
fn compare_counts_start(
    state: tauri::State<'_, hash::ToolState>,
    job_id: String,
    left: String,
    right: String,
    prefix: String,
    options: compare::Options,
    on_event: Channel<compare::CountEvent>,
) -> Result<(), ApiError> {
    compare::start_counts(&state, job_id, left, right, prefix, options, on_event)
}

/// SHA-256 verification for pairs the user asked to confirm; shares the byte rate limit
/// with the duplicate scanner.
#[tauri::command(rename_all = "camelCase")]
fn compare_hash_start(
    state: tauri::State<'_, hash::ToolState>,
    job_id: String,
    pairs: Vec<compare::HashPair>,
    max_bytes_per_sec: u64,
    on_event: Channel<compare::HashEvent>,
) -> Result<(), ApiError> {
    compare::start_hash(&state, job_id, pairs, max_bytes_per_sec, on_event)
}

/// Starts the three-phase duplicate scan. Concurrency and rate come from settings; the
/// backend re-validates them so a hand-edited file cannot create hundreds of workers.
#[tauri::command(rename_all = "camelCase")]
fn dup_start(
    state: tauri::State<'_, hash::ToolState>,
    job_id: String,
    roots: Vec<String>,
    include_hidden: bool,
    min_size: u64,
    concurrency: u32,
    max_bytes_per_sec: u64,
    exclude: Vec<String>,
    on_progress: Channel<dup::DupProgress>,
) -> Result<(), ApiError> {
    log::info!(target: "flowdir::hash", "dup_start roots={} workers={concurrency}", roots.len());
    dup::start(
        &state,
        job_id,
        roots,
        include_hidden,
        min_size,
        concurrency.min(16),
        max_bytes_per_sec,
        exclude,
        on_progress,
    )
}

#[tauri::command]
fn tool_cancel(state: tauri::State<'_, hash::ToolState>, job_id: String) {
    state.cancel(&job_id);
}

#[tauri::command]
fn tool_pause(state: tauri::State<'_, hash::ToolState>, job_id: String, paused: bool) {
    state.pause(&job_id, paused);
}

/// Retries a denied operation under an elevated helper. The frontend offers this only after
/// the ordinary run reported `ACCESS_DENIED`; the GUI itself stays non-elevated.
#[tauri::command]
async fn op_retry_elevated(
    app: tauri::AppHandle,
    state: tauri::State<'_, ops::OpState>,
    request: ops::Request,
) -> Result<ops::ElevatedReport, ApiError> {
    log::info!(
        target: "flowdir::ops",
        "op_retry_elevated kind={} items={}",
        request.kind,
        request.sources.len(),
    );
    // Only an operation that really failed with ACCESS_DENIED, with identical arguments,
    // may be elevated. The denied record is consumed so a retry cannot be replayed.
    let state = state.inner().clone();
    if !state.take_denied(&request) {
        return Err(ApiError::new(
            "ELEVATED_UNBOUND",
            "no denied operation matches this retry",
        ));
    }
    let original = request.clone();
    let token = state.begin_external(&request.op_id);
    let cancel = token.clone();
    let finish_token = token.clone();
    let op_id = request.op_id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        elevated::request_elevated(&app, request, cancel)
    })
    .await
    .map_err(|err| ApiError::new("THREAD", err.to_string()))?;
    state.finish_external(&op_id, &finish_token);
    // The record was consumed before the UAC prompt appeared, so a cancelled prompt or a
    // partial run would leave the still-visible retry button permanently refused. Re-bind
    // whatever the helper did not complete; a rejected prompt keeps the original request.
    let retryable = match &result {
        Err(_) => Some(original.clone()),
        Ok(report) if report.error.is_some() || report.aborted => Some(original.clone()),
        Ok(report) if report.failed_total == 0 => None,
        Ok(report) => {
            let failed: std::collections::HashSet<String> = report
                .failed
                .iter()
                .map(|failure| failure.path.to_lowercase())
                .collect();
            let kept: Vec<usize> = if report.failed_indices.is_empty() {
                original
                    .sources
                    .iter()
                    .enumerate()
                    .filter(|(_, source)| failed.contains(&source.to_lowercase()))
                    .map(|(index, _)| index)
                    .collect()
            } else {
                report
                    .failed_indices
                    .iter()
                    .map(|index| *index as usize)
                    .filter(|index| *index < original.sources.len())
                    .collect()
            };
            if kept.is_empty() {
                None
            } else {
                let mut next = original.clone();
                next.sources = kept
                    .iter()
                    .map(|index| original.sources[*index].clone())
                    .collect();
                if let Some(names) = &original.new_names {
                    next.new_names = Some(kept.iter().map(|index| names[*index].clone()).collect());
                }
                Some(next)
            }
        }
    };
    if let Some(next) = retryable {
        state.record_denied(&next);
    }
    result
}

#[tauri::command]
async fn titlebar_menu(window: tauri::WebviewWindow, x: i32, y: i32) -> Result<(), ApiError> {
    let maximized = window.is_maximized().unwrap_or(false);
    let raw = window
        .hwnd()
        .map_err(|e| ApiError::new("WINDOW", e.to_string()))?
        .0 as isize;
    // The system menu belongs to the UI thread; tracking it elsewhere fails with
    // ERROR_INVALID_PARAMETER. The modal menu loop pumps its own messages, so the
    // main-thread block only lasts while the menu is open.
    window
        .run_on_main_thread(move || {
            let hwnd = windows::Win32::Foundation::HWND(raw as *mut core::ffi::c_void);
            titlebar::show_system_menu(hwnd, maximized, x, y);
        })
        .map_err(|e| ApiError::new("WINDOW", e.to_string()))
}

#[tauri::command]
async fn shell_menu_show(
    app: tauri::AppHandle,
    paths: Vec<String>,
    x: i32,
    y: i32,
    extended: bool,
    hash_label: Option<String>,
    extract_title: Option<String>,
    extract_here: Option<String>,
    extract_to: Option<String>,
    compress: Option<shell_menu::CompressLabels>,
    confirmed_protected: Option<Vec<String>>,
) -> Result<shell_menu::Outcome, ApiError> {
    // Native verbs run inside Explorer, outside `ops::validate`, so the guard has to run
    // before the menu opens. A rejection makes the frontend fall back to its own menu,
    // whose actions go through the normal validated path.
    let protection = {
        let current = app.state::<settings::SettingsCache>().get(&app);
        protect::Protection {
            block: current.protect_block.clone(),
            confirm: current.protect_confirm.clone(),
        }
    };
    protect::check(
        &paths,
        &protection,
        &confirmed_protected.unwrap_or_default(),
    )?;
    let extract = match (extract_title, extract_here, extract_to) {
        (Some(title), Some(here), Some(to)) => Some(shell_menu::ExtractLabels { title, here, to }),
        _ => None,
    };
    tauri::async_runtime::spawn_blocking(move || {
        shell_menu::show(paths, x, y, extended, hash_label, extract, compress)
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command]
async fn shell_menu_background_show(
    path: String,
    x: i32,
    y: i32,
    extended: bool,
    toggle_label: String,
    dup_label: String,
    compare_label: String,
) -> Result<shell_menu::Outcome, ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        shell_menu::show_background(path, x, y, extended, toggle_label, dup_label, compare_label)
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

/// Suffix for temporary files written next to their final location.
///
/// Uniqueness is enforced by `create_new`; the clock and counter only make the name
/// unpredictable enough that a pre-planted reparse point cannot be targeted at all.
fn temp_salt() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u64)
        .unwrap_or(0);
    (nanos << 16) | (SEQ.fetch_add(1, Ordering::Relaxed) & 0xffff)
}

/// Writes an exported report into a user-picked folder and returns its full path.
#[tauri::command]
async fn export_text(dir: String, name: String, content: String) -> Result<String, ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        /// A report larger than this is a bug or an abuse of the IPC surface; the compare
        /// tables that use it stay far below.
        const MAX_EXPORT_BYTES: usize = 256 * 1024 * 1024;
        if content.len() > MAX_EXPORT_BYTES {
            return Err(ApiError::new("TOO_LARGE", name));
        }
        let dir_path = std::path::Path::new(&dir);
        if !dir_path.is_absolute() || !dir_path.is_dir() {
            return Err(ApiError::new("INVALID_DEST", dir));
        }
        let clean: String = name
            .chars()
            .map(|c| {
                if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                    || c.is_control()
                {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if clean.trim().is_empty() || clean == "." || clean == ".." {
            return Err(ApiError::new("INVALID_NAME", "empty export name"));
        }
        // Win32 strips a trailing dot/space and reserves device names in every directory;
        // writing to `CON` would target the console device instead of a file.
        let stem = clean
            .split('.')
            .next()
            .unwrap_or(&clean)
            .to_ascii_uppercase();
        const RESERVED: [&str; 30] = [
            "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4",
            "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5",
            "LPT6", "LPT7", "LPT8", "LPT9", "COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³",
        ];
        if clean.ends_with([' ', '.']) || RESERVED.contains(&stem.as_str()) {
            return Err(ApiError::new("INVALID_NAME", clean));
        }
        let path = dir_path.join(&clean);
        // Write beside the target and rename: an interrupted export must not leave a
        // truncated report where the previous one was. `create_new` never follows a
        // reparse point planted at the temporary name, and the unpredictable suffix keeps
        // the name from being squatted; a failed attempt only retries with a new name.
        use std::io::Write as _;
        let result = (0..8u32).find_map(|_| {
            let tmp = dir_path.join(format!(
                ".{clean}.{}.{}.tmp",
                std::process::id(),
                temp_salt()
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(mut file) => {
                    let written = file.write_all(content.as_bytes());
                    drop(file);
                    Some(match written {
                        Ok(()) => std::fs::rename(&tmp, &path).inspect_err(|_| {
                            let _ = std::fs::remove_file(&tmp);
                        }),
                        Err(err) => {
                            let _ = std::fs::remove_file(&tmp);
                            Err(err)
                        }
                    })
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(err) => Some(Err(err)),
            }
        });
        match result {
            Some(Ok(())) => Ok(path.display().to_string()),
            Some(Err(err)) => Err(ApiError::from_io(&path.display().to_string(), &err)),
            None => Err(ApiError::new("EXPORT_FAILED", "no free temporary name")),
        }
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

include!(concat!(env!("OUT_DIR"), "/deps.rs"));

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Dependency {
    name: &'static str,
    version: &'static str,
    license: &'static str,
    kind: &'static str,
    /// Browsable repository URL; crates.io / npmjs when the package declares none.
    repository: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    version: &'static str,
    repository_url: String,
    profile_url: String,
    dependencies: Vec<Dependency>,
}

/// Hands the frontend the token every `fd://` URL must carry. Only the app's own page can
/// call IPC; a document rendered inside the preview iframe cannot, so it cannot reach the
/// protocol and use it as a local-file or SMB probe.
#[tauri::command]
fn preview_token() -> String {
    preview::token().to_string()
}

#[tauri::command(rename_all = "camelCase")]
async fn preview_info(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    path: String,
    width: u32,
    bg: String,
    hydrate: Option<bool>,
) -> Result<preview::PreviewInfo, ApiError> {
    let bg = u32::from_str_radix(bg.trim_start_matches('#'), 16).unwrap_or(0xffffff);
    // Archive central directories and version resources can sit on a network share:
    // never inspect a file on the IPC thread.
    let settings = cache.get(&app);
    let cache_root = store::cache_dir(&app).ok().map(|dir| dir.join("webdav"));
    let external = settings.external_preview.clone();
    let limits = preview::Limits::from_settings(&settings);
    tauri::async_runtime::spawn_blocking(move || {
        if webdav::is_webdav(&path) {
            let root = cache_root
                .ok_or_else(|| ApiError::new("CONFIG_DIR", "webdav cache unavailable"))?;
            let local = webdav::ensure_local(&root, &settings, &path, Some(limits.max_bytes))?;
            return preview::info(
                local.to_string_lossy().into_owned(),
                width,
                bg,
                &external,
                limits,
                hydrate.unwrap_or(false),
            );
        }
        if let Some((archive_path, inner_path)) = archive::resolve_archive_path(&path) {
            if !inner_path.is_empty() {
                if archive::is_inner_dir(&archive_path, &inner_path)? {
                    return Ok(preview::PreviewInfo {
                        kind: "folder".to_string(),
                        ..Default::default()
                    });
                }
                let cached_file = match archive::extract_cached(
                    &archive_path,
                    &inner_path,
                    Some(limits.max_bytes),
                ) {
                    Ok(file) => file,
                    // Same placeholder a real file of that size gets, instead of an error
                    // card: the member is simply too large to preview.
                    Err(err) if err.code == "TOO_LARGE" => {
                        return Ok(preview::PreviewInfo {
                            kind: "unsupported".to_string(),
                            reason: Some("too-large".to_string()),
                            ..Default::default()
                        });
                    }
                    Err(err) => return Err(err),
                };
                return preview::info(
                    cached_file.to_string_lossy().into_owned(),
                    width,
                    bg,
                    &external,
                    limits,
                    hydrate.unwrap_or(false),
                );
            }
        }
        preview::info(path, width, bg, &external, limits, hydrate.unwrap_or(false))
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command(rename_all = "camelCase")]
async fn preview_external(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    path: String,
) -> Result<(), ApiError> {
    let settings = cache.get(&app);
    let cache_root = store::cache_dir(&app).ok().map(|dir| dir.join("webdav"));
    tauri::async_runtime::spawn_blocking(move || {
        let target = if webdav::is_webdav(&path) {
            let root = cache_root
                .ok_or_else(|| ApiError::new("CONFIG_DIR", "webdav cache unavailable"))?;
            webdav::ensure_local(&root, &settings, &path, None)?
                .to_string_lossy()
                .into_owned()
        } else if let Some((archive_path, inner_path)) = archive::resolve_archive_path(&path) {
            // The requested file only exists inside the archive; handing the archive path
            // itself to the external viewer would open the wrong file.
            if inner_path.is_empty() {
                path
            } else if archive::is_inner_dir(&archive_path, &inner_path)? {
                return Err(ApiError::new("IS_DIR", "archive folder has no external preview"));
            } else {
                archive::extract_cached(&archive_path, &inner_path, None)?
                    .to_string_lossy()
                    .into_owned()
            }
        } else {
            path
        };
        preview::launch_external(&target, &settings.external_preview)
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command(rename_all = "camelCase")]
fn search_start(
    state: tauri::State<'_, search::SearchState>,
    root: String,
    roots: Option<Vec<String>>,
    query: String,
    gen: u64,
    limit: u32,
    prefer_everything: bool,
    hidden: bool,
    filter: search::SearchFilter,
    content: search::ContentOptions,
    on_batch: Channel<search::SearchBatch>,
) -> Result<(), ApiError> {
    let cancel = state.begin();
    let started = std::time::Instant::now();
    let search_roots = match roots {
        Some(list) if !list.is_empty() => list,
        _ => vec![root],
    };
    // Everything and `jwalk` walk local filesystems; a remote root has no enumerable tree.
    if search_roots.iter().any(|path| webdav::is_webdav(path)) {
        return Err(ApiError::new("WEBDAV_SEARCH", "WebDAV paths cannot be searched"));
    }
    let log_root = if search_roots.len() == 1 {
        search_roots[0].clone()
    } else {
        format!("{} roots", search_roots.len())
    };
    log::info!(target: "flowdir::search", "search_start gen={gen} limit={limit}");
    log::debug!(target: "flowdir::search", "search roots={log_root}");
    drop(tauri::async_runtime::spawn_blocking(move || {
        search::run(
            search_roots,
            query,
            gen,
            limit,
            prefer_everything,
            hidden,
            filter,
            content,
            cancel,
            on_batch,
        );
        log::info!(
            target: "flowdir::search",
            "search done gen={gen} in {}ms",
            started.elapsed().as_millis()
        );
        log::debug!(target: "flowdir::search", "search roots={log_root}");
    }));
    Ok(())
}

#[tauri::command]
fn set_app_theme(app: tauri::AppHandle, theme: String) {
    let window = app.get_webview_window("main");
    let hwnd = window
        .as_ref()
        .and_then(|window| window.hwnd().ok())
        .map(|hwnd| windows::Win32::Foundation::HWND(hwnd.0));
    theme::apply(hwnd, &theme);
    // Keep the fill the parked webview reveals in step with the theme it wakes into.
    if let Some(window) = window {
        let _ = window.set_background_color(Some(theme::surface(&theme)));
    }
}

#[tauri::command]
async fn everything_status() -> search::EverythingStatus {
    tauri::async_runtime::spawn_blocking(search::everything_status)
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn shell_properties(app: tauri::AppHandle, path: String) -> Result<(), ApiError> {
    // `HWND` is not `Send`; the raw handle is what the blocking worker needs.
    let hwnd = app
        .get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
        .map(|h| h.0 as isize);
    // The property sheet is modal and an SMB item can stall while the shell resolves it;
    // never hold the IPC thread while it runs.
    tauri::async_runtime::spawn_blocking(move || shell_menu::properties(hwnd, &path))
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

/// Invokes the shell's `Eject` verb; media removal itself is asynchronous.
#[tauri::command]
async fn drive_eject(root: String) -> Result<(), ApiError> {
    tauri::async_runtime::spawn_blocking(move || shell_menu::eject(root))
        .await
        .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

/// Puts recycled files back at their original paths (Ctrl+Z after a delete).
#[tauri::command]
async fn restore_recycle(paths: Vec<String>) -> Result<restore::RestoreReport, ApiError> {
    tauri::async_runtime::spawn_blocking(move || restore::restore(&paths))
        .await
        .map_err(|e| ApiError::new("RESTORE_TASK", e.to_string()))?
}

/// Taskbar progress for long operations; `state` is normal/error/paused/none.
#[tauri::command]
fn taskbar_progress(
    app: tauri::AppHandle,
    state: String,
    completed: u64,
    total: u64,
) -> Result<(), ApiError> {
    let hwnd = app
        .get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
        .ok_or_else(|| ApiError::new("NO_WINDOW", "main window is gone"))?;
    taskbar::progress(hwnd.0 as isize, &state, completed, total)
}

/// Background completion reminder: a system toast plus a taskbar-button flash.
#[tauri::command]
fn notify_op(app: tauri::AppHandle, title: String, body: String) -> Result<(), ApiError> {
    use tauri_plugin_notification::NotificationExt;
    if let Some(hwnd) = app
        .get_webview_window("main")
        .and_then(|window| window.hwnd().ok())
    {
        taskbar::flash(hwnd.0 as isize);
    }
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| ApiError::new("NOTIFY", e.to_string()))
}

/// Frontend exceptions, unhandled rejections and render errors land in the same file.
#[tauri::command]
fn log_frontend(level: String, message: String, detail: String) {
    logging::frontend(&level, &message, &detail);
}

#[tauri::command]
fn log_dir_path() -> Option<String> {
    logging::dir().map(|dir| dir.to_string_lossy().into_owned())
}

/// Writes logs, version facts and a redacted settings snapshot into `dir`.
#[tauri::command]
async fn diagnostics_export(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    dir: String,
) -> Result<String, ApiError> {
    let settings = cache.get(&app);
    tauri::async_runtime::spawn_blocking(move || logging::export(&app, &settings, &dir))
        .await
        .map_err(|e| ApiError::new("EXPORT_TASK", e.to_string()))?
}

#[tauri::command]
fn search_cancel(state: tauri::State<'_, search::SearchState>) {
    state.cancel();
}

#[tauri::command]
async fn update_check(
    app: tauri::AppHandle,
    force: bool,
) -> Result<update::UpdateStatus, ApiError> {
    let started = std::time::Instant::now();
    let status = tauri::async_runtime::spawn_blocking(move || update::check(&app, force))
        .await
        .map_err(|e| ApiError::new("UPDATE_TASK", e.to_string()))?;
    match &status.error {
        Some(err) => log::warn!(
            target: "flowdir::update",
            "update_check failed: {} {}",
            err.code,
            err.detail
        ),
        None => log::info!(
            target: "flowdir::update",
            "update_check latest={:?} available={} checked={} in {}ms",
            status.latest,
            status.available,
            status.checked,
            started.elapsed().as_millis(),
        ),
    }
    Ok(status)
}

#[tauri::command]
async fn update_install(app: tauri::AppHandle) -> Result<(), ApiError> {
    log::info!(target: "flowdir::update", "update_install start");
    tauri::async_runtime::spawn_blocking(move || update::install(&app))
        .await
        .map_err(|e| ApiError::new("UPDATE_TASK", e.to_string()))?
}

/// Release history for the About/Updates page. Cached in `update.json`; `force` is the
/// manual refresh path.
#[tauri::command]
async fn update_history(
    app: tauri::AppHandle,
    force: bool,
) -> Result<Vec<update::ReleaseEntry>, ApiError> {
    tauri::async_runtime::spawn_blocking(move || update::history(&app, force))
        .await
        .map_err(|e| ApiError::new("UPDATE_TASK", e.to_string()))?
}

#[tauri::command]
fn app_info() -> AppInfo {
    AppInfo {
        version: env!("CARGO_PKG_VERSION"),
        repository_url: update::repository_url(),
        profile_url: update::profile_url(),
        dependencies: DEPS
            .iter()
            .map(|(kind, name, version, license, repository)| Dependency {
                kind,
                name,
                version,
                license,
                repository,
            })
            .collect(),
    }
}

/// Whether this process runs with an elevated token. UIPI blocks OLE drag-out from an
/// elevated process into normal apps, so the title bar shows the state and lets the user
/// switch levels.
#[tauri::command]
fn is_elevated() -> bool {
    privilege::is_elevated()
}

#[tauri::command]
fn uac_enabled() -> bool {
    privilege::uac_enabled()
}

/// Restarts the GUI at the other integrity level, preserving the saved layout. The new
/// instance waits for this PID, so a restart never trips the single-instance mutex.
#[tauri::command]
async fn restart_privilege(app: tauri::AppHandle, elevated: bool) -> Result<(), ApiError> {
    // `privilege::restart` shuts the process down after 250 ms; a running copy/extract
    // would be silently canceled and could leave half-written targets behind. The tray
    // quit path already refuses in this case.
    if !app.state::<ops::OpState>().active().is_empty() {
        return Err(ApiError::new(
            "BUSY",
            "operations are running; finish or cancel them first",
        ));
    }
    tauri::async_runtime::spawn_blocking(move || privilege::restart(&app, elevated))
        .await
        .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

#[tauri::command]
fn config_warnings() -> Vec<&'static str> {
    let mut warnings = Vec::new();
    if settings::CONFIG_REJECTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
        warnings.push("SETTINGS_REJECTED");
    }
    if layout::LAYOUT_REJECTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
        warnings.push("LAYOUT_REJECTED");
    }
    if layout::LAYOUT_UNREADABLE.swap(false, std::sync::atomic::Ordering::Relaxed) {
        warnings.push("LAYOUT_UNREADABLE");
    }
    warnings
}

#[tauri::command]
async fn open_path(
    app: tauri::AppHandle,
    cache: tauri::State<'_, settings::SettingsCache>,
    path: String,
) -> Result<(), ApiError> {
    let settings = cache.get(&app);
    let cache_root = store::cache_dir(&app).ok().map(|dir| dir.join("webdav"));
    // A member inside an archive is decompressed first; that and the shell hand-off can
    // take seconds, and a sync command body runs on the WebView2 thread.
    tauri::async_runtime::spawn_blocking(move || {
        if webdav::is_webdav(&path) {
            let root = cache_root
                .ok_or_else(|| ApiError::new("CONFIG_DIR", "webdav cache unavailable"))?;
            let local = webdav::ensure_local(&root, &settings, &path, None)?;
            let wide: Vec<u16> = local
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    PCWSTR(wide.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            let code = result.0 as isize;
            if code > 32 {
                return Ok(());
            }
            return Err(match code {
                31 => ApiError::new("NO_ASSOCIATION", local.to_string_lossy().into_owned()),
                2 => ApiError::new("NOT_FOUND", local.to_string_lossy().into_owned()),
                5 => ApiError::new("ACCESS_DENIED", local.to_string_lossy().into_owned()),
                _ => ApiError::new("SHELL_FAILED", format!("ShellExecuteW 返回 {code}")),
            });
        }
        if shellfs::is_shell_path(&path) {
            return shellfs::open(&path);
        }
        let target_path =
            if let Some((archive_path, inner_path)) = archive::resolve_archive_path(&path) {
                if !inner_path.is_empty() {
                    archive::extract_cached(&archive_path, &inner_path, None)?
                        .to_string_lossy()
                        .into_owned()
                } else {
                    path
                }
            } else {
                path
            };
        // `open_url` owns http(s) links and `shellfs` owns shell namespace paths, so what
        // reaches this channel must be a real filesystem path. Without the check a crafted
        // string such as `search-ms:query=...` or `ms-settings:` would be handed to
        // ShellExecuteW and resolved as a protocol instead of a file.
        if target_path.contains("://") || !std::path::Path::new(&target_path).is_absolute() {
            return Err(ApiError::new("INVALID_PATH", target_path));
        }
        let wide: Vec<u16> = target_path.encode_utf16().chain(std::iter::once(0)).collect();
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW reports failure through its return value, not GetLastError.
        let code = result.0 as isize;
        if code > 32 {
            return Ok(());
        }
        Err(match code {
            // The shell has no default handler for this extension; the caller offers the
            // system "Open with" dialog instead of leaving the double-click silent.
            31 => ApiError::new("NO_ASSOCIATION", target_path),
            2 => ApiError::new("NOT_FOUND", target_path),
            5 => ApiError::new("ACCESS_DENIED", target_path),
            _ => ApiError::new("SHELL_FAILED", format!("ShellExecuteW 返回 {code}")),
        })
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

/// Opens an http(s) link in the default browser. Separate from `open_path` so a link can
/// never be interpreted as a shell namespace path, archive member or local file.
#[tauri::command]
async fn open_url(url: String) -> Result<(), ApiError> {
    let target = url.trim().to_string();
    let lower = target.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err(ApiError::new("URL_SCHEME", target));
    }
    if target.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(ApiError::new("URL_INVALID", target));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = result.0 as isize;
        if code > 32 {
            return Ok(());
        }
        Err(ApiError::new(
            "SHELL_FAILED",
            format!("ShellExecuteW 返回 {code}"),
        ))
    })
    .await
    .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

fn parse_command_line(input: &str) -> (String, Option<String>) {
    let text = input.trim();
    if let Some(unquoted) = text.strip_prefix('"') {
        if let Some(end_quote) = unquoted.find('"') {
            let program = &unquoted[..end_quote];
            let rest = unquoted[end_quote + 1..].trim();
            let params = if rest.is_empty() { None } else { Some(rest.to_string()) };
            return (program.to_string(), params);
        }
    }
    if let Some((program, rest)) = text.split_once(|c: char| c.is_whitespace()) {
        let rest = rest.trim();
        let params = if rest.is_empty() { None } else { Some(rest.to_string()) };
        (program.to_string(), params)
    } else {
        (text.to_string(), None)
    }
}

/// Executes a command or application typed into the address bar with the given working directory.
#[tauri::command]
async fn execute_address_command(command: String, working_dir: Option<String>) -> Result<(), ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            return Err(ApiError::new("EMPTY_COMMAND", ""));
        }

        let (program, parameters) = parse_command_line(trimmed);
        let dir = working_dir.filter(|d| !d.trim().is_empty());

        let wide_prog: Vec<u16> = program.encode_utf16().chain(std::iter::once(0)).collect();
        let wide_params: Option<Vec<u16>> = parameters
            .as_ref()
            .map(|p| p.encode_utf16().chain(std::iter::once(0)).collect());
        let wide_dir: Option<Vec<u16>> = dir
            .as_ref()
            .map(|d| d.encode_utf16().chain(std::iter::once(0)).collect());

        let ret = unsafe {
            ShellExecuteW(
                None,
                PCWSTR::null(),
                PCWSTR(wide_prog.as_ptr()),
                wide_params.as_ref().map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr())),
                wide_dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
                SW_SHOWNORMAL,
            )
        };
        let code = ret.0 as isize;
        if code > 32 {
            Ok(())
        } else {
            Err(match code {
                2 => ApiError::new("NOT_FOUND", program),
                5 => ApiError::new("ACCESS_DENIED", program),
                _ => ApiError::new("EXECUTE_FAILED", format!("ShellExecuteW error {code}")),
            })
        }
    })
    .await
    .unwrap_or_else(|e| Err(ApiError::new("THREAD_PANIC", e.to_string())))
}


/// Shows the system "Open with" dialog for a file that has no default program.
///
/// `SHOpenWithDialog` is modal and needs a single-threaded apartment, so it runs on a
/// blocking thread with its own COM initialisation instead of a shared runtime worker.
#[tauri::command]
async fn open_with(path: String) -> Result<(), ApiError> {
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        SHOpenWithDialog, OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO,
    };
    tauri::async_runtime::spawn_blocking(move || {
        // Extraction belongs to the blocking task: doing it before `spawn_blocking` ran it
        // on a runtime worker, and a big archive member starved that pool.
        let target_path =
            if let Some((archive_path, inner_path)) = archive::resolve_archive_path(&path) {
                if !inner_path.is_empty() {
                    archive::extract_cached(&archive_path, &inner_path, None)?
                        .to_string_lossy()
                        .into_owned()
                } else {
                    path
                }
            } else {
                path
            };
        shell_menu::run_offthread("flowdir-open-with", std::time::Duration::from_secs(600), move || {
            let wide: Vec<u16> = target_path.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
                if hr.is_err() {
                    return Err(ApiError::new("SHELL_FAILED", hr.message()));
                }
                let info = OPENASINFO {
                    pcszFile: PCWSTR(wide.as_ptr()),
                    pcszClass: PCWSTR::null(),
                    oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
                };
                let result = SHOpenWithDialog(None, &info);
                CoUninitialize();
                result.map_err(|err| {
                    let raw = err.code().0 as u32;
                    if raw == 0x8007_04C7 {
                        ApiError::new("CANCELED", "open-with dialog dismissed")
                    } else {
                        ApiError::new("SHELL_FAILED", err.message())
                    }
                })
            }
        })?
    })
    .await
    .map_err(|err| ApiError::new("IO", err.to_string()))?
}

#[tauri::command]
async fn explorer_open(path: String) -> Result<(), ApiError> {
    // `is_dir` on a disconnected share and process creation can both wait on the network.
    tauri::async_runtime::spawn_blocking(move || explorer_open_blocking(path))
        .await
        .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

fn explorer_open_blocking(path: String) -> Result<(), ApiError> {
    if !std::path::Path::new(&path).is_dir() {
        return Err(ApiError::new("NOT_DIR", path));
    }
    std::process::Command::new("explorer")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| ApiError::from_io(&path, &e))
}
#[tauri::command]
async fn open_terminal(path: String) -> Result<(), ApiError> {
    tauri::async_runtime::spawn_blocking(move || open_terminal_blocking(path))
        .await
        .map_err(|e| ApiError::new("THREAD", e.to_string()))?
}

fn open_terminal_blocking(path: String) -> Result<(), ApiError> {
    if !std::path::Path::new(&path).is_dir() {
        return Err(ApiError::new("NOT_DIR", path));
    }

    use std::os::windows::process::CommandExt;

    // Windows Terminal splits its command line on `;`, and `Command::args` only quotes
    // arguments containing a space, tab or quote. A folder named `x;calc.exe` would be
    // passed unquoted and start a second command, so the argument is quoted here. A Windows
    // file name cannot contain `"`, so the quoting cannot be escaped by the path itself.
    // A trailing separator would escape the closing quote under the C runtime rules, so it
    // is doubled (Win32 collapses `\\`); a drive root reaches this function as `D:\`.
    let mut target = path.clone();
    if target.ends_with('\\') {
        target.push('\\');
    }
    if std::process::Command::new("wt")
        .raw_arg(format!("-d \"{target}\""))
        .spawn()
        .is_ok()
    {
        return Ok(());
    }

    // The path travels through an environment variable, never through the command line, so
    // `%TEMP%` in a folder name is not expanded. The explicit `Set-Location`/`cd` still runs
    // after a user profile or AutoRun script, which may otherwise change the directory.
    const CWD_ENV: &str = "FLOWDIR_TERM_CWD";
    if std::process::Command::new("powershell")
        .args([
            "-NoExit",
            "-NoLogo",
            "-Command",
            "Set-Location -LiteralPath $env:FLOWDIR_TERM_CWD",
        ])
        .env(CWD_ENV, &path)
        .current_dir(&path)
        .spawn()
        .is_ok()
    {
        return Ok(());
    }

    // `Command::args` would escape the embedded quotes as `\"`, which cmd does not treat
    // as an escape and rejects as an invalid path. `raw_arg` passes the `/k` command line
    // through unchanged so the quoted environment variable expands inside `cd`.
    std::process::Command::new("cmd")
        .raw_arg("/k cd /d \"%FLOWDIR_TERM_CWD%\"")
        .env(CWD_ENV, &path)
        .current_dir(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| ApiError::from_io(&path, &e))
}


#[tauri::command]
fn reveal_path(path: String) -> Result<(), ApiError> {
    std::process::Command::new("explorer")
        .arg("/select,")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| ApiError::from_io(&path, &e))
}

pub(crate) fn show_main(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// The single exit path. The window close handler already flushes layout; a tray quit,
/// restart or update install bypassed it and could drop the last settings/layout write or
/// kill a running copy mid-flight.
fn shutdown<R: tauri::Runtime>(app: &tauri::AppHandle<R>, restart: bool) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.emit("flowdir:flush-layout", ());
    }
    // The frontend debounces settings/layout writes; `exit`/`restart` are posted on the
    // event loop, so the wait runs off the caller's thread (often the main one) instead
    // of freezing the window for its duration.
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("flowdir-shutdown".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(700));
            let ops = app.state::<ops::OpState>();
            if !ops.active().is_empty() {
                ops.cancel_all();
                ops.wait_idle(std::time::Duration::from_secs(5));
            }
            if restart {
                app.restart();
            } else {
                app.exit(0);
            }
        });
}

/// Asks the frontend to confirm before quitting while a copy/move is still running.
/// Returns true when the quit was deferred to that confirmation.
fn confirm_if_busy<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> bool {
    let active = app.state::<ops::OpState>().active();
    if active.is_empty() {
        return false;
    }
    if let Some(window) = app.get_webview_window("main") {
        // The prompt is rendered inside the window: a minimized or hidden window would
        // leave the user with no way to answer it.
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.emit("flowdir:confirm-quit", active.len());
        let _ = window.set_focus();
    }
    true
}

/// Runs the same flush/cancel sequence as `shutdown`, then exits when it finished.
fn request_quit<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if !confirm_if_busy(app) {
        shutdown(app, false);
    }
}

fn init_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let menu = shell_integration::tray_menu(app, &[])?;
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip(store::display_name(app))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "quit" => request_quit(app),
            id => shell_integration::on_menu_event(app, id),
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

fn main() {
    // The elevated helper must not start Tauri: no window, no tray, no single-instance
    // mutex, and no second WebView2 process for a filesystem operation.
    if let Some((pipe, nonce, cancel_event, server_pid)) = elevated::helper_args() {
        std::process::exit(elevated::run_helper(
            &pipe,
            &nonce,
            cancel_event.as_deref(),
            server_pid,
        ));
    }
    // A privilege switch starts this copy while the previous instance is still closing.
    // Waiting before Tauri initializes keeps the single-instance plugin from forwarding
    // the launch back into the instance that is about to exit.
    if let Some(pid) = privilege::restart_wait_pid() {
        privilege::wait_for_exit(pid);
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            // `argv` includes the executable, as `std::env::args` does. Relative paths were
            // resolved against the second instance's folder, not this process's cwd.
            let base = if cwd.is_empty() {
                None
            } else {
                Some(std::path::Path::new(&cwd))
            };
            let request = shell_integration::parse_launch(argv.into_iter().skip(1), base);
            if request.autostart {
                // The Run entry firing while the app is already up: stay in the tray.
                return;
            }
            show_main(app);
            if !request.is_empty() {
                // Keep a copy queued as well: emitting before the webview registered its
                // listener dropped the folder on a quick double-click at startup.
                let stamped = app
                    .state::<shell_integration::Integration>()
                    .forward(request);
                let _ = app.emit("flowdir:open-request", stamped);
            }
        }))
        .manage(AppState::default())
        .manage(shell_integration::Integration::default())
        .manage(ops::OpState::default())
        .manage(hash::ToolState::default())
        .manage(watch::Watchers::default())
        .manage(preview::PreviewCache::default())
        .manage(settings::SettingsCache::default())
        .manage(search::SearchState::default())
        .register_asynchronous_uri_scheme_protocol("fd", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            let uri = request.uri().clone();
            let range = request
                .headers()
                .get(tauri::http::header::RANGE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            tauri::async_runtime::spawn_blocking(move || {
                let response = if uri.path() == "/icon" {
                    icons::handle_request(&app, &uri)
                } else {
                    preview::handle_request(&app, &uri, range.as_deref())
                };
                responder.respond(response);
            });
        })
        .setup(|app| {
            store::migrate_legacy(app.handle());
            // A portable update helper deletes/moves `*.old.exe` and `*.new.exe` around the
            // moment the previous instance exits. Running cleanup at startup could delete
            // the image the helper still needs when a second instance is launched during
            // that window, so give the helper time to finish first.
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(15));
                update::cleanup_leftovers();
            });
            archive::cleanup_cache();
            // The frontend asks for this once its workspace is restored, so a path from
            // Explorer or the command line lands on a ready list. `args_os` keeps a
            // non-Unicode argument from panicking before the panic hook is installed;
            // such paths cannot be represented by this String-based API anyway.
            let launch = shell_integration::parse_launch(
                std::env::args_os().skip(1).filter_map(|arg| arg.into_string().ok()),
                None,
            );
            app.state::<shell_integration::Integration>()
                .set_launch(launch.clone());
            let saved = settings::load(app.handle());
            // The logger starts before the window so every later failure has somewhere to go.
            if let Ok(cache) = store::cache_dir(app.handle()) {
                let _ = logging::init(cache.join("logs"), &saved.log_level);
            }
            logging::install_panic_hook();
            logging::log_startup(app.handle());
            app.state::<settings::SettingsCache>().set(saved.clone());
            // The window is built here instead of in tauri.conf.json because the WebView2
            // browser arguments (GPU on/off) are fixed when the browser process starts.
            let window = tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App(format!("index.html?v={}", env!("CARGO_PKG_VERSION")).into()),
            )
            .title(store::display_name(app.handle()))
            .inner_size(1280.0, 820.0)
            .min_inner_size(900.0, 520.0)
            .center()
            .decorations(false)
            // Only the bundled UI may replace the main document. Tauri scopes the IPC ACL
            // by origin as well, but refusing the navigation up front means a future
            // preview or link handler can never hand the bridge to foreign content.
            .on_navigation(|url| {
                match url.scheme() {
                    // `about:blank` is used while the window is being set up; any other
                    // about/document URL could replace the UI.
                    "about" => return url.as_str() == "about:blank",
                    // The custom protocol is the app origin on macOS/Linux; Windows uses
                    // `http://tauri.localhost` below.
                    "tauri" => {
                        return matches!(url.host_str(), Some("localhost") | Some("tauri.localhost"))
                    }
                    // Foreign schemes such as `file:` or `ftp:` must never inherit the
                    // bridge, even when their host happens to spell an allowed name.
                    "http" | "https" => {}
                    _ => return false,
                }
                match url.host_str() {
                    Some("tauri.localhost") => true,
                    // `npm run dev:app` loads the Vite server; release builds never do.
                    Some("localhost") | Some("127.0.0.1") => cfg!(debug_assertions),
                    _ => false,
                }
            })
            .visible(false)
            // The webview paints nothing while it is parked or still loading; this is what
            // the window shows instead, so it has to be the app surface, not white.
            .background_color(theme::surface(&saved.theme))
            .additional_browser_args(&webview_mem::browser_args(saved.gpu_accel))
            .data_directory(
                store::cache_dir(app.handle())
                    .map(|dir| dir.join("EBWebView"))
                    .unwrap_or_else(|_| std::path::PathBuf::from("EBWebView")),
            )
            // Release builds must not expose a web inspector, whatever the WebView2 default is.
            .devtools(cfg!(debug_assertions))
            .build()?;
            layout::restore_window(app.handle());
            let hwnd = app
                .get_webview_window("main")
                .and_then(|window| window.hwnd().ok())
                .map(|hwnd| windows::Win32::Foundation::HWND(hwnd.0));
            // Replace wry's CF_HDROP-only target so text-only file drags (VS Code) work.
            if let Some(hwnd) = hwnd {
                dragdrop::install(app.handle(), hwnd);
            }
            theme::apply(hwnd, &saved.theme);
            titlebar::apply(&window);
            webview_mem::watch(app.handle().clone());
            update::spawn_scheduler(app.handle().clone());
            // Autostart can stay in the tray; the hotkey and tray menu still work.
            let hidden = launch.autostart && saved.autostart_minimized;
            if !hidden {
                let _ = window.show();
                let _ = window.set_focus();
            }
            if let Err(err) = init_tray(app.handle()) {
                eprintln!("tray init failed: {err}");
            }
            if settings::load_failed() {
                // A transient read failure must not be mistaken for "every switch is off":
                // applying defaults here deletes the user's Explorer entries and autostart.
                log::warn!(
                    target: "flowdir::settings",
                    "settings unreadable; shell integration left unchanged"
                );
            } else {
                for code in shell_integration::apply(app.handle(), &saved) {
                    log::warn!(target: "flowdir::shell", "integration: {code}");
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Resized(_) = event {
                if let Ok(hwnd) = window.hwnd() {
                    let hwnd = windows::Win32::Foundation::HWND(hwnd.0);
                    let maximized = window.is_maximized().unwrap_or(false);
                    titlebar::set_shadow(hwnd, !maximized);
                }
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                if !state.closing.swap(true, Ordering::SeqCst) {
                    api.prevent_close();
                    let _ = window.emit("flowdir:flush-layout", ());
                    // A dismissed prompt must not be followed by this attempt's own emit.
                    let epoch = state.close_epoch.fetch_add(1, Ordering::SeqCst) + 1;
                    let win = window.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(900));
                        if win.state::<AppState>().close_epoch.load(Ordering::SeqCst) != epoch {
                            return;
                        }
                        // A running copy/move needs the user's word before the window goes
                        // away; the frontend answers with `quit_app`. Calling `close()`
                        // here would re-enter this handler while `closing` is still set and
                        // be prevented forever, so the idle path exits directly.
                        if confirm_if_busy(win.app_handle()) {
                            win.state::<AppState>().closing.store(false, Ordering::SeqCst);
                        } else {
                            shutdown(win.app_handle(), false);
                        }
                    });
                } else {
                    // A second click during the flush/confirm window must not destroy the
                    // window: that path skipped the busy check and killed in-flight work.
                    api.prevent_close();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            list_dir,
            cancel_dir,
            drives,
            tree_dirs,
            path_is_dir,
            expand_path,
            paths_exist,
            unique_paths,
            sort_order,
            git_status,
            quick_access,
            open_path,
            open_url,
            execute_address_command,
            open_with,
            explorer_open,
            reveal_path,
            open_terminal,
            layout_save,
            layout_preserve,
            layout_load,
            layout_unreadable,
            system_fonts,
            settings_load,
            settings_unreadable,
            settings_save,
            webdav_set_password,
            webdav_has_password,
            webdav_test,
            take_launch_request,
            tray_recent,
            config_path,
            restart_app,
            quit_app,
            cancel_quit,
            active_ops,
            pick_folder,
            set_app_theme,
            watch_set,
            watch_clear,
            clipboard_copy,
            clipboard_paste,
            drop_modifiers,
            drag_out,
            op_start,
            op_cancel,
            op_retry_elevated,
            archive_extract,
            archive_compress,
            archive_prepare_drag,
            archive_extract_items,
            hash_start,
            dup_start,
            folder_size_start,
            compare_level,
            compare_counts_start,
            compare_hash_start,
            tool_cancel,
            tool_pause,
            shell_menu_show,
            shell_menu_background_show,
            export_text,
            titlebar_menu,
            preview_info,
            preview_external,
            preview_token,
            search_start,
            search_cancel,
            everything_status,
            shell_properties,
            drive_eject,
            restore_recycle,
            taskbar_progress,
            notify_op,
            is_elevated,
            uac_enabled,
            restart_privilege,
            log_frontend,
            log_dir_path,
            diagnostics_export,
            app_info,
            config_warnings,
            update_check,
            update_install,
            update_history
        ])
        .run(tauri::generate_context!())
        .expect("FlowDir failed to start");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_command_line_splits_quoted_and_unquoted() {
        assert_eq!(
            parse_command_line(r#""C:\Program Files\App\app.exe" --arg 1"#),
            ("C:\\Program Files\\App\\app.exe".to_string(), Some("--arg 1".to_string()))
        );
        assert_eq!(
            parse_command_line(r#""notepad.exe""#),
            ("notepad.exe".to_string(), None)
        );
        assert_eq!(
            parse_command_line("cmd.exe /c dir"),
            ("cmd.exe".to_string(), Some("/c dir".to_string()))
        );
        assert_eq!(
            parse_command_line("calc"),
            ("calc".to_string(), None)
        );
    }
}
