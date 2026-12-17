use std::{
    ffi::OsString,
    io::{self, IsTerminal as _, Read as _, Write as _},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use rc_ident::{PublicKey, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use crate::release::{APP_VERSION, GITHUB_URL, manifest_urls};

const UPDATE_PUBLIC_KEY_HEX: &str = "9690e91c5328bd0ab4199ade23d4db93a66d37c9fc83a8baeb5efee017841686";

const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
// Keep total mirror download budget strictly under the controller's 190 s reply wait.
const TOTAL_DOWNLOAD_BUDGET: Duration = Duration::from_secs(150);
const HELPER_READY_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Manifest {
    pub version: String,
    pub sha256: String,
    #[serde(default)]
    pub notes: String,
    pub urls: Vec<String>,
    pub sig: String,
}

#[derive(Clone, Debug)]
pub enum CheckResult {
    UpToDate { current: String },
    Available(Manifest),
}

#[derive(Args)]
pub struct UpdateArgs {
    /// Only check for a new version without downloading or installing.
    #[arg(long)]
    pub check: bool,
    /// Download and install without asking for confirmation.
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Args)]
pub struct ApplyUpdateArgs {
    #[arg(long)]
    pub target: PathBuf,
    #[arg(long)]
    pub staged: Option<PathBuf>,
    #[arg(long)]
    pub expected_sha256: Option<String>,
    #[arg(long, default_value_t = 0)]
    pub pid: u32,
    #[arg(long)]
    pub service: bool,
    #[arg(long)]
    pub open_lobby: bool,
    #[arg(long)]
    pub expected_version: Option<String>,
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    #[arg(long)]
    pub attempt_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct UpdateResult {
    pub target_version: String,
    pub status: String,
    #[serde(default)]
    pub attempt_id: Option<String>,
    #[serde(default)]
    pub error: String,
    pub ts_unix: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct UpdateState {
    old_sha256: String,
    new_sha256: String,
    old_version: String,
    expected_version: String,
    attempt_id: Option<String>,
    service: bool,
}

fn canonical_payload(version: &str, sha256: &str) -> Vec<u8> {
    let v = version.trim().trim_start_matches('v');
    let h = sha256.trim().to_ascii_lowercase();
    format!("remote-control-update-v1\n{v}\n{h}\n").into_bytes()
}

fn decode_hex(s: &str, out: &mut [u8]) -> Result<()> {
    let s = s.trim();
    if s.len() != out.len() * 2 {
        bail!("unexpected hex length: expected {}, got {}", out.len() * 2, s.len());
    }
    for (i, slot) in out.iter_mut().enumerate() {
        let pair = &s[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).with_context(|| format!("invalid hex at byte {i}"))?;
    }
    Ok(())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: bool,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch, !self.prerelease)
            .cmp(&(other.major, other.minor, other.patch, !other.prerelease))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let s = raw.trim().trim_start_matches('v').split('+').next()?;
    let (core, prerelease) = match s.split_once('-') {
        Some((c, _)) => (c, true),
        None => (s, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer { major, minor, patch, prerelease })
}

pub fn is_newer(remote: &str, current: &str) -> bool {
    matches!((parse_semver(remote), parse_semver(current)), (Some(r), Some(c)) if r > c)
}

pub fn verify_manifest(manifest: &Manifest) -> Result<()> {
    verify_manifest_with_key(manifest, UPDATE_PUBLIC_KEY_HEX)
}

fn verify_manifest_with_key(manifest: &Manifest, pubkey_hex: &str) -> Result<()> {
    if parse_semver(&manifest.version).is_none() {
        bail!("invalid version in manifest: {}", manifest.version);
    }
    let mut sha = [0u8; 32];
    decode_hex(&manifest.sha256, &mut sha).context("invalid sha256 in manifest")?;
    if !manifest.urls.iter().any(|u| u.starts_with("https://")) {
        bail!("manifest has no https download url");
    }
    let mut pk_bytes = [0u8; 32];
    decode_hex(pubkey_hex, &mut pk_bytes).context("invalid update public key")?;
    let pk = PublicKey::from_bytes(&pk_bytes).map_err(|e| anyhow!("invalid public key: {e}"))?;
    let mut sig_bytes = [0u8; 64];
    decode_hex(&manifest.sig, &mut sig_bytes).context("invalid manifest signature format")?;
    let sig = Signature::from_bytes(&sig_bytes);
    pk.verify(&canonical_payload(&manifest.version, &manifest.sha256), &sig)
        .map_err(|_| anyhow!("manifest signature verification failed"))
}

fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    let tls = rc_relay::tls::ca()
        .client_config(iroh_relay::tls::default_provider())
        .context("TLS setup")?;
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .user_agent(format!("remote-control/{APP_VERSION}"))
        .connect_timeout(Duration::from_secs(8))
        .timeout(timeout)
        .build()
        .context("HTTP client")
}

async fn fetch_manifest(client: &reqwest::Client, url: &str) -> Result<Manifest> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let bytes = resp.bytes().await?;
    let manifest: Manifest = serde_json::from_slice(&bytes).context("parse manifest json")?;
    verify_manifest(&manifest)?;
    Ok(manifest)
}

fn select_newest_manifest(manifests: Vec<Manifest>) -> Option<Manifest> {
    manifests.into_iter().max_by(|a, b| parse_semver(&a.version).cmp(&parse_semver(&b.version)))
}

pub async fn check() -> Result<CheckResult> {
    let manifest = latest_manifest(manifest_urls()).await?;
    if is_newer(&manifest.version, APP_VERSION) {
        Ok(CheckResult::Available(manifest))
    } else {
        Ok(CheckResult::UpToDate { current: APP_VERSION.to_string() })
    }
}

pub async fn ensure_controller_current() -> Result<()> {
    let latest = latest_manifest(crate::release::manifest_urls_for("latest.json"))
        .await
        .context(crate::i18n::tr(
            "无法核对线上签名版本，未发起远程升级",
            "Cannot verify the latest signed release; remote update cancelled",
        ))?;
    check_controller_version(APP_VERSION, &latest.version)
}

pub fn check_controller_version(controller: &str, latest: &str) -> Result<()> {
    let current = parse_semver(controller).context("invalid controller version")?;
    let required = parse_semver(latest).context("invalid target version")?;
    if current < required {
        bail!(
            "{} ({controller} < {latest})",
            crate::i18n::tr("请先升级本机，再发起远程升级", "Update this computer before updating remote devices")
        );
    }
    Ok(())
}

async fn latest_manifest(urls: Vec<String>) -> Result<Manifest> {
    let client = http_client(CHECK_TIMEOUT)?;
    let mut set = tokio::task::JoinSet::new();
    for url in urls {
        let c = client.clone();
        set.spawn(async move { (url.clone(), fetch_manifest(&c, &url).await) });
    }
    let mut valid = Vec::new();
    let mut errors = Vec::new();
    let mut grace_deadline: Option<tokio::time::Instant> = None;
    loop {
        let next = match grace_deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, set.join_next()).await {
                Ok(joined) => joined,
                Err(_) => {
                    set.abort_all();
                    break;
                }
            },
            None => set.join_next().await,
        };
        let Some(joined) = next else { break };
        match joined {
            Ok((_url, Ok(manifest))) => {
                valid.push(manifest);
                if grace_deadline.is_none() {
                    grace_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                }
            }
            Ok((url, Err(e))) => errors.push(format!("{url}: {e:#}")),
            Err(e) => errors.push(format!("task failed: {e}")),
        }
    }
    select_newest_manifest(valid).ok_or_else(|| anyhow!("all update sources failed: {}", errors.join("; ")))
}

