//! Packetboat — Tauri entry point: app state, the command surface the frontend
//! invokes, and the wiring between them and the storage backends.

mod backend;
mod drops;
#[cfg(windows)]
mod toast;
mod transfer;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use backend::cloud::OpendalBackend;
use backend::ftp::{CertCapture, CertInfo, FtpBackend, FtpConfig};
use backend::local::LocalBackend;
use backend::sftp::{HostKeyCapture, HostKeyInfo, SftpBackend, SftpConfig};
use backend::{safe_component, BackendError, BackendResult, Entry, EntryKind, StorageBackend};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Mutex;
use transfer::{Connections, TransferManager, TransferRequest};

/// A saved connection in the site manager. Passwords are not stored here — they
/// live in the OS keychain (keyed by `id`) when "save password" is enabled.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Site {
    id: String,
    name: String,
    /// "sftp" | "ftp" | "ftps"
    protocol: String,
    host: String,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    username: String,
    /// How to authenticate: "normal" (save password in the keychain), "ask"
    /// (prompt each connect), "anonymous", or "1password" (resolve `op_reference`
    /// via the 1Password CLI at connect time).
    #[serde(default = "default_logon_type")]
    logon_type: String,
    /// 1Password secret reference (`op://vault/item/field`) resolved at connect
    /// time when `logon_type` is "1password". A pointer, not a secret — safe to
    /// store in the site file.
    #[serde(default)]
    op_reference: String,
    /// Path to a private key file, used when `logon_type` is "key" (SFTP). A
    /// pointer, not a secret — the optional passphrase lives in the keychain.
    #[serde(default)]
    key_path: String,
    /// FTP TLS mode (plain | explicit_optional | explicit | implicit). Empty for
    /// non-FTP protocols.
    #[serde(default)]
    encryption: String,
    /// FTP data-connection mode: passive (default, NAT-friendly) or active.
    #[serde(default = "default_true")]
    passive: bool,
    /// Cloud-backend (OpenDAL) settings — non-secret config keys only (bucket,
    /// region, endpoint, …). Secret keys live in the OS keychain, like
    /// passwords. Empty for FTP/SFTP sites.
    #[serde(default)]
    config: std::collections::HashMap<String, String>,
    /// Directory to open in the local pane on connect (blank = leave as-is).
    #[serde(default)]
    local_dir: String,
    /// Directory to open in the remote pane on connect (blank = server default).
    #[serde(default)]
    remote_dir: String,
    /// Mirror local/remote navigation relative to the two directories above.
    #[serde(default)]
    sync_browsing: bool,
}

fn default_logon_type() -> String {
    "ask".to_string()
}

fn default_true() -> bool {
    true
}

/// App-wide state: every live remote connection (keyed by id — one per tab)
/// plus the transfer engine that streams between them and the local filesystem.
struct AppState {
    connections: Connections,
    next_id: AtomicU32,
    transfers: TransferManager,
    /// Cancel flags for running [`list_tree`] walks, keyed by the caller's
    /// walk id — set via [`cancel_tree`] when a folder transfer is abandoned.
    tree_cancels: StdMutex<HashMap<u64, Arc<AtomicBool>>>,
    /// Items claimed from archive-manager drags (see [`drops`]).
    drops: Arc<drops::DropStage>,
}

/// Result of opening a connection: its id (the tab/connection handle) and the
/// directory to open.
#[derive(Serialize)]
struct ConnectResult {
    id: u32,
    home: String,
}

/// Register a new connection and return its handle.
async fn add_connection(
    state: &AppState,
    backend: Arc<dyn StorageBackend>,
    home: String,
) -> ConnectResult {
    let id = state.next_id.fetch_add(1, Ordering::Relaxed);
    state.connections.lock().await.insert(id, backend);
    ConnectResult { id, home }
}

/// Clone the remote backend for connection `id`, or error if it's gone.
async fn remote_backend(state: &AppState, id: u32) -> BackendResult<Arc<dyn StorageBackend>> {
    state
        .connections
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or(BackendError::NotConnected)
}

/// Replace the final segment of a POSIX path (for remote rename in place).
fn posix_with_name(path: &str, name: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => format!("/{name}"),
        Some(i) => format!("{}/{}", &trimmed[..i], name),
    }
}

/// Outcome of an SFTP connect: either a live connection (`id`/`home`) or, when
/// the server's host key has *changed* since it was first trusted, a
/// `hostKeyPrompt` for the frontend to confirm before retrying (mirrors the FTPS
/// `certPrompt` flow).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SftpConnectOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    host_key_prompt: Option<HostKeyInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    home: Option<String>,
}

/// Open an SFTP connection as a new remote. On a changed host key, returns
/// `{ hostKeyPrompt }` instead of connecting, so the UI can ask the user to
/// re-trust it (via `trust_host_key`) and retry.
#[tauri::command]
async fn connect_sftp(
    state: State<'_, AppState>,
    config: SftpConfig,
) -> BackendResult<SftpConnectOutcome> {
    let capture: HostKeyCapture = Arc::new(std::sync::Mutex::new(None));
    match SftpBackend::connect(&config, capture.clone()).await {
        Ok(backend) => {
            let home = backend
                .canonicalize(".")
                .await
                .unwrap_or_else(|_| "/".to_string());
            let result = add_connection(&state, Arc::new(backend), home).await;
            Ok(SftpConnectOutcome {
                host_key_prompt: None,
                id: Some(result.id),
                home: Some(result.home),
            })
        }
        Err(e) => {
            // A changed host key was captured during the handshake → prompt
            // instead of surfacing a raw rejection error.
            let captured = capture.lock().ok().and_then(|mut s| s.take());
            match captured {
                Some(info) => Ok(SftpConnectOutcome {
                    host_key_prompt: Some(info),
                    id: None,
                    home: None,
                }),
                None => Err(e),
            }
        }
    }
}