struct UpdateLock {
    _file: std::fs::File,
}

fn acquire_update_lock(state_dir: &Path) -> Result<UpdateLock> {
    std::fs::create_dir_all(state_dir).with_context(|| format!("create {}", state_dir.display()))?;
    let lock_path = state_dir.join("update.lock");
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lock_path)
        {
            Ok(file) => Ok(UpdateLock { _file: file }),
            Err(e) if e.raw_os_error() == Some(32) => bail!(
                "{}",
                crate::i18n::tr("已有另一个更新任务正在进行，请稍后重试", "Another update is already in progress")
            ),
            Err(e) => Err(e).with_context(|| format!("lock {}", lock_path.display())),
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open update lock {}", lock_path.display()))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                bail!(
                    "{}",
                    crate::i18n::tr("已有另一个更新任务正在进行，请稍后重试", "Another update is already in progress")
                );
            }
            return Err(err).with_context(|| format!("lock {}", lock_path.display()));
        }
        Ok(UpdateLock { _file: file })
    }
}

#[cfg(windows)]
fn is_user_admin() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin() }.as_bool()
}

#[cfg(not(windows))]
fn is_user_admin() -> bool {
    unsafe { libc::geteuid() == 0 }
}

pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = OsString::from(path.as_os_str());
    s.push(suffix);
    PathBuf::from(s)
}

fn verify_pe_header(path: &Path) -> Result<()> {
    let mut buf = [0u8; 4096];
    let n = std::fs::File::open(path)
        .with_context(|| format!("open {}", path.display()))?
        .read(&mut buf)?;
    if n == 0 {
        bail!("staged update file is empty");
    }
    #[cfg(windows)]
    {
        if n < 64 || &buf[0..2] != b"MZ" {
            bail!("staged update is not a valid Windows executable (missing MZ header)");
        }
        let pe_off = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]) as usize;
        if pe_off + 6 > n || &buf[pe_off..pe_off + 4] != b"PE\0\0" {
            bail!("staged update is not a valid Windows executable (missing PE header)");
        }
        let machine = u16::from_le_bytes([buf[pe_off + 4], buf[pe_off + 5]]);
        if !matches!(machine, 0x8664 | 0xAA64) {
            bail!("staged update has unsupported PE machine type 0x{machine:04x}");
        }
    }
    Ok(())
}

/// Downloads and verifies the release payload directly to `<target>.new` on the
/// same volume. Never writes a temporary `.exe` or executes downloaded bytes.
pub async fn download_and_stage(
    manifest: &Manifest,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf> {
    verify_manifest(manifest)?;
    let target = crate::install::live_exe()?;
    let state_dir = canonical_state_dir(None, &target, service_uses_current_exe());
    let _lock = acquire_update_lock(&state_dir)?;
    let staged = with_suffix(&target, ".new");
    if staged.is_file()
        && file_sha256(&staged).is_ok_and(|h| h.eq_ignore_ascii_case(manifest.sha256.trim()))
        && verify_pe_header(&staged).is_ok()
    {
        return Ok(staged);
    }

    let part = with_suffix(&target, ".new.part");
    let deadline = Instant::now() + TOTAL_DOWNLOAD_BUDGET;
    let mut errors = Vec::new();
    for url in manifest.urls.iter().filter(|u| u.starts_with("https://")) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_secs(5) {
            errors.push("download time budget exceeded".into());
            break;
        }
        let client = http_client(remaining)?;
        match download_one(&client, url, &part, &manifest.sha256, &mut on_progress).await {
            Ok(()) => {
                verify_pe_header(&part)?;
                move_file_replace(&part, &staged)
                    .with_context(|| format!("finalize {}", staged.display()))?;
                return Ok(staged);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                errors.push(format!("{url}: {e:#}"));
            }
        }
    }

    bail!("download failed from all sources: {}", errors.join("; "))
}

async fn download_one(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    on_progress: &mut impl FnMut(u64, Option<u64>),
) -> Result<()> {
    let mut resp = client.get(url).send().await?.error_for_status()?;
    let total = resp.content_length();
    let mut file = std::fs::File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    on_progress(0, total);

    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk)?;
        hasher.update(&chunk);
        downloaded += chunk.len() as u64;
        on_progress(downloaded, total);
    }
    file.sync_all()?;
    drop(file);

    let actual = encode_hex(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256.trim()) {
        bail!("sha256 mismatch: expected {}, got {}", expected_sha256.trim(), actual);
    }
    Ok(())
}