/// Trust a (new/changed) SSH host key by fingerprint, after the user accepts the
/// prompt. The next connect to `host:port` accepts this key.
#[tauri::command]
fn trust_host_key(host: String, port: u16, fingerprint: String) {
    backend::sftp::trust_host_key(&host, port, &fingerprint);
}

/// Outcome of an FTP connect: either a live connection (`id`/`home`) or, when
/// the FTPS server presents an untrusted certificate, a `certPrompt` for the
/// frontend to confirm before retrying.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FtpConnectOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    cert_prompt: Option<CertInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    home: Option<String>,
}

/// Open an FTP/FTPS connection as a new remote. On an untrusted FTPS cert,
/// returns `{ certPrompt }` instead of connecting, so the UI can ask the user to
/// trust it (via `trust_cert`) and retry.
#[tauri::command]
async fn connect_ftp(
    state: State<'_, AppState>,
    config: FtpConfig,
) -> BackendResult<FtpConnectOutcome> {
    let capture: CertCapture = Arc::new(std::sync::Mutex::new(None));
    match FtpBackend::connect(&config, capture.clone()).await {
        Ok((backend, home)) => {
            let result = add_connection(&state, Arc::new(backend), home).await;
            Ok(FtpConnectOutcome {
                cert_prompt: None,
                id: Some(result.id),
                home: Some(result.home),
            })
        }
        Err(e) => {
            // An untrusted cert was captured during the handshake → prompt
            // instead of surfacing a raw TLS error.
            let captured = capture.lock().ok().and_then(|mut s| s.take());
            match captured {
                Some(info) => Ok(FtpConnectOutcome {
                    cert_prompt: Some(info),
                    id: None,
                    home: None,
                }),
                None => Err(e),
            }
        }
    }
}

/// Trust an FTPS server certificate by fingerprint (after the user accepts the
/// trust prompt). The next connect to `host:port` accepts this exact cert.
#[tauri::command]
fn trust_cert(host: String, port: u16, fingerprint: String) {
    backend::ftp::trust_certificate(&host, port, &fingerprint);
}

/// Open a cloud connection (any OpenDAL service: S3, B2, WebDAV, …) as a new
/// remote. `service` is the OpenDAL scheme and `config` its key/value settings;
/// both come straight from the frontend's per-service connect form.
#[tauri::command]
async fn connect_opendal(
    state: State<'_, AppState>,
    service: String,
    config: std::collections::HashMap<String, String>,
) -> BackendResult<ConnectResult> {
    let (backend, home) = OpendalBackend::connect(&service, config).await?;
    Ok(add_connection(&state, Arc::new(backend), home).await)
}

#[tauri::command]
async fn disconnect(state: State<'_, AppState>, id: u32) -> BackendResult<()> {
    state.connections.lock().await.remove(&id);
    Ok(())
}

#[tauri::command]
async fn list_remote(
    state: State<'_, AppState>,
    id: u32,
    path: String,
) -> BackendResult<Vec<Entry>> {
    let backend = remote_backend(&state, id).await?;
    backend.list(&path).await
}

#[tauri::command]
async fn list_local(path: String) -> BackendResult<Vec<Entry>> {
    LocalBackend.list(&path).await
}

/// One node in a recursive directory walk. `rel` is the path relative to the
/// walked root (POSIX-style), used to recreate the tree on the destination.
#[derive(Clone, Serialize)]
struct TreeEntry {
    path: String,
    rel: String,
    kind: EntryKind,
    size: u64,
    modified: Option<u64>,
}

/// Upper bound on entries emitted by a single [`list_tree`] walk. Guards
/// against a pathological or malicious remote tree (e.g. one that lists
/// endlessly) keeping the walk running forever. Generous enough for any
/// realistic folder; beyond it, the user is asked to transfer subfolders
/// instead.
const MAX_TREE_ENTRIES: usize = 200_000;

/// One message on the [`list_tree`] streaming channel: a batch of entries from
/// one directory listing, the end of the walk, or a fatal error. Everything
/// (errors included) arrives on the channel so the caller consumes one ordered
/// stream and can start transfers from early batches while the walk continues.
#[derive(Clone, Serialize)]
#[serde(tag = "event", rename_all = "lowercase")]
enum TreeMsg {
    Batch { entries: Vec<TreeEntry> },
    Done,
    Error { message: String },
}

/// Recursively list everything under `path` (for folder transfers), streaming
/// one batch per listed directory over `on_batch`. Directories are emitted
/// before their contents so the caller can create them parent-first; symlinks
/// are skipped to avoid cycles. [`cancel_tree`] with the same `walk_id` stops
/// the walk early (the user abandoned the transfer).
#[tauri::command]
async fn list_tree(
    state: State<'_, AppState>,
    side: String,
    id: u32,
    path: String,
    walk_id: u64,
    on_batch: tauri::ipc::Channel<TreeMsg>,
) -> Result<(), ()> {
    let cancelled = Arc::new(AtomicBool::new(false));
    state
        .tree_cancels
        .lock()
        .unwrap()
        .insert(walk_id, cancelled.clone());
    let result = walk_tree(&state, side, id, path, &cancelled, &on_batch).await;
    state.tree_cancels.lock().unwrap().remove(&walk_id);
    let _ = on_batch.send(match result {
        Ok(()) => TreeMsg::Done,
        Err(e) => TreeMsg::Error {
            message: e.to_string(),
        },
    });
    Ok(())
}