pub fn service_uses_current_exe() -> bool {
    let Some(svc_exe) = crate::install::service_exe() else { return false };
    let Ok(me) = crate::install::live_exe() else { return false };
    crate::install::same_file(&me, &svc_exe)
}

/// Spawns the ALREADY-INSTALLED `target` (never the downloaded staged file) to
/// perform the swap after the caller exits.
pub fn spawn_apply_for_attempt(
    staged: &Path,
    service: bool,
    open_lobby: bool,
    expected_version: Option<&str>,
    expected_sha256: Option<&str>,
    state_dir: Option<&Path>,
    attempt_id: Option<&str>,
) -> Result<()> {
    let target = if service {
        crate::install::service_exe().context("read configured service executable")?
    } else {
        crate::install::live_exe()?
    };
    let mut cmd = Command::new(&target);
    cmd.arg("apply-update")
        .arg("--target")
        .arg(&target)
        .arg("--staged")
        .arg(staged)
        .arg("--pid")
        .arg(std::process::id().to_string());
    if service {
        cmd.arg("--service");
    }
    if open_lobby {
        cmd.arg("--open-lobby");
    }
    if let Some(ver) = expected_version.map(|v| v.trim().trim_start_matches('v')).filter(|v| !v.is_empty()) {
        cmd.arg("--expected-version").arg(ver);
    }
    if let Some(sha) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--expected-sha256").arg(sha);
    }
    let dir = canonical_state_dir(state_dir, &target, service);
    cmd.arg("--state-dir").arg(&dir);
    if let Some(id) = attempt_id {
        cmd.arg("--attempt-id").arg(id);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().with_context(|| format!("launch {}", target.display()))?;
    Ok(())
}

#[cfg(not(windows))]
fn wait_pid_exit(pid: u32, timeout_ms: u32) -> Result<()> {
    if pid == 0 {
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    while unsafe { libc::kill(pid as i32, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if unsafe { libc::kill(pid as i32, 0) } == 0 {
        bail!("old updater process {pid} did not exit");
    }
    Ok(())
}

#[cfg(windows)]
fn wait_pid_exit(pid: u32, timeout_ms: u32) -> Result<()> {
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    if pid != 0 {
        unsafe {
            let h = match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                Ok(h) => h,
                Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            let result = WaitForSingleObject(h, timeout_ms);
            let _ = CloseHandle(h);
            if result != WAIT_OBJECT_0 {
                bail!("old updater process {pid} did not exit");
            }
        }
    }
    Ok(())
}

fn probe_writable(exe: &Path) -> io::Result<()> {
    let probe = with_suffix(exe, &format!(".probe.{}", std::process::id()));
    let f = std::fs::File::create(&probe)?;
    drop(f);
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

pub fn can_apply_unattended(service_mode: bool) -> Result<()> {
    let exe = if service_mode {
        crate::install::service_exe()
            .or_else(|| crate::install::live_exe().ok())
            .context("locate service executable")?
    } else {
        crate::install::live_exe().context("locate current executable")?
    };
    match probe_writable(&exe) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => bail!(
            "{}",
            crate::i18n::tr(
                "当前安装目录需要管理员权限（会弹出 UAC），远控中无法无人值守更新，请在本机手动更新",
                "Current install directory requires administrator permission (UAC); unattended remote update is unavailable",
            )
        ),
        Err(e) => return Err(e).with_context(|| format!("check write access to {}", exe.display())),
    }
    if service_mode && !crate::install::can_control_service() {
        bail!(
            "{}",
            crate::i18n::tr(
                "当前用户无法免 UAC 控制后台服务，远控中无法无人值守更新，请在本机手动更新或重新安装后台服务",
                "Current user cannot control the background service without UAC; update locally or reinstall the service",
            )
        );
    }
    Ok(())
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Single canonical state directory shared across SYSTEM, Admin CLI, and Lobby.
fn canonical_state_dir(explicit: Option<&Path>, target: &Path, service: bool) -> PathBuf {
    if service {
        if let Some(dir) = crate::install::service_data_dir() {
            return dir;
        }
    }
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    // Even the delayed startup cleanup creates update.lock. Writing it
    // beside a bundled executable breaks the macOS resource seal. Keep
    // independent journals for installed and development copies of the app.
    #[cfg(target_os = "macos")]
    if target.parent().is_some_and(|p| p.ends_with("Contents/MacOS")) {
        let id = Sha256::digest(target.as_os_str().as_encoded_bytes());
        return crate::service::user_data_dir().join("updates").join(encode_hex(&id));
    }
    target.parent().map(Path::to_path_buf).unwrap_or_else(crate::service::data_dir)
}

pub fn read_update_result(dir: &Path) -> Option<UpdateResult> {
    let text = std::fs::read_to_string(dir.join("update-result.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = with_suffix(path, ".tmp");
    let mut f = std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    serde_json::to_writer(&mut f, value)?;
    f.sync_all()?;
    drop(f);
    move_file_replace(&tmp, path).with_context(|| format!("commit {}", path.display()))?;
    Ok(())
}

fn write_update_result(
    dir: &Path,
    target_version: &str,
    attempt_id: Option<&str>,
    status: &str,
    error: &str,
) -> Result<()> {
    let res = UpdateResult {
        target_version: target_version.trim().trim_start_matches('v').to_string(),
        status: status.to_string(),
        attempt_id: attempt_id.map(str::to_owned),
        error: error.replace(['\r', '\n', '\t'], " ").trim().to_string(),
        ts_unix: now_unix(),
    };
    write_json_atomic(&dir.join("update-result.json"), &res)
}

fn file_sha256(path: &Path) -> io::Result<String> {
    let mut sum = Sha256::new();
    let mut f = std::fs::File::open(path)?;
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sum.update(&buf[..n]);
    }
    Ok(encode_hex(&sum.finalize()))
}

#[cfg(windows)]
fn move_file_replace(from: &Path, to: &Path) -> io::Result<()> {
    use windows::{
        Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW},
        core::HSTRING,
    };
    unsafe {
        MoveFileExW(&HSTRING::from(from.as_os_str()), &HSTRING::from(to.as_os_str()), MOVEFILE_REPLACE_EXISTING)
            .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))
    }
}

#[cfg(not(windows))]
fn move_file_replace(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// Remove a completed or stale backup, or rename it to `.old*` if a running
/// process (such as this process or an open lobby) still maps the image.
fn retire_completed_backup(target: &Path, backup: &Path) -> Result<()> {
    match std::fs::remove_file(backup) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(first_err) => {
            for suffix in [".old", ".old.1", ".old.2", ".old.3", ".old.4"] {
                let slot = with_suffix(target, suffix);
                let _ = std::fs::remove_file(&slot);
                if move_file_replace(backup, &slot).is_ok() {
                    crate::log!(
                        "update backup is still mapped; retired to {} for deferred cleanup",
                        slot.display()
                    );
                    return Ok(());
                }
            }
            Err(first_err).with_context(|| format!("retire backup {}", backup.display()))
        }
    }
}

/// Two-step same-volume MoveFileExW swap. Works even while `target` is mapped
/// by the calling process or an open lobby window.
pub(crate) fn replace_installed(target: &Path, staged: &Path, backup: &Path) -> Result<()> {
    retire_completed_backup(target, backup)?;
    move_file_replace(target, backup).context("move current executable to backup")?;
    if let Err(e) = move_file_replace(staged, target) {
        let _ = move_file_replace(backup, target);
        return Err(e).context("move new executable into place");
    }
    Ok(())
}

fn restore_original(target: &Path, backup: &Path, old_sha: &str) -> Result<()> {
    if file_sha256(target).is_ok_and(|s| s == old_sha) {
        return Ok(());
    }
    if file_sha256(backup)? != old_sha {
        bail!("backup is not the original executable; left it intact");
    }
    if target.try_exists()? {
        let failed = with_suffix(target, ".failed");
        let _ = std::fs::remove_file(&failed);
        let _ = move_file_replace(target, &failed);
    }
    move_file_replace(backup, target).context("restore backup executable")?;
    if file_sha256(target)? != old_sha {
        bail!("restored executable does not match original backup");
    }
    Ok(())
}

#[cfg(windows)]
fn is_interactive_console() -> bool {
    use windows::Win32::System::{
        RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
    };
    if !io::stdin().is_terminal() {
        return false;
    }
    let mut session = 0u32;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.is_err() {
        return false;
    }
    session != 0 && session == unsafe { WTSGetActiveConsoleSessionId() }
}

#[cfg(windows)]
fn run_elevated_update(target: &Path) -> Result<()> {
    use windows::{
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            UI::{
                Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::SW_NORMAL,
            },
        },
        core::{HSTRING, w},
    };
    let file = HSTRING::from(target.as_os_str());
    let params = HSTRING::from("update --yes");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        lpParameters: windows::core::PCWSTR(params.as_ptr()),
        nShow: SW_NORMAL.0,
        ..Default::default()
    };
    let code = unsafe {
        ShellExecuteExW(&mut info).map_err(|e| anyhow!("UAC elevation failed: {e}"))?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code
    };
    if code != 0 {
        bail!("elevated update exited with code {code}");
    }
    Ok(())
}