/// How many directory listings a tree walk keeps in flight. A listing is
/// several round-trips, so overlapping them is the difference between seconds
/// and a minute on big trees. SFTP multiplexes them over one session; local
/// and cloud parallelize naturally; FTP serializes on its control-connection
/// mutex either way, so it's simply unaffected.
const WALK_CONCURRENCY: usize = 8;

async fn walk_tree(
    state: &AppState,
    side: String,
    id: u32,
    path: String,
    cancelled: &AtomicBool,
    on_batch: &tauri::ipc::Channel<TreeMsg>,
) -> BackendResult<()> {
    let backend: Arc<dyn StorageBackend> = if side == "local" {
        Arc::new(LocalBackend)
    } else {
        remote_backend(state, id).await?
    };
    let mut total = 0usize;
    // Directories waiting to be listed, plus listings in flight. A directory
    // is only queued after its own entry went out in its parent's batch, so
    // the ordered channel still delivers a parent before its children's
    // contents — the invariant folder transfers rely on for mkdir order.
    let mut pending = vec![(path, String::new())];
    let mut in_flight = tokio::task::JoinSet::new();
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(()); // dropping the JoinSet aborts in-flight listings
        }
        while in_flight.len() < WALK_CONCURRENCY {
            let Some((dir, rel)) = pending.pop() else { break };
            let b = backend.clone();
            in_flight.spawn(async move { (rel, b.list(&dir).await) });
        }
        let Some(joined) = in_flight.join_next().await else { break };
        let (rel, listed) = joined.map_err(|e| BackendError::Other(e.to_string()))?;
        let entries = listed?;
        let mut batch = Vec::new();
        for e in entries {
            // Skip entries whose name isn't a safe single component: a remote
            // name containing a path separator or ".." would poison the relative
            // path and let a folder download escape its destination directory.
            if safe_component(&e.name).is_err() {
                continue;
            }
            if total >= MAX_TREE_ENTRIES {
                return Err(BackendError::Other(format!(
                    "folder has more than {MAX_TREE_ENTRIES} items — transfer subfolders instead"
                )));
            }
            total += 1;
            let child_rel = if rel.is_empty() {
                e.name.clone()
            } else {
                format!("{}/{}", rel, e.name)
            };
            match e.kind {
                EntryKind::Dir => {
                    batch.push(TreeEntry {
                        path: e.path.clone(),
                        rel: child_rel.clone(),
                        kind: e.kind,
                        size: 0,
                        modified: None,
                    });
                    pending.push((e.path, child_rel));
                }
                EntryKind::File => batch.push(TreeEntry {
                    path: e.path,
                    rel: child_rel,
                    kind: e.kind,
                    size: e.size,
                    modified: e.modified,
                }),
                EntryKind::Symlink => {}
            }
        }
        if !batch.is_empty() {
            on_batch
                .send(TreeMsg::Batch { entries: batch })
                .map_err(|e| BackendError::Other(e.to_string()))?;
        }
    }
    Ok(())
}