fn parse_version_output(stdout: &str) -> Option<String> {
    stdout
        .split_whitespace()
        .rev()
        .find(|tok| parse_semver(tok).is_some())
        .map(|tok| tok.trim().trim_start_matches('v').to_string())
}

/// Post-swap smoke check on the canonical installed `target` (never called on a staged file).
fn verify_binary_runnable(exe: &Path, expected_version: Option<&str>) -> Result<Option<String>> {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = Command::new(exe);
    cmd.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().with_context(|| format!("launch {} --version", exe.display()))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().context("poll update sanity check")? {
            Some(status) if status.success() => {
                let output = child.wait_with_output().context("read --version output")?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                let actual = parse_version_output(&stdout);
                if let Some(exp) = expected_version.map(|v| v.trim().trim_start_matches('v')).filter(|v| !v.is_empty()) {
                    if actual.as_deref() != Some(exp) {
                        bail!(
                            "new binary reported version {:?}, expected {exp}",
                            actual.as_deref().unwrap_or(stdout.trim())
                        );
                    }
                }
                return Ok(actual);
            }
            Some(status) => bail!("new binary sanity check exited with {status}"),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("new binary sanity check timed out");
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn parse_pipe_version(reply: &str) -> Option<String> {
    let mut lines = reply.lines();
    if lines.next()?.trim() != "ok" {
        return None;
    }
    let ver = lines.next()?.trim().trim_start_matches('v');
    (!ver.is_empty()).then(|| ver.to_string())
}

fn wait_helper_ready(expected_version: Option<&str>, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::from("helper pipe did not respond");
    let exp = expected_version.map(|v| v.trim().trim_start_matches('v')).filter(|v| !v.is_empty());
    while Instant::now() < deadline {
        match crate::pipe::call(crate::node::PIPE, "version", Duration::from_secs(2)) {
            Ok(reply) => {
                if let Some(ver) = parse_pipe_version(&reply) {
                    if exp.is_none_or(|e| e == ver) {
                        return Ok(ver);
                    }
                    last_err = format!("helper reported version {ver}, expected {}", exp.unwrap_or(""));
                } else {
                    last_err = format!("unexpected helper version reply: {}", reply.trim());
                }
            }
            Err(e) => last_err = format!("{e:#}"),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    bail!("helper failed post-update readiness check: {last_err}")
}

fn verify_service_image(pid: u32, target: &Path) -> Result<()> {
    if let Some(img) = crate::install::process_image_path(pid) {
        if !crate::install::same_file(&img, target) {
            bail!("service PID {pid} is running {}, expected {}", img.display(), target.display());
        }
        return Ok(());
    }
    if crate::install::current_process_is_system() || is_user_admin() {
        bail!("cannot verify running service image for PID {pid}");
    }
    let cfg = crate::install::service_exe().context("read configured service executable")?;
    if !crate::install::same_file(&cfg, target) {
        bail!("service is configured for {}, expected {}", cfg.display(), target.display());
    }
    Ok(())
}

fn verify_service_healthy(target: &Path, pid: u32, expected_version: Option<&str>) -> Result<()> {
    verify_service_image(pid, target)?;
    wait_helper_ready(expected_version, HELPER_READY_TIMEOUT)?;
    let stable_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < stable_deadline {
        std::thread::sleep(Duration::from_millis(250));
        if crate::install::service_running() != Some(true) || crate::install::service_pid() != Some(pid) {
            bail!("service exited unexpectedly during post-update health check");
        }
    }
    Ok(())
}

fn spawn_lobby_for_current_context(exe: &Path) -> Result<()> {
    if crate::install::current_process_is_system() {
        #[cfg(windows)]
        crate::install::spawn_in_active_console_user(exe, false)?;
        #[cfg(not(windows))]
        crate::install::spawn_in_active_console_user(exe)?;
        return Ok(());
    }
    Command::new(exe)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("relaunch lobby")?;
    Ok(())
}

fn spawn_lobby_checked(exe: &Path) -> Result<()> {
    let mut child = Command::new(exe)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("relaunch lobby")?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(150));
        if let Some(status) = child.try_wait().context("poll relaunched lobby")? {
            if !status.success() {
                bail!("relaunched lobby exited immediately with {status}");
            }
            return Ok(());
        }
    }
    Ok(())
}

fn journal_path(state_dir: &Path) -> PathBuf {
    state_dir.join("update-state.json")
}

fn finish_attempt(target: &Path, state_dir: &Path, state: &UpdateState, status: &str, error: &str) -> Result<()> {
    write_update_result(state_dir, &state.expected_version, state.attempt_id.as_deref(), status, error)?;
    let backup = with_suffix(target, ".update-backup");
    retire_completed_backup(target, &backup)?;
    let _ = std::fs::remove_file(journal_path(state_dir));
    Ok(())
}

fn restore_attempt(target: &Path, state: &UpdateState, open_lobby: bool) -> Result<()> {
    if state.service {
        crate::install::stop_service_and_wait_exit()?;
    }
    restore_original(target, &with_suffix(target, ".update-backup"), &state.old_sha256)?;
    if state.service {
        let pid = crate::install::start_service_fresh()?;
        verify_service_healthy(target, pid, Some(&state.old_version))?;
    } else if open_lobby {
        spawn_lobby_checked(target)?;
    }
    Ok(())
}

fn load_pending(state_dir: &Path) -> Result<Option<UpdateState>> {
    match std::fs::read(journal_path(state_dir)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).context("invalid update journal; backup preserved")?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn confirm_interrupted_start(target: &Path, state: &UpdateState, state_dir: &Path) -> Result<bool> {
    let sha = match file_sha256(target) {
        Ok(sha) => sha,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let status = if sha == state.new_sha256 {
        "ok"
    } else if sha == state.old_sha256 {
        "rolled_back"
    } else {
        return Ok(false);
    };
    if state.attempt_id.is_some()
        && let Some(receipt) = read_update_result(state_dir)
        && receipt.attempt_id == state.attempt_id
        && receipt.target_version == state.expected_version
        && (receipt.status == status || (status == "ok" && receipt.status == "lobby_pending"))
    {
        finish_attempt(target, state_dir, state, &receipt.status, &receipt.error)?;
        return Ok(true);
    }
    let want_ver = if status == "ok" { &state.expected_version } else { &state.old_version };
    if state.service {
        let Some(pid) = crate::install::service_pid() else { return Ok(false) };
        if !crate::install::service_exe().is_some_and(|p| crate::install::same_file(&p, target)) {
            return Ok(false);
        }
        if let Err(e) = verify_service_healthy(target, pid, Some(want_ver)) {
            crate::log!("interrupted update: service not ready: {e:#}");
            return Ok(false);
        }
    } else if verify_binary_runnable(target, Some(want_ver)).is_err() {
        return Ok(false);
    }
    if cfg!(windows) && state.service && state.attempt_id.is_some() && status == "ok" {
        finish_attempt(target, state_dir, state, "lobby_pending", "service recovered; lobby handoff unconfirmed")?;
    } else {
        finish_attempt(
            target,
            state_dir,
            state,
            status,
            if status == "rolled_back" { "original version recovered" } else { "" },
        )?;
    }
    Ok(true)
}

pub fn apply_update(args: ApplyUpdateArgs) -> Result<()> {
    let target = resolve_apply_target(&args)?;
    let state_dir = canonical_state_dir(args.state_dir.as_deref(), &target, args.service);
    let _ = std::fs::create_dir_all(&state_dir);
    let _ = crate::service::redirect_to(&state_dir.join("update.log"));
    let r = apply_update_inner(args, target, state_dir, false);
    if let Err(e) = &r {
        crate::log!("apply-update failed: {e:#}");
    }
    r
}

fn resolve_apply_target(args: &ApplyUpdateArgs) -> Result<PathBuf> {
    if args.service {
        let target = crate::install::service_exe().context("read configured service executable")?;
        if cfg!(windows) && (!target.is_absolute() || !target.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))) {
            bail!("invalid configured service executable: {}", target.display());
        }
        Ok(target)
    } else {
        Ok(args.target.clone())
    }
}

fn acquire_update_lock_with_retry(state_dir: &Path, timeout: Duration) -> Result<UpdateLock> {
    let deadline = Instant::now() + timeout;
    loop {
        match acquire_update_lock(state_dir) {
            Ok(lock) => return Ok(lock),
            Err(e) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(150));
                let _ = e;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Resolve the staged binary path. When invoked by <= v1.3.3 without `--staged`,
/// the old updater executes the downloaded `*.new.exe` directly; bridge it onto
/// `<target>.new` on the target volume so the same two-step swap path applies.
fn resolve_staged_path(explicit: Option<&Path>, target: &Path, current_exe: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let default_staged = with_suffix(target, ".new");
    if default_staged.is_file() {
        return Ok(default_staged);
    }
    if let Some(me) = current_exe
        && me.is_file()
        && !crate::install::same_file(me, target)
        && me.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            let lower = n.to_ascii_lowercase();
            lower.ends_with(".new.exe") || lower.ends_with(".new")
        })
    {
        let part = with_suffix(target, ".new.part");
        std::fs::copy(me, &part)
            .with_context(|| format!("copy legacy staged {} to {}", me.display(), part.display()))?;
        move_file_replace(&part, &default_staged)
            .with_context(|| format!("stage legacy update to {}", default_staged.display()))?;
    }
    Ok(default_staged)
}

fn apply_update_inner(
    args: ApplyUpdateArgs,
    target: PathBuf,
    state_dir: PathBuf,
    interactive_cli: bool,
) -> Result<()> {
    let system = crate::install::current_process_is_system();
    let _lock = match acquire_update_lock_with_retry(&state_dir, Duration::from_secs(3)) {
        Ok(lock) => lock,
        Err(e) => {
            let _ = write_update_result(
                &state_dir,
                args.expected_version.as_deref().unwrap_or(""),
                args.attempt_id.as_deref(),
                "failed",
                &format!("{e:#}"),
            );
            return Err(e);
        }
    };
    if let Err(e) = wait_pid_exit(args.pid, 15_000) {
        let _ = write_update_result(
            &state_dir,
            args.expected_version.as_deref().unwrap_or(""),
            args.attempt_id.as_deref(),
            "failed",
            &format!("{e:#}"),
        );
        return Err(e);
    }

    let current_exe = std::env::current_exe().ok();
    let staged = match resolve_staged_path(args.staged.as_deref(), &target, current_exe.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = write_update_result(
                &state_dir,
                args.expected_version.as_deref().unwrap_or(""),
                args.attempt_id.as_deref(),
                "failed",
                &format!("{e:#}"),
            );
            return Err(e);
        }
    };
    let backup = with_suffix(&target, ".update-backup");

    if let Some(state) = load_pending(&state_dir)? {
        if state.service != args.service {
            bail!("unfinished update belongs to a different mode");
        }
        if !confirm_interrupted_start(&target, &state, &state_dir)? {
            restore_attempt(&target, &state, false).context("recover interrupted update; backup preserved")?;
            finish_attempt(&target, &state_dir, &state, "rolled_back", "recovered interrupted update")?;
        }
    }

    // Self-heal orphan `.update-backup` left behind by older versions once current target is verified healthy.
    if backup.try_exists()? {
        if args.service {
            if let Some(pid) = crate::install::service_pid() {
                verify_service_image(pid, &target)?;
            }
        }
        retire_completed_backup(&target, &backup)?;
    }

    let prepared = (|| -> Result<UpdateState> {
        verify_pe_header(&staged)?;
        let new_sha256 = file_sha256(&staged).with_context(|| format!("read staged {}", staged.display()))?;
        if let Some(exp) = args.expected_sha256.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && !new_sha256.eq_ignore_ascii_case(exp)
        {
            bail!("staged file sha256 mismatch: expected {exp}, got {new_sha256}");
        }
        let expected_version = args
            .expected_version
            .as_deref()
            .map(|v| v.trim().trim_start_matches('v'))
            .filter(|v| !v.is_empty())
            .context("expected version missing")?
            .to_string();
        let state = UpdateState {
            old_sha256: file_sha256(&target).with_context(|| format!("hash {}", target.display()))?,
            new_sha256,
            old_version: APP_VERSION.to_string(),
            expected_version,
            attempt_id: args.attempt_id.clone(),
            service: args.service,
        };
        write_json_atomic(&journal_path(&state_dir), &state).context("persist update journal")?;
        Ok(state)
    })();

    let state = match prepared {
        Ok(state) => state,
        Err(e) => {
            let _ = write_update_result(
                &state_dir,
                args.expected_version.as_deref().unwrap_or(""),
                args.attempt_id.as_deref(),
                "failed",
                &format!("{e:#}"),
            );
            return Err(e);
        }
    };

    #[cfg(windows)]
    let old_lobby = (args.service && system).then(|| crate::lobby::handoff::capture(&target));

    let install = (|| -> Result<()> {
        let old_pid = if args.service {
            crate::install::stop_service_and_wait_exit()?
        } else {
            None
        };
        replace_installed(&target, &staged, &backup)?;
        if file_sha256(&target)? != state.new_sha256 {
            bail!("installed executable differs from staged update");
        }
        if args.service {
            let pid = crate::install::start_service_fresh()?;
            if Some(pid) == old_pid {
                bail!("service PID did not change after restart (still {pid})");
            }
            verify_service_healthy(&target, pid, Some(&state.expected_version))?;
        } else if args.open_lobby {
            spawn_lobby_checked(&target)?;
        } else if interactive_cli {
            verify_binary_runnable(&target, Some(&state.expected_version))?;
        }
        Ok(())
    })();

    if let Err(e) = install {
        if let Err(restore) = restore_attempt(&target, &state, args.open_lobby && !system) {
            let msg = format!("{e:#}; rollback failed: {restore:#}");
            let _ = write_update_result(&state_dir, &state.expected_version, state.attempt_id.as_deref(), "failed", &msg);
            bail!("{msg}; backup and journal retained");
        }
        finish_attempt(&target, &state_dir, &state, "rolled_back", &format!("{e:#}"))?;
        return Err(e);
    }

    #[cfg(windows)]
    if let Some(previous) = old_lobby {
        let result = previous.and_then(|old| {
            crate::lobby::handoff::handoff(old, args.open_lobby, &target, &backup, |hidden| {
                crate::install::spawn_in_active_console_user(&target, hidden)
            })
        });
        return match result {
            Ok(()) => finish_attempt(&target, &state_dir, &state, "ok", ""),
            Err(e) => {
                crate::log!("service updated; lobby handoff pending: {e:#}");
                finish_attempt(&target, &state_dir, &state, "lobby_pending", &format!("{e:#}"))
            }
        };
    }

    finish_attempt(&target, &state_dir, &state, "ok", "")?;
    if args.service && args.open_lobby {
        if let Err(e) = spawn_lobby_for_current_context(&target) {
            crate::log!("update succeeded; lobby not reopened: {e:#}");
        }
    }
    Ok(())
}

pub fn schedule_stale_cleanup() {
    let _ = std::thread::Builder::new().name("rc-update-cleanup".into()).spawn(|| {
        std::thread::sleep(Duration::from_secs(10));
        cleanup_stale_files();
    });
}

fn is_retired_exe_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    [".update-backup", ".old", ".old.1", ".old.2", ".old.3", ".old.4", ".failed", ".new", ".new.part"]
        .iter()
        .any(|s| lower.ends_with(s))
}

pub fn cleanup_stale_files() {
    let Ok(exe) = crate::install::live_exe() else { return };
    if is_retired_exe_path(&exe) {
        return;
    }
    let service = service_uses_current_exe();
    let state_dir = canonical_state_dir(None, &exe, service);
    let Ok(_lock) = acquire_update_lock(&state_dir) else { return };
    if let Ok(Some(pending)) = load_pending(&state_dir) {
        if let Err(e) = confirm_interrupted_start(&exe, &pending, &state_dir) {
            crate::log!("interrupted update not confirmed, retained backup: {e:#}");
        }
    }
    let now = std::time::SystemTime::now();
    for suffix in [".new.part", ".failed", ".tmp"] {
        let candidate = with_suffix(&exe, suffix);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            let recent = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age < Duration::from_secs(600));
            if !recent {
                let _ = std::fs::remove_file(candidate);
            }
        }
    }
    for suffix in [".old", ".old.1", ".old.2", ".old.3", ".old.4", ".update.lock", ".update-backup.update.lock"] {
        let candidate = with_suffix(&exe, suffix);
        if candidate.exists() {
            let _ = std::fs::remove_file(candidate);
        }
    }
}

pub fn run_cli(args: UpdateArgs) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    println!("Current version: v{APP_VERSION}");
    println!("Checking for updates...");

    match rt.block_on(check())? {
        CheckResult::UpToDate { current } => {
            println!("Already up to date (v{current}).");
            Ok(())
        }
        CheckResult::Available(manifest) => {
            let next = manifest.version.trim().trim_start_matches('v').to_string();
            println!("New version available: v{next}");
            if !manifest.notes.trim().is_empty() {
                println!("{}", manifest.notes.trim());
            }
            if args.check {
                return Ok(());
            }
            if !args.yes {
                print!("Download and install v{next}? [y/N]: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    println!("Cancelled.");
                    return Ok(());
                }
            }

            let service = service_uses_current_exe();
            let target = if service {
                crate::install::service_exe().context("read configured service executable")?
            } else {
                crate::install::live_exe()?
            };

            if let Err(e) = probe_writable(&target) {
                if e.kind() == io::ErrorKind::PermissionDenied && !is_user_admin() {
                    #[cfg(windows)]
                    if is_interactive_console() {
                        run_elevated_update(&target)?;
                        println!("Updated to v{next}.");
                        return Ok(());
                    }
                    bail!(
                        "Permission denied writing to {}. Re-run in an administrator terminal.",
                        target.display()
                    );
                }
                return Err(e).with_context(|| format!("check write access to {}", target.display()));
            }

            let mut last_pct = 200u64;
            let staged = rt.block_on(download_and_stage(&manifest, |done, total| {
                if let Some(t) = total.filter(|&v| v > 0) {
                    let pct = done.saturating_mul(100) / t;
                    if pct >= last_pct.wrapping_add(10) || last_pct == 200 || done == t {
                        last_pct = pct;
                        println!("Downloading... {pct}% ({:.1} / {:.1} MB)", done as f64 / 1e6, t as f64 / 1e6);
                    }
                }
            }))?;

            println!("Applying update...");
            let state_dir = canonical_state_dir(None, &target, service);
            apply_update_inner(
                ApplyUpdateArgs {
                    target: target.clone(),
                    staged: Some(staged),
                    expected_sha256: Some(manifest.sha256.clone()),
                    pid: 0,
                    service,
                    open_lobby: false,
                    expected_version: Some(next.clone()),
                    state_dir: Some(state_dir.clone()),
                    attempt_id: None,
                },
                target,
                state_dir,
                true,
            )?;
            println!("Updated to v{next}.");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_update_requires_controller_at_least_as_new_as_target() {
        assert!(check_controller_version("1.2.9", "v1.2.10").is_err());
        assert!(check_controller_version("1.2.10-rc", "v1.2.10").is_err());
        assert!(check_controller_version("", "1.2.10").is_err());
        assert!(check_controller_version("1.2.10", "bad").is_err());
        assert!(check_controller_version("1.2.10", "v1.2.10").is_ok());
        assert!(check_controller_version("1.3.0", "v1.2.10").is_ok());
    }

    #[test]
    fn semver_ordering() {
        assert!(is_newer("0.3.1", "0.3.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(is_newer("0.3.1", "0.3.1-rc1"));
        assert!(!is_newer("0.3.0", "0.3.0"));
        assert!(!is_newer("0.2.9", "0.3.0"));
        assert!(!is_newer("0.3.1-rc1", "0.3.1"));
    }

    #[test]
    fn verifies_node_ed25519_signature() {
        let m = Manifest {
            version: "0.3.1".into(),
            sha256: "0".repeat(64),
            notes: "test".into(),
            urls: vec!["https://github.com/Peteroooooooo/remote-control/releases/download/v0.3.1/remote-control.exe".into()],
            sig: "fc107aa84f23e17d30fa3bdf4088801a508d40269e7465e2eb3ce6aa70f24c5319a42156cd07255f733fe97c20832466d13a9c8feb9381510362f2076f27ae0c".into(),
        };
        verify_manifest_with_key(&m, UPDATE_PUBLIC_KEY_HEX).expect("valid signature");

        let mut bad = m.clone();
        bad.version = "0.3.2".into();
        assert!(verify_manifest_with_key(&bad, UPDATE_PUBLIC_KEY_HEX).is_err());

        let mut http_only = m.clone();
        http_only.urls = vec!["http://example.com/rc.exe".into()];
        assert!(verify_manifest_with_key(&http_only, UPDATE_PUBLIC_KEY_HEX).is_err());
    }

    #[test]
    fn select_newest_manifest_prefers_higher_semver() {
        let mk = |v: &str| Manifest {
            version: v.into(),
            sha256: "0".repeat(64),
            notes: String::new(),
            urls: vec!["https://example.com/rc.exe".into()],
            sig: "0".repeat(128),
        };
        let picked = select_newest_manifest(vec![mk("1.2.10"), mk("1.2.12"), mk("1.2.11")]).unwrap();
        assert_eq!(picked.version, "1.2.12");
    }

    #[test]
    fn two_step_swap_and_rollback_restores_original_binary() {
        let dir = std::env::temp_dir().join(format!("rc-update-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("remote-control.exe");
        let staged = with_suffix(&target, ".new");
        let backup = with_suffix(&target, ".update-backup");
        std::fs::write(&target, b"old-binary-v133").unwrap();
        std::fs::write(&staged, b"broken-new").unwrap();
        // Pre-existing stale backup must be retired before swap.
        std::fs::write(&backup, b"stale-backup").unwrap();

        replace_installed(&target, &staged, &backup).expect("two-step swap");
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"broken-new");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old-binary-v133");

        let old_hash = file_sha256(&backup).unwrap();
        restore_original(&target, &backup, &old_hash).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old-binary-v133");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pe_header_validation_rejects_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("rc-update-pe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("broken.new");
        std::fs::write(&bad, b"not-a-valid-pe-binary").unwrap();
        #[cfg(windows)]
        assert!(verify_pe_header(&bad).is_err());

        let mut pe = vec![0u8; 256];
        pe[0] = b'M';
        pe[1] = b'Z';
        pe[60..64].copy_from_slice(&128u32.to_le_bytes());
        pe[128..132].copy_from_slice(b"PE\0\0");
        pe[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
        std::fs::write(&bad, &pe).unwrap();
        assert!(verify_pe_header(&bad).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bundled_update_lock_is_outside_the_signature_and_specific_to_each_copy() {
        let exe = Path::new("/Applications/Remote Control.app/Contents/MacOS/remote-control");
        let dev = Path::new("/tmp/dev/Remote Control.app/Contents/MacOS/remote-control");
        let state = canonical_state_dir(None, exe, false);
        assert!(state.starts_with(crate::service::user_data_dir().join("updates")));
        assert_ne!(state, canonical_state_dir(None, dev, false));
        assert_eq!(canonical_state_dir(Some(&state), dev, false), state);
        assert_eq!(canonical_state_dir(None, Path::new("/tmp/bin/remote-control"), false), Path::new("/tmp/bin"));
    }

    #[test]
    fn exclusive_lock_file_blocks_second_holder_until_drop() {
        let dir = std::env::temp_dir().join(format!("rc-update-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lock1 = acquire_update_lock(&dir).expect("first lock");
        assert!(acquire_update_lock(&dir).is_err());
        assert!(dir.join("update.lock").is_file());
        drop(lock1);
        let _lock2 = acquire_update_lock(&dir).expect("lock after release");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retired_exe_path_detection() {
        assert!(!is_retired_exe_path(Path::new(r"D:\Desktop\remote-control.exe")));
        assert!(is_retired_exe_path(Path::new(r"D:\Desktop\remote-control.exe.update-backup")));
        assert!(is_retired_exe_path(Path::new(r"D:\Desktop\remote-control.exe.old")));
        assert!(is_retired_exe_path(Path::new(r"D:\Desktop\remote-control.exe.old.2")));
        assert!(is_retired_exe_path(Path::new(r"D:\Desktop\remote-control.exe.failed")));
    }

    #[test]
    fn resolve_staged_path_bridges_legacy_v133_new_exe() {
        let dir = std::env::temp_dir().join(format!("rc-update-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("remote-control.exe");
        let legacy_me = dir.join("remote-control.abcd1234.new.exe");
        std::fs::write(&target, b"old-bin").unwrap();
        std::fs::write(&legacy_me, b"new-bin-from-v133").unwrap();

        let staged = resolve_staged_path(None, &target, Some(&legacy_me)).expect("bridge legacy staged");
        assert_eq!(staged, with_suffix(&target, ".new"));
        assert_eq!(std::fs::read(&staged).unwrap(), b"new-bin-from-v133");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_version_and_pipe_replies() {
        assert_eq!(parse_version_output("remote-control 1.2.12\n"), Some("1.2.12".into()));
        assert_eq!(parse_version_output("v1.2.13"), Some("1.2.13".into()));
        assert_eq!(parse_pipe_version("ok\n1.2.12\n"), Some("1.2.12".into()));
        assert_eq!(parse_pipe_version("err\tboom\n"), None);
    }

    #[test]
    fn update_result_round_trip_creates_missing_dir() {
        let dir = std::env::temp_dir().join(format!("rc-update-res-{}", std::process::id())).join("nested");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
        write_update_result(&dir, "v1.2.13", Some("retry-2"), "rolled_back", "service failed\nline2").unwrap();
        let got = read_update_result(&dir).expect("read result");
        assert_eq!(got.target_version, "1.2.13");
        assert_eq!(got.status, "rolled_back");
        assert_eq!(got.attempt_id.as_deref(), Some("retry-2"));
        assert_eq!(got.error, "service failed line2");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