/// Stop a running [`list_tree`] walk. Unknown ids (already finished) are a
/// no-op.
#[tauri::command]
fn cancel_tree(state: State<'_, AppState>, walk_id: u64) {
    if let Some(flag) = state.tree_cancels.lock().unwrap().get(&walk_id) {
        flag.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
fn local_home() -> String {
    dirs::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_string())
}

#[tauri::command]
fn local_parent(path: String) -> Option<String> {
    std::path::Path::new(&path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
}

/// A top-level node of the local directory tree.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct LocalRoot {
    path: String,
    name: String,
}

impl LocalRoot {
    fn new(path: &std::path::Path, name: impl Into<String>) -> Self {
        Self {
            path: path.to_string_lossy().into_owned(),
            name: name.into(),
        }
    }
}

/// The visible sub-directories of `parent`, sorted by name. A missing or
/// unreadable parent gives none. Symlinks to directories count (macOS lists
/// some volumes that way).
#[cfg_attr(windows, allow(dead_code))]
fn subdirs(parent: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(read) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = read
        .filter_map(|e| e.ok())
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// A readable name for a folder in `~/Library/CloudStorage`, which macOS names
/// `<Provider>-<account>`: "GoogleDrive-me@example.com" becomes
/// "Google Drive (me@example.com)".
#[cfg_attr(windows, allow(dead_code))]
fn cloud_storage_label(folder: &str) -> String {
    let (provider, account) = match folder.split_once('-') {
        Some((p, a)) => (p, a.trim()),
        None => (folder, ""),
    };
    let provider = match provider {
        "GoogleDrive" => "Google Drive",
        "OneDrive" => "OneDrive",
        "Dropbox" => "Dropbox",
        "Box" => "Box",
        "ProtonDrive" => "Proton Drive",
        other => other,
    };
    if account.is_empty() {
        provider.to_string()
    } else {
        format!("{provider} ({account})")
    }
}

/// Root nodes for the local directory tree: drive letters on Windows; on
/// macOS and Linux the home folder, `/`, and whatever is mounted — cloud
/// storage folders (Google Drive, OneDrive, iCloud Drive…) and volumes — since
/// those sit at paths nobody would think to browse to.
#[tauri::command]
fn local_roots() -> Vec<LocalRoot> {
    #[cfg(windows)]
    {
        (b'A'..=b'Z')
            .filter_map(|c| {
                let drive = format!("{}:\\", c as char);
                std::path::Path::new(&drive)
                    .exists()
                    .then(|| LocalRoot::new(std::path::Path::new(&drive), format!("{}:", c as char)))
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        use std::path::Path;
        let name_of = |p: &Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let mut roots = Vec::new();
        let home = dirs::home_dir();
        if let Some(home) = &home {
            roots.push(LocalRoot::new(home, "Home"));
        }
        roots.push(LocalRoot::new(Path::new("/"), "/"));
        if cfg!(target_os = "macos") {
            if let Some(home) = &home {
                let icloud = home.join("Library/Mobile Documents/com~apple~CloudDocs");
                if icloud.is_dir() {
                    roots.push(LocalRoot::new(&icloud, "iCloud Drive"));
                }
                for dir in subdirs(&home.join("Library/CloudStorage")) {
                    let label = cloud_storage_label(&name_of(&dir));
                    roots.push(LocalRoot::new(&dir, label));
                }
            }
            for dir in subdirs(Path::new("/Volumes")) {
                // The startup disk appears in /Volumes as a link back to "/".
                if std::fs::canonicalize(&dir).is_ok_and(|p| p == Path::new("/")) {
                    continue;
                }
                roots.push(LocalRoot::new(&dir, name_of(&dir)));
            }
        } else {
            let user = home.as_deref().map(name_of).unwrap_or_default();
            let mut parents = vec![Path::new("/mnt").to_path_buf()];
            if !user.is_empty() {
                parents.insert(0, Path::new("/media").join(&user));
                parents.insert(0, Path::new("/run/media").join(&user));
            }
            for parent in parents {
                for dir in subdirs(&parent) {
                    roots.push(LocalRoot::new(&dir, name_of(&dir)));
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        roots.retain(|r| seen.insert(r.path.clone()));
        roots
    }
}

/// Queue a file transfer between the panes; returns the new transfer id.
/// Progress is reported asynchronously via the `transfer://update` event.
#[tauri::command]
fn enqueue_transfer(state: State<'_, AppState>, request: TransferRequest) -> u64 {
    state.transfers.enqueue(request)
}

/// Cancel a queued or in-flight transfer by id.
#[tauri::command]
fn cancel_transfer(state: State<'_, AppState>, id: u64) {
    state.transfers.cancel(id);
}

/// Set the transfer concurrency limits: max simultaneous non-SFTP transfers,
/// per-direction caps (0 = unlimited), and the SFTP pool size (SFTP multiplexes
/// one session, so it runs on its own — usually wider — limit). Applied to
/// newly-started transfers.
#[tauri::command]
fn set_transfer_limits(state: State<'_, AppState>, max: usize, downloads: usize, uploads: usize, sftp: usize) {
    state.transfers.set_limits(max, downloads, uploads, sftp);
}

/// A dropped item: an ordinary local entry, plus whether it was dragged out of
/// an archive manager and now lives in our staging folder (see [`drops`]).
#[derive(Serialize)]
struct DroppedEntry {
    #[serde(flatten)]
    entry: Entry,
    staged: bool,
}

/// Describe local paths dropped onto the window from the OS file manager.
/// Native drag-drop hands the frontend real paths (not file contents), so each
/// one becomes an ordinary local entry and rides the transfer engine like a
/// file picked in the local pane — streaming, progress, resume, cancel.
/// Paths that can't be read (or have no file name, like a drive root) are
/// skipped rather than failing the whole drop. An item dragged out of an
/// archive manager is described where it was moved to when the drop landed
/// (see [`drops`]), since its original path is already gone, and is marked
/// `staged` so the frontend can tell it from a file that has a home on disk.
#[tauri::command]
async fn stat_local(state: State<'_, AppState>, paths: Vec<String>) -> Result<Vec<DroppedEntry>, ()> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let claimed = state.drops.resolve(&path);
        let staged = claimed.is_some();
        let path = claimed.unwrap_or(path);
        let p = std::path::Path::new(&path);
        let Some(name) = p.file_name() else { continue };
        // Follows symlinks: a dropped link transfers what it points at.
        let Ok(meta) = tokio::fs::metadata(p).await else {
            continue;
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        out.push(DroppedEntry {
            entry: Entry {
                name: name.to_string_lossy().into_owned(),
                kind: if meta.is_dir() {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                },
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified,
                path,
            },
            staged,
        });
    }
    Ok(out)
}

// ---- File operations: local ----

#[tauri::command]
async fn local_mkdir(parent: String, name: String) -> BackendResult<()> {
    safe_component(&name)?;
    let path = std::path::Path::new(&parent).join(&name);
    LocalBackend.mkdir(&path.to_string_lossy()).await
}

#[tauri::command]
async fn local_remove(path: String, dir: bool) -> BackendResult<()> {
    LocalBackend.remove(&path, dir).await
}

#[tauri::command]
async fn local_rename(from: String, name: String) -> BackendResult<()> {
    safe_component(&name)?;
    let to = std::path::Path::new(&from).with_file_name(&name);
    LocalBackend.rename(&from, &to.to_string_lossy()).await
}

// ---- File operations: remote ----

#[tauri::command]
async fn remote_mkdir(
    state: State<'_, AppState>,
    id: u32,
    parent: String,
    name: String,
) -> BackendResult<()> {
    safe_component(&name)?;
    let backend = remote_backend(&state, id).await?;
    let path = format!("{}/{}", parent.trim_end_matches('/'), name);
    backend.mkdir(&path).await
}

/// Create a batch of directories in one call, so the backend can pipeline the
/// requests (SFTP multiplexes them over one session; cloud parallelizes HTTP)
/// instead of paying an IPC + network round-trip per directory. `dirs` is
/// (parent, name) pairs; returns per-dir `true` when the directory was
/// actually created (`false` usually means it already existed). The batch may
/// run concurrently, so callers send one tree level per call — parents in an
/// earlier call than their children.
#[tauri::command]
async fn mkdir_many(
    state: State<'_, AppState>,
    id: u32,
    side: String,
    dirs: Vec<(String, String)>,
) -> BackendResult<Vec<bool>> {
    for (_, name) in &dirs {
        safe_component(name)?;
    }
    let (backend, paths): (Arc<dyn StorageBackend>, Vec<String>) = if side == "remote" {
        let paths = dirs
            .iter()
            .map(|(parent, name)| format!("{}/{}", parent.trim_end_matches('/'), name))
            .collect();
        (remote_backend(&state, id).await?, paths)
    } else {
        let paths = dirs
            .iter()
            .map(|(parent, name)| {
                std::path::Path::new(parent)
                    .join(name)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        (Arc::new(LocalBackend), paths)
    };
    Ok(backend.mkdir_many(&paths).await)
}

#[tauri::command]
async fn remote_remove(
    state: State<'_, AppState>,
    id: u32,
    path: String,
    dir: bool,
) -> BackendResult<()> {
    let backend = remote_backend(&state, id).await?;
    backend.remove(&path, dir).await
}

#[tauri::command]
async fn remote_rename(
    state: State<'_, AppState>,
    id: u32,
    from: String,
    name: String,
) -> BackendResult<()> {
    safe_component(&name)?;
    let backend = remote_backend(&state, id).await?;
    backend.rename(&from, &posix_with_name(&from, &name)).await
}

// ---- Site manager: persistence (JSON config file) ----

fn sites_file() -> BackendResult<std::path::PathBuf> {
    let dir = backend::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("sites.json");
    // One-time migration: the earliest builds stored sites.json in Tauri's
    // identifier folder, which was the placeholder `app.packetboat.desktop`
    // (a literal historical path — unaffected by later identifier changes). If
    // the new file doesn't exist yet but that old one does, carry it over.
    if !path.exists() {
        if let Some(old) =
            dirs::config_dir().map(|d| d.join("app.packetboat.desktop").join("sites.json"))
        {
            if old.exists() {
                let _ = std::fs::copy(&old, &path);
            }
        }
    }
    Ok(path)
}

#[tauri::command]
fn sites_load() -> BackendResult<Vec<Site>> {
    let path = sites_file()?;
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Ok(Vec::new()), // no file yet (first run)
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    match serde_json::from_slice::<Vec<Site>>(&bytes) {
        Ok(sites) => Ok(sites),
        // A corrupt or half-written file must NOT be silently discarded: the
        // next save would overwrite the only copy. Back it up (timestamped, so
        // repeated attempts don't clobber an earlier backup) and report it, so
        // the user knows their data was preserved.
        Err(e) => {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let backup = path.with_file_name(format!("sites.json.corrupt-{stamp}.bak"));
            let _ = std::fs::rename(&path, &backup);
            Err(BackendError::Other(format!(
                "Your saved sites file couldn't be read ({e}). A backup was saved to {} so nothing is lost; starting with an empty list.",
                backup.display()
            )))
        }
    }
}

#[tauri::command]
fn sites_save(sites: Vec<Site>) -> BackendResult<()> {
    let path = sites_file()?;
    let json = serde_json::to_vec_pretty(&sites).map_err(|e| BackendError::Other(e.to_string()))?;
    // Write to a temp file then atomically rename over the target, so a crash
    // partway through can't truncate or corrupt the existing sites file.
    let tmp = path.with_file_name("sites.json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

// ---- Site manager: passwords (OS keychain) ----

#[tauri::command]
fn secret_set(id: String, password: String) -> BackendResult<()> {
    keyring::Entry::new("packetboat", &id)
        .and_then(|entry| entry.set_password(&password))
        .map_err(|e| BackendError::Other(e.to_string()))
}

#[tauri::command]
fn secret_get(id: String) -> Option<String> {
    keyring::Entry::new("packetboat", &id)
        .ok()?
        .get_password()
        .ok()
}

#[tauri::command]
fn secret_delete(id: String) -> BackendResult<()> {
    if let Ok(entry) = keyring::Entry::new("packetboat", &id) {
        let _ = entry.delete_credential();
    }
    Ok(())
}

/// The app version (from Cargo.toml), shown in the title bar.
#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Whether this is a development build. The frontend keeps the WebView's
/// right-click menu (and devtools) in dev but suppresses it in production.
#[tauri::command]
fn is_dev() -> bool {
    cfg!(debug_assertions)
}

/// Show a desktop notification (transfer-complete / failure summaries). Called
/// by the frontend when the transfer queue drains while the app is in the
/// background. `tab` is the connection id to focus when the whole run belonged to
/// one connection (so a click can jump to that tab); `None` when it spanned
/// several tabs or none.
#[tauri::command]
fn notify(app: AppHandle, title: String, body: String, tab: Option<u32>) {
    // Windows: send a branded toast (Packetboat name + icon) under our own
    // AppUserModelID, which works in dev too, and brings the window forward when
    // clicked. Fall through to the plugin if it fails. Other platforms use the
    // plugin directly (the OS focuses the app on click on its own).
    #[cfg(windows)]
    {
        let app_click = app.clone();
        if toast::show(&title, &body, move || {
            activate_from_notification(&app_click, tab)
        })
        .is_ok()
        {
            return;
        }
    }
    let _ = tab;
    use tauri_plugin_notification::NotificationExt;
    let _ = app.notification().builder().title(title).body(body).show();
}

/// Bring the main window forward when a notification is clicked, and — if the
/// finished run was for a single connection — ask the frontend to switch to that
/// tab. Runs the window/emit work on the main thread (the toast callback fires on
/// a WinRT thread).
#[allow(dead_code)] // only wired from the Windows toast path
fn activate_from_notification(app: &AppHandle, tab: Option<u32>) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        show_main_window(&handle);
        if let Some(id) = tab {
            let _ = handle.emit("notification://activate", id);
        }
    });
}

/// Read a UTF-8 text file (used to import a user-picked FileZilla site export).
#[tauri::command]
fn read_text_file(path: String) -> BackendResult<String> {
    std::fs::read_to_string(&path).map_err(|e| BackendError::Other(e.to_string()))
}

/// Write a UTF-8 text file (used to export sites to a user-chosen path).
#[tauri::command]
fn write_text_file(path: String, contents: String) -> BackendResult<()> {
    std::fs::write(&path, contents).map_err(|e| BackendError::Other(e.to_string()))
}

/// Build an `op` (1Password CLI) command, suppressing the console window that
/// would otherwise flash on Windows when a GUI app spawns a console process.
fn op_command() -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new("op");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Whether the 1Password CLI (`op`) is available on PATH (so the Site Manager
/// can warn upfront when the "1Password" logon type won't work).
#[tauri::command]
fn op_available() -> bool {
    op_command()
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Resolve a 1Password secret reference (`op://vault/item/field`) to its value
/// via the user's `op` CLI. The reference is a pointer (safe to store); the
/// resolved value is returned for immediate use and never logged or persisted.
/// Strip the surrounding quotes/whitespace 1Password's "Copy Secret Reference"
/// adds, and verify the result is an `op://` reference. Returns the cleaned
/// reference ready for `op read`, or a friendly error.
fn normalize_op_reference(reference: &str) -> Result<&str, String> {
    let reference = reference
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'')
        .trim();
    if reference.starts_with("op://") {
        Ok(reference)
    } else {
        Err("Enter a 1Password reference like op://Vault/Item/password.".into())
    }
}

#[tauri::command]
fn resolve_op_reference(reference: String) -> Result<String, String> {
    let reference = normalize_op_reference(&reference)?;
    let output = op_command()
        .arg("read")
        .arg(reference)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "1Password CLI (op) isn't installed or isn't on your PATH.".to_string()
            } else {
                format!("Couldn't run the 1Password CLI: {e}")
            }
        })?;
    if output.status.success() {
        // `op read` appends a trailing newline; strip only newlines (a password
        // could legitimately end in other whitespace).
        let value = String::from_utf8_lossy(&output.stdout);
        Ok(value.trim_end_matches(['\r', '\n']).to_string())
    } else {
        Err(friendly_op_error(&String::from_utf8_lossy(&output.stderr)))
    }
}

/// Turn `op`'s stderr into a short message. The not-installed / not-signed-in
/// cases get actionable rewording; everything else surfaces `op`'s own message
/// (it names the exact problem — bad vault/item/section/field), which is far more
/// useful for fixing a reference than a generic "not found".
fn friendly_op_error(stderr: &str) -> String {
    let s = stderr.trim();
    let low = s.to_lowercase();
    if low.contains("not currently signed in")
        || low.contains("no account")
        || low.contains("account is not signed in")
        || low.contains("sign in")
        || low.contains("authorization")
    {
        "Not signed in to 1Password. Unlock the 1Password app (or run `op signin`) and try again."
            .into()
    } else if s.is_empty() {
        "1Password couldn't resolve that reference.".into()
    } else {
        format!("1Password: {}", clean_op_line(s.lines().next().unwrap_or(s)))
    }
}

/// Strip `op`'s `[ERROR] YYYY/MM/DD HH:MM:SS` log prefix from a line, leaving the
/// human-readable message.
fn clean_op_line(line: &str) -> &str {
    let mut s = line.trim();
    if s.starts_with('[') {
        if let Some(i) = s.find("] ") {
            s = s[i + 2..].trim_start();
        }
    }
    // Drop a leading date + time token pair (e.g. "2026/07/01 12:00:00 ").
    let mut it = s.splitn(3, ' ');
    if let (Some(a), Some(b), Some(rest)) = (it.next(), it.next(), it.next()) {
        if a.contains('/') && b.contains(':') {
            return rest.trim_start();
        }
    }
    s
}

/// An available update, surfaced to the frontend's "update available" prompt.
#[derive(Serialize)]
struct UpdateInfo {
    version: String,
    notes: Option<String>,
}

/// Check the configured update endpoint. Returns `Some` when a newer signed
/// release is available, `None` when up to date. Errors (no updater config in
/// dev, offline) are returned as strings and treated as "no update" by the UI.
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| e.to_string())?;
    match updater.check().await.map_err(|e| e.to_string())? {
        Some(update) => Ok(Some(UpdateInfo {
            version: update.version.clone(),
            notes: update.body.clone(),
        })),
        None => Ok(None),
    }
}

/// Download and install the available update, then restart into it. Re-checks so
/// it needs no shared state between commands.
#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| e.to_string())?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Ok(()); // nothing to install
    };
    update
        .download_and_install(|_chunk, _total| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    // `restart()` diverges (returns `!`) — process relaunches into the update.
    app.restart()
}

/// Whether closing the window hides it to the system tray instead of quitting.
/// Set from the frontend setting via [`set_close_to_tray`] and read in the
/// window's close handler. A module-level flag so the close closure can read it
/// without threading app state through.
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(true);

/// Update the close-to-tray preference (called by the frontend on startup and
/// whenever the Settings toggle changes).
#[tauri::command]
fn set_close_to_tray(enabled: bool) {
    CLOSE_TO_TRAY.store(enabled, Ordering::Relaxed);
}

/// Show, unminimize, and focus the main window (tray "Open" / left-click).
fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Build the system tray icon and its menu (Open / Quit).
fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    use tauri::menu::MenuBuilder;
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/32x32.png"))?;
    let menu = MenuBuilder::new(app)
        .text("open", "Open Packetboat")
        .separator()
        .text("quit", "Quit")
        .build()?;

    TrayIconBuilder::with_id("packetboat_tray")
        .icon(icon)
        .tooltip("Packetboat")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            // Left-click the tray icon to restore the window.
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// Event telling the frontend a connection's link went dead (or came back),
/// so the tab can say so before the user's next action runs into it.
const CONN_EVENT: &str = "connection://state";

/// How often the watcher asks each backend whether its link is still up.
const LINK_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long one backend gets to answer. The check is meant to be instant, but
/// SFTP's waits on the session lock, which a reconnect holds for the whole
/// connection attempt — without a bound, one unreachable server would stall
/// the checks for every other tab.
const LINK_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Clone, Serialize)]
struct ConnState {
    id: u32,
    lost: bool,
}

/// Poll every live connection's [`StorageBackend::link_lost`] and emit
/// [`CONN_EVENT`] when the answer changes. The check is passive (no network
/// traffic): SFTP reports what its keepalives already found out. A dead link
/// is still reconnected lazily by the next operation, which flips it back.
fn spawn_link_watcher(app: AppHandle, connections: Connections) {
    tauri::async_runtime::spawn(async move {
        let mut lost: std::collections::HashSet<u32> = std::collections::HashSet::new();
        loop {
            tokio::time::sleep(LINK_POLL).await;
            let live: Vec<(u32, Arc<dyn StorageBackend>)> = connections
                .lock()
                .await
                .iter()
                .map(|(id, b)| (*id, b.clone()))
                .collect();
            lost.retain(|id| live.iter().any(|(i, _)| i == id));
            for (id, backend) in live {
                // No answer in time (mid-reconnect): leave this one as it was.
                let Ok(is_lost) =
                    tokio::time::timeout(LINK_CHECK_TIMEOUT, backend.link_lost()).await
                else {
                    continue;
                };
                if is_lost == lost.contains(&id) {
                    continue;
                }
                if is_lost {
                    lost.insert(id);
                } else {
                    lost.remove(&id);
                }
                let _ = app.emit(CONN_EVENT, ConnState { id, lost: is_lost });
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();
    // Single instance must be registered first: a second launch focuses (and
    // un-hides from the tray) the already-running window instead of opening
    // another copy. The new process exits immediately.
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Persist window size/position/maximized across launches. VISIBLE is
        // excluded so close-to-tray's hide() doesn't persist a "hidden" state
        // and launch the app invisibly next time. (The plugin stores its file in
        // the Tauri identifier folder, not the Packetboat config dir.)
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        & !tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        )
        .setup(|app| {
            let connections: Connections = Arc::new(Mutex::new(HashMap::new()));
            let transfers = TransferManager::start(app.handle().clone(), connections.clone());
            spawn_link_watcher(app.handle().clone(), connections.clone());
            // Staged archive drops from a run that didn't exit cleanly. Off the
            // main thread: there may be a lot to delete.
            let drops = Arc::new(drops::DropStage::new());
            {
                let drops = drops.clone();
                std::thread::spawn(move || drops.sweep_stale());
            }
            app.manage(AppState {
                connections,
                next_id: AtomicU32::new(1),
                transfers,
                tree_cancels: StdMutex::new(HashMap::new()),
                drops: drops.clone(),
            });
            // Register our Windows toast identity (name + icon) up front so the
            // first notification already attributes to Packetboat.
            #[cfg(windows)]
            toast::prepare();
            // Best-effort: a tray failure must not abort setup, or the window
            // (which starts hidden) would never be shown below.
            if let Err(e) = setup_tray(app.handle()) {
                eprintln!("tray setup failed: {e}");
            }
            // Close-to-tray: when the setting is on, the window's X button hides
            // to the tray instead of quitting. Window geometry is persisted by
            // the window-state plugin above.
            if let Some(window) = app.get_webview_window("main") {
                let win = window.clone();
                window.on_window_event(move |event| match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        if CLOSE_TO_TRAY.load(Ordering::Relaxed) {
                            api.prevent_close();
                            let _ = win.hide();
                        }
                    }
                    // Files dragged out of an archive manager are deleted by
                    // it moments after the drop: take them over right here,
                    // before the frontend even hears of the drop.
                    tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) => {
                        drops.claim(paths);
                    }
                    _ => {}
                });
                // The window starts hidden (visible:false in tauri.conf.json) so
                // the window-state plugin can restore its saved geometry first;
                // reveal it now that geometry is set, avoiding the default-size →
                // restored-size resize flash. The dark backgroundColor covers the
                // moment before the webview paints, so there's no white flash.
                let _ = window.show();
                let _ = window.set_focus();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            connect_sftp,
            connect_ftp,
            trust_cert,
            trust_host_key,
            connect_opendal,
            list_tree,
            cancel_tree,
            disconnect,
            list_remote,
            list_local,
            local_home,
            local_parent,
            local_roots,
            enqueue_transfer,
            cancel_transfer,
            set_transfer_limits,
            stat_local,
            local_mkdir,
            local_remove,
            local_rename,
            mkdir_many,
            remote_mkdir,
            remote_remove,
            remote_rename,
            sites_load,
            sites_save,
            app_version,
            is_dev,
            notify,
            read_text_file,
            write_text_file,
            op_available,
            resolve_op_reference,
            check_update,
            install_update,
            set_close_to_tray,
            secret_set,
            secret_get,
            secret_delete,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, event| {
            // Staged archive drops only live as long as the run that took them.
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    state.drops.clear();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_storage_label_names_the_provider_and_account() {
        assert_eq!(
            cloud_storage_label("GoogleDrive-me@example.com"),
            "Google Drive (me@example.com)"
        );
        assert_eq!(cloud_storage_label("OneDrive-Personal"), "OneDrive (Personal)");
        assert_eq!(cloud_storage_label("Dropbox"), "Dropbox");
        assert_eq!(cloud_storage_label("Acme-team-a"), "Acme (team-a)");
    }

    #[test]
    fn subdirs_lists_visible_directories_in_order() {
        let base = std::env::temp_dir().join(format!("packetboat-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for dir in ["Zeta", "Alpha", ".hidden"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        std::fs::write(base.join("file.txt"), b"x").unwrap();
        let names: Vec<String> = subdirs(&base)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["Alpha", "Zeta"]);
        assert!(subdirs(&base.join("missing")).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn op_reference_strips_1password_quotes_and_whitespace() {
        // 1Password's "Copy Secret Reference" wraps the value in quotes.
        assert_eq!(
            normalize_op_reference("\"op://Private/Item/password\"").unwrap(),
            "op://Private/Item/password"
        );
        assert_eq!(
            normalize_op_reference("'op://Vault/Item/field'").unwrap(),
            "op://Vault/Item/field"
        );
        assert_eq!(
            normalize_op_reference("   op://Vault/Item/password  ").unwrap(),
            "op://Vault/Item/password"
        );
        // Internal spaces (vault/item/section names) are preserved.
        assert_eq!(
            normalize_op_reference("\"op://Development/Shock Hosting/cPanel User/password\"").unwrap(),
            "op://Development/Shock Hosting/cPanel User/password"
        );
    }

    #[test]
    fn op_reference_rejects_non_op_input() {
        assert!(normalize_op_reference("just a password").is_err());
        assert!(normalize_op_reference("https://example.com").is_err());
        assert!(normalize_op_reference("").is_err());
    }

    #[test]
    fn clean_op_line_strips_error_and_timestamp_prefix() {
        assert_eq!(
            clean_op_line("[ERROR] 2026/07/01 12:00:00 \"op://x\" isn't an item"),
            "\"op://x\" isn't an item"
        );
        // No log prefix → returned as-is.
        assert_eq!(clean_op_line("could not read secret"), "could not read secret");
        // Bracket tag but no timestamp.
        assert_eq!(clean_op_line("[ERROR] plain message"), "plain message");
    }

    #[test]
    fn friendly_op_error_rewords_sign_in_but_surfaces_others() {
        assert!(friendly_op_error("[ERROR] 2026/07/01 12:00:00 you are not currently signed in")
            .to_lowercase()
            .contains("unlock the 1password app"));
        // A reference/field problem surfaces op's own message rather than a generic one.
        let msg = friendly_op_error("[ERROR] 2026/07/01 12:00:00 \"op://x/y/z\" isn't an item in the \"y\" vault");
        assert!(msg.starts_with("1Password:"));
        assert!(msg.contains("isn't an item"));
        // Empty stderr → generic fallback.
        assert!(!friendly_op_error("").is_empty());
    }

    #[test]
    fn site_deserializes_with_sensible_defaults() {
        // A minimal site (older config, or a hand-written entry) must fill in the
        // defaults the connect flow relies on.
        let site: Site = serde_json::from_str(
            r#"{"id":"a","name":"Box","protocol":"sftp","host":"h.example"}"#,
        )
        .unwrap();
        assert_eq!(site.logon_type, "ask");
        assert!(site.passive); // default true
        assert_eq!(site.op_reference, "");
        assert_eq!(site.encryption, "");
        assert!(!site.sync_browsing);
        assert!(site.config.is_empty());
    }
}
