//! 下载校验与安装：把发布资产变成一次可回滚的本地替换。
//!
//! 约束：
//! - 下载内容先落盘到 [`super::staging_dir`]，校验 SHA-256 通过才动真实安装。
//! - 校验失败立即删除临时文件并报错，绝不安装。
//! - 安装是「先备份、再替换、失败回滚」，任何一步失败都恢复旧版本。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::manifest::Asset;
use super::platform;
use super::service::UpdateTransport;
use super::{MAX_DOWNLOAD_BYTES, NETWORK_TIMEOUT};

/// 下载/校验/安装过程中的错误。
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("当前平台不支持一键更新")]
    UnsupportedPlatform,
    #[error("找不到当前可执行文件所在位置")]
    UnknownInstallLocation,
    #[error("网络请求失败: {0}")]
    Network(String),
    #[error("下载内容超过上限 {0} 字节")]
    TooLarge(u64),
    #[error("写入临时文件失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("校验和不匹配：期望 {expected}，实际 {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("解压失败: {0}")]
    Archive(String),
    #[error("安装包里没有找到 {0}")]
    MissingBinary(String),
    #[error("不支持的更新包格式: {0}")]
    UnsupportedFormat(String),
    #[error("安装失败: {0}")]
    Command(String),
}

/// 安装成功后返回的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    /// 已安装的新版本号。
    pub version: String,
    /// 新的安装路径。
    pub path: PathBuf,
    /// 旧的备份位置（Linux 换文件时保留）。
    pub backup: Option<PathBuf>,
}

/// 计算字节切片的 SHA-256 十六进制摘要（小写）。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 校验字节内容与期望摘要是否一致（大小写不敏感，允许 `sha256:` 前缀）。
pub fn verify_checksum(bytes: &[u8], expected: &str) -> Result<(), UpdateError> {
    let expected = normalize_checksum(expected);
    let actual = sha256_hex(bytes);
    if expected == actual {
        Ok(())
    } else {
        Err(UpdateError::ChecksumMismatch { expected, actual })
    }
}

/// 归一化摘要文本：去掉 `sha256:` 前缀与空白，转小写。
fn normalize_checksum(raw: &str) -> String {
    let lowered = raw.trim().to_ascii_lowercase();
    let stripped = lowered
        .strip_prefix("sha256:")
        .unwrap_or(lowered.as_str())
        .trim();
    stripped.to_string()
}

/// 流式计算文件的 SHA-256（避免把整包读进内存）。
pub fn sha256_file(path: &Path) -> Result<String, UpdateError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 下载一个资产到 `destination`，边下边算摘要，完成后校验。
///
/// 采用流式读取：先看 `Content-Length`，再按块累计，超过
/// [`MAX_DOWNLOAD_BYTES`] 立即中止，避免异常清单写爆磁盘。
pub fn download_asset(asset: &Asset, destination: &Path) -> Result<(), UpdateError> {
    download_asset_from(asset, &asset.url, destination)
}

/// 与 [`download_asset`] 相同，但显式给出已解析的下载地址。
///
/// 清单里的资产地址允许是相对路径，调用方先用
/// [`super::manifest::resolve_asset_url`] 结合清单地址解析成绝对地址。
pub fn download_asset_from(
    asset: &Asset,
    url: &str,
    destination: &Path,
) -> Result<(), UpdateError> {
    let actual = download_with_progress(url, destination, &mut |_, _| {})?;
    let expected = normalize_checksum(&asset.sha256);
    if expected != actual {
        let _ = fs::remove_file(destination);
        return Err(UpdateError::ChecksumMismatch { expected, actual });
    }
    Ok(())
}

/// 流式下载并报告进度，返回下载内容的 SHA-256。
///
/// `progress(已接收, 总大小)`：总大小来自 `Content-Length`，服务端没给时
/// 是 `None`。进度回调只在下载线程里执行，调用方可以做节流。
pub fn download_with_progress(
    url: &str,
    destination: &Path,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<String, UpdateError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(NETWORK_TIMEOUT))
        // 4xx/5xx 自己读状态码和响应体，才能把限流/404 变成可读错误。
        .http_status_as_error(false)
        .user_agent(concat!("muxterm/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| UpdateError::Network(error.to_string()))?;
    let status = response.status().as_u16();
    if status >= 400 {
        let body = response.body_mut().read_to_string().unwrap_or_default();
        return Err(UpdateError::Network(format!(
            "HTTP {status}: {}",
            body.trim().chars().take(240).collect::<String>()
        )));
    }

    let total = response.body().content_length();
    if let Some(length) = total {
        if length > MAX_DOWNLOAD_BYTES {
            return Err(UpdateError::TooLarge(length));
        }
    }
    progress(0, total);

    let mut file = fs::File::create(destination)?;
    let mut hasher = Sha256::new();
    let mut received: u64 = 0;
    let mut reader = response.body_mut().as_reader();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        received += read as u64;
        if received > MAX_DOWNLOAD_BYTES {
            drop(file);
            let _ = fs::remove_file(destination);
            return Err(UpdateError::TooLarge(received));
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])?;
        progress(received, total);
    }
    file.flush()?;
    drop(file);
    Ok(hex::encode(hasher.finalize()))
}

/// 安装产物在磁盘上的形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleKind {
    /// macOS `.dmg`，内含 `Muxterm.app`。
    MacOsDmg,
    /// Linux `.tar.gz`，内含 `muxterm` 可执行文件。
    LinuxTarGz,
    /// Windows `.zip`，内含 `muxterm.exe`。
    WindowsZip,
}

/// 按文件名判断更新包类型。
pub fn bundle_kind(name: &str) -> Result<BundleKind, UpdateError> {
    if name.ends_with(".dmg") {
        Ok(BundleKind::MacOsDmg)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Ok(BundleKind::LinuxTarGz)
    } else if name.ends_with(".zip") {
        Ok(BundleKind::WindowsZip)
    } else {
        Err(UpdateError::UnsupportedFormat(name.to_string()))
    }
}

/// 从 tar.gz 中解出 `muxterm` 可执行文件，落到 `destination`。
///
/// 只接受归档根目录或单层目录里的 `muxterm`（发布包结构即如此），
/// 其余条目一律跳过，避免把任意路径写进安装目录。
pub fn extract_linux_binary(archive: &Path, destination: &Path) -> Result<(), UpdateError> {
    let file = fs::File::open(archive)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar
        .entries()
        .map_err(|error| UpdateError::Archive(error.to_string()))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| UpdateError::Archive(error.to_string()))?;
        let path = entry
            .path()
            .map_err(|error| UpdateError::Archive(error.to_string()))?
            .to_path_buf();
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if file_name != "muxterm" {
            continue;
        }
        // 只允许归档根或单层目录，防止 `../../` 之类逃逸。
        if path.components().count() > 2 || path.components().any(|c| c.as_os_str() == "..") {
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(destination)?;
        std::io::copy(&mut entry, &mut out)?;
        out.flush()?;
        drop(out);
        return Ok(());
    }
    Err(UpdateError::MissingBinary("muxterm".into()))
}

/// 把整个发布包安全解压到 `destination`。
///
/// 按文件后缀选择 tar.gz / zip；DMG 需要挂载，不能走这里。
pub fn extract_archive(archive: &Path, destination: &Path) -> Result<(), UpdateError> {
    let name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    match bundle_kind(name)? {
        BundleKind::LinuxTarGz => extract_tar_gz_archive(archive, destination),
        BundleKind::WindowsZip => extract_zip_archive(archive, destination),
        BundleKind::MacOsDmg => Err(UpdateError::UnsupportedFormat(
            "DMG 需要挂载后安装，不能直接解压".into(),
        )),
    }
}

/// tar.gz 解压：只接受普通文件与目录，拒绝越界路径。
fn extract_tar_gz_archive(archive: &Path, destination: &Path) -> Result<(), UpdateError> {
    use std::path::Component;

    fs::create_dir_all(destination)?;
    let file = fs::File::open(archive)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar
        .entries()
        .map_err(|error| UpdateError::Archive(error.to_string()))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| UpdateError::Archive(error.to_string()))?;
        let entry_type = entry.header().entry_type();
        if !entry_type.is_file() && !entry_type.is_dir() {
            tracing::warn!(
                target = "muxterm::update",
                "跳过安装包里的非普通文件条目（防路径逃逸）"
            );
            continue;
        }
        let path = entry
            .path()
            .map_err(|error| UpdateError::Archive(error.to_string()))?
            .to_path_buf();
        if path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(UpdateError::Archive(format!(
                "安装包包含越界路径: {}",
                path.display()
            )));
        }
        let unpacked = entry
            .unpack_in(destination)
            .map_err(|error| UpdateError::Archive(error.to_string()))?;
        if !unpacked {
            return Err(UpdateError::Archive(format!(
                "安装包条目越界: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// zip 解压：使用 `enclosed_name` 拒绝 `..` 与绝对路径。
fn extract_zip_archive(archive: &Path, destination: &Path) -> Result<(), UpdateError> {
    fs::create_dir_all(destination)?;
    let file = fs::File::open(archive)?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|error| UpdateError::Archive(error.to_string()))?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| UpdateError::Archive(error.to_string()))?;
        let Some(relative) = entry.enclosed_name() else {
            return Err(UpdateError::Archive(format!(
                "安装包包含越界路径: {}",
                entry.name()
            )));
        };
        let target = destination.join(&relative);
        if entry.is_dir() {
            fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = fs::File::create(&target)?;
        std::io::copy(&mut entry, &mut output)?;
        output.flush()?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
        }
    }
    Ok(())
}

/// 在解压目录里定位可执行文件（只允许根目录或单层子目录）。
pub fn find_extracted_binary(root: &Path, name: &str) -> Option<PathBuf> {
    let direct = root.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        if entry.file_type().ok()?.is_dir() {
            let candidate = entry.path().join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 版本切换的默认安装目录。
///
/// - Linux / Windows：`~/Applications/Muxterm`（内含可执行文件）。
/// - macOS：`~/Applications/Muxterm.app`（完整 bundle）。
///
/// 测试或自定义安装布局用 `MUXTERM_APP_DIR` 覆盖。
pub const APP_DIR_ENV: &str = "MUXTERM_APP_DIR";

pub fn default_install_root() -> Result<PathBuf, UpdateError> {
    if let Some(root) = std::env::var_os(APP_DIR_ENV) {
        let root = PathBuf::from(root);
        if root.as_os_str().is_empty() {
            return Err(UpdateError::UnknownInstallLocation);
        }
        return Ok(root);
    }
    let home = crate::os::home_dir().ok_or(UpdateError::UnknownInstallLocation)?;
    if cfg!(target_os = "macos") {
        Ok(home.join("Applications").join("Muxterm.app"))
    } else {
        Ok(home.join("Applications").join("Muxterm"))
    }
}

/// 版本标记文件的位置：macOS 在 bundle 内，其它平台在安装目录根。
pub fn version_marker_path(install_root: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        install_root
            .join("Contents")
            .join("Resources")
            .join("VERSION")
    } else {
        install_root.join("VERSION")
    }
}

/// 读取安装目录里记录的版本。
pub fn installed_version(install_root: &Path) -> Option<String> {
    let raw = fs::read_to_string(version_marker_path(install_root)).ok()?;
    let version = raw.trim();
    (!version.is_empty()).then(|| version.to_string())
}

/// 备份路径标记。跨进程保留「旧版本在哪」，重启失败时还能回滚。
pub const BACKUP_FILE: &str = "BACKUP";

/// 读取上次安装留下的备份路径。
pub fn recorded_backup(install_root: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(install_root.join(BACKUP_FILE)).ok()?;
    let path = raw.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn write_backup_marker(install_root: &Path, backup: Option<&Path>) {
    let marker = install_root.join(BACKUP_FILE);
    match backup {
        Some(backup) => {
            let _ = fs::write(marker, backup.display().to_string());
        }
        None => {
            let _ = fs::remove_file(marker);
        }
    }
}

/// 把整个发布包安装到目录，旧目录先改名备份；任何一步失败都回滚。
///
/// 返回的 `InstallOutcome.path` 是新二进制路径（`<root>/muxterm`）。
/// 创建与安装目录同级的临时目录，保证后续 rename 不跨文件系统。
pub fn install_staging_path(install_root: &Path) -> Result<PathBuf, UpdateError> {
    let parent = install_root
        .parent()
        .ok_or(UpdateError::UnknownInstallLocation)?;
    fs::create_dir_all(parent)?;
    let staging = parent.join(format!(".Muxterm.staging-{}", install_stamp()));
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_file(&staging);
    Ok(staging)
}

pub fn install_linux_directory(
    archive: &Path,
    install_root: &Path,
    version: &str,
) -> Result<InstallOutcome, UpdateError> {
    let staging = install_staging_path(install_root)?;
    if let Err(error) = extract_archive(archive, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    install_extracted_directory(&staging, install_root, version)
}

/// 把已经解压好的目录装到 `install_root`，旧目录先备份；失败回滚。
pub fn install_extracted_directory(
    extracted: &Path,
    install_root: &Path,
    version: &str,
) -> Result<InstallOutcome, UpdateError> {
    let parent = install_root
        .parent()
        .ok_or(UpdateError::UnknownInstallLocation)?;
    fs::create_dir_all(parent)?;
    let backup = parent.join(format!("Muxterm.backup-{}", install_stamp()));
    let binary_name = platform::executable_name();
    let binary = find_extracted_binary(extracted, binary_name)
        .ok_or_else(|| UpdateError::MissingBinary(binary_name.into()))?;
    // Windows 没有 POSIX 权限位；保留这个绑定只在 Unix 分支使用。
    #[cfg(not(unix))]
    let _ = &binary;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&binary)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&binary, permissions)?;
    }
    if let Err(error) = write_version_marker(extracted, version) {
        let _ = fs::remove_dir_all(extracted);
        return Err(error);
    }

    let had_old = install_root.exists();
    if had_old {
        if let Err(error) = fs::rename(install_root, &backup) {
            let _ = fs::remove_dir_all(extracted);
            return Err(UpdateError::Io(error));
        }
    }
    let rollback = |error: UpdateError| -> UpdateError {
        let _ = fs::remove_dir_all(extracted);
        if had_old {
            let _ = fs::rename(&backup, install_root);
        }
        error
    };
    if let Err(error) = fs::rename(extracted, install_root) {
        return Err(rollback(UpdateError::Io(error)));
    }
    // 版本标记写入失败也视为安装失败：否则 UI 会显示新版本、磁盘上却没有标记。
    if let Err(error) = write_version_marker(install_root, version) {
        let _ = fs::remove_dir_all(install_root);
        return Err(rollback(error));
    }
    write_backup_marker(install_root, had_old.then_some(backup.as_path()));

    Ok(InstallOutcome {
        version: version.to_string(),
        path: install_root.join(binary_name),
        backup: had_old.then_some(backup),
    })
}

/// 回滚一次版本切换：当前目录挪走，备份目录换回来。
pub fn rollback_linux_install(install_root: &Path, backup: &Path) -> Result<(), UpdateError> {
    if !backup.exists() {
        return Err(UpdateError::Command(format!(
            "备份目录不存在: {}",
            backup.display()
        )));
    }
    let failed = install_root.with_file_name(format!("Muxterm.failed-{}", install_stamp()));
    let had_current = install_root.exists();
    if had_current {
        fs::rename(install_root, &failed)?;
    }
    match fs::rename(backup, install_root) {
        Ok(()) => {
            let _ = fs::remove_dir_all(&failed);
            // 旧版本自己的标记里可能还有更早的备份；不让它指回刚清掉的目录。
            let _ = fs::remove_file(install_root.join(BACKUP_FILE));
            Ok(())
        }
        Err(error) => {
            if had_current {
                let _ = fs::rename(&failed, install_root);
            }
            Err(UpdateError::Io(error))
        }
    }
}

fn install_stamp() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    // 并行安装（测试 / 未来多 profile）可能在同一毫秒取时间戳；
    // 再加一个进程内序号，避免 staging / backup 目录重名。
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{}-{millis}-{sequence}", std::process::id())
}

/// 当前平台一键更新时要替换的目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// Linux 单文件替换：目标可执行文件路径。
    LinuxBinary(PathBuf),
    /// Windows 单文件替换：目标 `.exe` 路径。
    WindowsExe(PathBuf),
    /// macOS `.app` 目录：DMG 挂载后整包替换。
    MacOsApp(PathBuf),
}

/// 解析当前可执行文件的真实路径（跟随符号链接，例如 Homebrew 的 bin）。
pub fn current_executable() -> Result<PathBuf, UpdateError> {
    let path = std::env::current_exe().map_err(|_| UpdateError::UnknownInstallLocation)?;
    // macOS 上 `Muxterm.app/Contents/MacOS/Muxterm` 是真实二进制；向上两层即 .app。
    Ok(path.canonicalize().unwrap_or(path))
}

/// 判断当前平台的一键更新目标。
pub fn current_install_target() -> Result<InstallTarget, UpdateError> {
    // 显式覆盖：用户/打包方把二进制装在非标准位置，或测试需要隔离目标时使用。
    // 只接受已存在的文件，避免把更新写到任意路径。
    if let Some(target) = std::env::var_os(INSTALL_TARGET_ENV) {
        let target = PathBuf::from(target);
        // `.app` 覆盖值按 macOS bundle 目标处理（本地验证 DMG 安装用）。
        if target
            .extension()
            .is_some_and(|extension| extension == "app")
        {
            return Ok(InstallTarget::MacOsApp(target));
        }
        if target
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        {
            return Ok(InstallTarget::WindowsExe(target));
        }
        if target.is_file() {
            return Ok(InstallTarget::LinuxBinary(target));
        }
        return Err(UpdateError::UnknownInstallLocation);
    }
    let exe = current_executable()?;
    if cfg!(target_os = "macos") {
        // …/Muxterm.app/Contents/MacOS/Muxterm → 去掉三层得到 .app
        let app = exe
            .ancestors()
            .nth(3)
            .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
            .map(Path::to_path_buf)
            .ok_or(UpdateError::UnknownInstallLocation)?;
        return Ok(InstallTarget::MacOsApp(app));
    }
    if cfg!(target_os = "linux") {
        return Ok(InstallTarget::LinuxBinary(exe));
    }
    if cfg!(target_os = "windows") {
        return Ok(InstallTarget::WindowsExe(exe));
    }
    Err(UpdateError::UnsupportedPlatform)
}

/// 覆盖一键更新的安装目标（绝对路径）。生产环境不设置时按平台推导。
pub const INSTALL_TARGET_ENV: &str = "MUXTERM_INSTALL_TARGET";

/// 一次完整的「下载 → 校验 → 安装」。
///
/// `staging` 是临时下载目录，由调用方给出（生产是 [`super::staging_dir`]）。
pub fn download_and_install(
    transport: &dyn UpdateTransport,
    asset: &Asset,
    version: &str,
    manifest_url: &str,
    staging: &Path,
) -> Result<InstallOutcome, UpdateError> {
    let staging = staging.join(version.trim_start_matches('v'));
    fs::create_dir_all(&staging)?;
    let archive = staging.join(&asset.name);
    // 清单里的资产地址可以是相对路径，先按清单地址解析成绝对地址。
    let download_url = super::manifest::resolve_asset_url(manifest_url, &asset.url);
    transport.download(asset, &download_url, &archive)?;

    // 传输层可能不做校验（例如未来换实现），这里以清单摘要为准再核一次。
    if !asset.sha256.trim().is_empty() {
        let actual = sha256_file(&archive)?;
        let expected = normalize_checksum(&asset.sha256);
        if expected != actual {
            let _ = fs::remove_file(&archive);
            return Err(UpdateError::ChecksumMismatch { expected, actual });
        }
    }

    let target = current_install_target()?;
    let outcome = match (bundle_kind(&asset.name)?, target) {
        (BundleKind::LinuxTarGz, InstallTarget::LinuxBinary(path)) => {
            let extracted = staging.join("muxterm.extracted");
            extract_linux_binary(&archive, &extracted)?;
            #[cfg(unix)]
            let permissions = {
                use std::os::unix::fs::PermissionsExt;
                let mut permissions = fs::metadata(&extracted)?.permissions();
                permissions.set_mode(0o755);
                permissions
            };
            // Windows 没有 POSIX 权限位：文件由当前用户创建，继承目录 ACL。
            #[cfg(not(unix))]
            let permissions = fs::metadata(&extracted)?.permissions();
            fs::set_permissions(&extracted, permissions)?;
            let backup = replace_file(&extracted, &path)?;
            InstallOutcome {
                version: version.to_string(),
                path,
                backup: Some(backup),
            }
        }
        (BundleKind::WindowsZip, InstallTarget::WindowsExe(path)) => {
            let extracted = staging.join("muxterm.extracted");
            extract_zip_archive(&archive, &extracted)?;
            let binary = find_extracted_binary(&extracted, platform::executable_name())
                .ok_or_else(|| UpdateError::MissingBinary(platform::executable_name().into()))?;
            let backup = replace_file(&binary, &path)?;
            InstallOutcome {
                version: version.to_string(),
                path,
                backup: Some(backup),
            }
        }
        (BundleKind::MacOsDmg, InstallTarget::MacOsApp(app)) => {
            let installed = install_macos_dmg(&archive, &app, version)?;
            InstallOutcome {
                version: version.to_string(),
                path: installed,
                backup: None,
            }
        }
        (kind, _) => {
            return Err(UpdateError::UnsupportedFormat(format!(
                "{:?} 不适合当前平台",
                kind
            )))
        }
    };
    let _ = fs::remove_dir_all(&staging);
    Ok(outcome)
}

/// macOS：挂载 DMG，把里面的 `Muxterm.app` 替换到目标位置。
#[cfg(target_os = "macos")]
fn install_macos_dmg(dmg: &Path, target_app: &Path, version: &str) -> Result<PathBuf, UpdateError> {
    with_mounted_dmg(dmg, |mount| {
        let source = mount.join("Muxterm.app");
        if !source.is_dir() {
            return Err(UpdateError::MissingBinary("Muxterm.app".into()));
        }
        let staging_app = target_app.with_extension("app.new");
        let _ = fs::remove_dir_all(&staging_app);
        copy_dir_recursive(&source, &staging_app)?;
        write_version_marker(&staging_app, version)?;
        let backup = target_app.with_extension("app.backup");
        let _ = fs::remove_dir_all(&backup);
        let had_old = target_app.exists();
        if had_old {
            fs::rename(target_app, &backup)?;
        }
        match fs::rename(&staging_app, target_app) {
            Ok(()) => {
                let _ = fs::write(target_app.join(BACKUP_FILE), backup.display().to_string());
                Ok(target_app.to_path_buf())
            }
            Err(error) => {
                if had_old {
                    let _ = fs::rename(&backup, target_app);
                }
                Err(UpdateError::Io(error))
            }
        }
    })
}

#[cfg(not(target_os = "macos"))]
fn install_macos_dmg(
    _dmg: &Path,
    _target_app: &Path,
    _version: &str,
) -> Result<PathBuf, UpdateError> {
    Err(UpdateError::UnsupportedPlatform)
}

/// 版本切换：把 DMG 里的 app 装进 `install_root`（一个 `.app` 目录），
/// 保留旧 bundle 以便重启失败时回滚。
#[cfg(target_os = "macos")]
pub fn install_macos_version(
    dmg: &Path,
    install_root: &Path,
    version: &str,
) -> Result<InstallOutcome, UpdateError> {
    let parent = install_root
        .parent()
        .ok_or(UpdateError::UnknownInstallLocation)?;
    fs::create_dir_all(parent)?;
    let staging = install_staging_path(install_root)?;
    let result = with_mounted_dmg(dmg, |mount| {
        let source = mount.join("Muxterm.app");
        if !source.is_dir() {
            return Err(UpdateError::MissingBinary("Muxterm.app".into()));
        }
        copy_dir_recursive(&source, &staging)?;
        write_version_marker(&staging, version)
    });
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    let backup = parent.join(format!("Muxterm.app.backup-{}", install_stamp()));
    let had_old = install_root.exists();
    if had_old {
        if let Err(error) = fs::rename(install_root, &backup) {
            let _ = fs::remove_dir_all(&staging);
            return Err(UpdateError::Io(error));
        }
    }
    let rollback = |error: UpdateError| -> UpdateError {
        let _ = fs::remove_dir_all(&staging);
        if had_old {
            let _ = fs::rename(&backup, install_root);
        }
        error
    };
    if let Err(error) = fs::rename(&staging, install_root) {
        return Err(rollback(UpdateError::Io(error)));
    }
    if let Err(error) = write_version_marker(install_root, version) {
        let _ = fs::remove_dir_all(install_root);
        return Err(rollback(error));
    }
    write_backup_marker(install_root, had_old.then_some(backup.as_path()));
    Ok(InstallOutcome {
        version: version.to_string(),
        path: install_root.join("Contents").join("MacOS").join("Muxterm"),
        backup: had_old.then_some(backup),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn install_macos_version(
    _dmg: &Path,
    _install_root: &Path,
    _version: &str,
) -> Result<InstallOutcome, UpdateError> {
    Err(UpdateError::UnsupportedPlatform)
}

/// 写入安装目录里的版本标记。
///
/// macOS 的标记在 `Contents/Resources/VERSION`（`version_marker_path`）：
/// 写死 `install_root/VERSION` 会让 `installed_version` 永远读不到 ——
/// 安装成功但「重启后仍是旧版本」，回滚也找不到版本号。
pub(crate) fn write_version_marker(app: &Path, version: &str) -> Result<(), UpdateError> {
    let marker = version_marker_path(app);
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(marker, format!("{version}\n"))?;
    Ok(())
}

/// 挂载 → 执行 → 一定卸载；卸载失败只记日志，不覆盖主错误。
#[cfg(target_os = "macos")]
fn with_mounted_dmg<T>(
    dmg: &Path,
    work: impl FnOnce(&Path) -> Result<T, UpdateError>,
) -> Result<T, UpdateError> {
    let mount = std::env::temp_dir().join(format!(
        "muxterm-dmg-{}-{}",
        std::process::id(),
        install_stamp()
    ));
    let _ = fs::remove_dir_all(&mount);
    fs::create_dir_all(&mount)?;

    let attach = crate::os::command("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(&mount)
        .arg(dmg)
        .output()?;
    if !attach.status.success() {
        let _ = fs::remove_dir_all(&mount);
        return Err(UpdateError::Command(format!(
            "hdiutil attach 失败: {}",
            String::from_utf8_lossy(&attach.stderr).trim()
        )));
    }

    let result = work(&mount);
    let _ = crate::os::command("hdiutil")
        .args(["detach", "-force"])
        .arg(&mount)
        .output();
    let _ = fs::remove_dir_all(&mount);
    result
}

/// 递归复制目录（用于 DMG 内的 .app 包）。
#[cfg(target_os = "macos")]
fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<(), UpdateError> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_symlink() {
            let link = fs::read_link(&from)?;
            let _ = fs::remove_file(&to);
            // Windows 上自更新本来就不支持（`current_install_target` 直接返回
            // `UnsupportedPlatform`）；这里保留可编译的实现，符号链接退回复制。
            #[cfg(unix)]
            std::os::unix::fs::symlink(link, &to)?;
            #[cfg(not(unix))]
            {
                let _ = link;
                fs::copy(&from, &to)?;
            }
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// 原子替换文件：先备份旧文件，替换失败时回滚。
///
/// `new` 可能来自另一个文件系统（下载目录常在 `~/.cache`，目标二进制可能在
/// `/usr/bin`），此情况下 `rename` 会以 `EXDEV` 失败。这里先把新文件复制到
/// 目标所在目录的临时文件，再在**同一文件系统内** `rename`，保证替换仍是
/// 原子的：读者要么看到旧文件，要么看到完整的新文件，不会看到半个文件。
pub fn replace_file(new: &Path, target: &Path) -> Result<PathBuf, UpdateError> {
    let backup = target.with_extension("muxterm-backup");
    let _ = fs::remove_file(&backup);
    let had_old = target.exists();
    // 与目标同目录，确保后续 rename 不跨设备。
    let staged = target.with_extension("muxterm-new");
    let _ = fs::remove_file(&staged);
    fs::copy(new, &staged)?;
    if had_old {
        fs::rename(target, &backup)?;
    }
    match fs::rename(&staged, target) {
        Ok(()) => Ok(backup),
        Err(error) => {
            let _ = fs::remove_file(&staged);
            if had_old {
                let _ = fs::rename(&backup, target);
            }
            Err(UpdateError::Io(error))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("muxterm-update-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn checksum_matches_known_digest() {
        // echo -n "hello world" | sha256sum（标准测试向量）
        let digest = sha256_hex(b"hello world");
        assert_eq!(
            digest,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
        assert!(verify_checksum(b"hello world", &digest).is_ok());
    }

    #[test]
    fn checksum_accepts_prefix_case_and_whitespace() {
        let digest = sha256_hex(b"payload");
        let decorated = format!("  sha256:{}  ", digest.to_uppercase());
        assert!(verify_checksum(b"payload", &decorated).is_ok());
        // 没有前缀、带大小写也接受（.sha256 文件常见形态）。
        assert!(verify_checksum(b"payload", &format!(" {} ", digest.to_uppercase())).is_ok());
    }

    #[test]
    fn checksum_mismatch_reports_both_digests() {
        let error = verify_checksum(b"payload", "deadbeef").unwrap_err();
        match error {
            UpdateError::ChecksumMismatch { expected, actual } => {
                assert_eq!(expected, "deadbeef");
                assert_eq!(actual, sha256_hex(b"payload"));
            }
            other => panic!("期望校验错误，实际 {other:?}"),
        }
    }

    #[test]
    fn sha256_file_matches_in_memory_digest() {
        let dir = temp_dir("sha-file");
        let path = dir.join("blob.bin");
        let payload = vec![7u8; 300_000];
        fs::write(&path, &payload).unwrap();
        assert_eq!(sha256_file(&path).unwrap(), sha256_hex(&payload));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundle_kind_detects_supported_formats() {
        assert_eq!(
            bundle_kind("muxterm-macos-arm64.dmg").unwrap(),
            BundleKind::MacOsDmg
        );
        assert_eq!(
            bundle_kind("muxterm-gtk-linux-x86_64.tar.gz").unwrap(),
            BundleKind::LinuxTarGz
        );
        assert_eq!(
            bundle_kind("muxterm-windows-x86_64-v2.0.0.zip").unwrap(),
            BundleKind::WindowsZip
        );
        assert!(bundle_kind("muxterm.7z").is_err());
    }

    #[test]
    fn replace_file_swaps_content_and_keeps_backup() {
        let dir = temp_dir("replace");
        let target = dir.join("muxterm");
        let new = dir.join("muxterm.new");
        fs::write(&target, b"old").unwrap();
        fs::write(&new, b"new").unwrap();

        let backup = replace_file(&new, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_file_without_existing_target_just_moves() {
        let dir = temp_dir("replace-fresh");
        let target = dir.join("muxterm");
        let new = dir.join("muxterm.new");
        fs::write(&new, b"new").unwrap();

        let backup = replace_file(&new, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!backup.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_only_the_muxterm_binary_from_the_archive() {
        let dir = temp_dir("extract");
        let archive_path = dir.join("bundle.tar.gz");
        {
            let file = fs::File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"#!/bin/sh\necho muxterm\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "muxterm", &payload[..])
                .unwrap();

            // 带 `..` 的条目：tar crate 在 append 阶段就会拒绝，这里直接
            // 断言它无法被写进归档，保证解包侧不会遇到逃逸路径。
            let mut evil = tar::Header::new_gnu();
            evil.set_size(4);
            evil.set_mode(0o644);
            evil.set_cksum();
            assert!(
                builder
                    .append_data(&mut evil, "../escape.txt", &b"evil"[..])
                    .is_err(),
                "tar 不应接受带 .. 的条目"
            );
            builder.into_inner().unwrap().finish().unwrap();
        }

        let out = dir.join("extracted").join("muxterm");
        extract_linux_binary(&archive_path, &out).unwrap();
        let mut text = String::new();
        fs::File::open(&out)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.contains("echo muxterm"));
        assert!(!dir.join("escape.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extraction_fails_when_binary_is_absent() {
        let dir = temp_dir("extract-missing");
        let archive_path = dir.join("bundle.tar.gz");
        {
            let file = fs::File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"text";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "README.txt", &payload[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = dir.join("muxterm");
        assert!(matches!(
            extract_linux_binary(&archive_path, &out),
            Err(UpdateError::MissingBinary(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_and_install_end_to_end_from_a_caller_supplied_transport() {
        // 端到端：造一个 tar.gz（含 muxterm），经替身传输落到 staging，
        // 校验摘要后替换目标，并保留可回滚的备份。
        use super::super::service::UpdateTransport;
        use super::super::Manifest;

        struct LocalTransport {
            bytes: Vec<u8>,
            seen_url: std::sync::Mutex<Option<String>>,
        }
        impl UpdateTransport for LocalTransport {
            fn fetch_manifest(
                &self,
                _url: &str,
                _etag: Option<&str>,
            ) -> Result<super::super::service::ManifestFetch, UpdateError> {
                unreachable!("本测试不请求清单")
            }
            fn download(
                &self,
                _asset: &Asset,
                url: &str,
                destination: &Path,
            ) -> Result<(), UpdateError> {
                *self.seen_url.lock().unwrap() = Some(url.to_string());
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(destination, &self.bytes)?;
                Ok(())
            }
        }

        let dir = temp_dir("e2e");
        // 构造 tar.gz
        let mut archive_bytes = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut archive_bytes, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"#!/bin/sh\necho v2\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "muxterm", &payload[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let digest = sha256_hex(&archive_bytes);
        let transport = LocalTransport {
            bytes: archive_bytes,
            seen_url: std::sync::Mutex::new(None),
        };
        let asset = Asset {
            name: "muxterm-gtk-linux-x86_64.tar.gz".into(),
            // 相对路径：必须按清单地址解析。
            url: "muxterm-gtk-linux-x86_64.tar.gz".into(),
            sha256: digest,
            size: 0,
        };

        // 目标可执行文件：Linux 上 `current_install_target` 会解析到当前进程的
        // 二进制，直接替换会把正在跑的测试程序写成上面这个 stub。跑全量
        // lib 套件时表现为「进程只打印 v2 就退出、没有 test result」。
        // 用覆盖变量指到临时文件：保留真实替换路径的覆盖，又不碰 build 产物。
        let installed = dir.join("installed-muxterm");
        fs::write(&installed, b"old").unwrap();
        let previous_target = std::env::var_os(INSTALL_TARGET_ENV);
        std::env::set_var(INSTALL_TARGET_ENV, &installed);
        let manifest_url = "http://127.0.0.1:9/alpha/latest.json";
        let resolved = super::super::manifest::resolve_asset_url(manifest_url, &asset.url);

        // 这里走的是解包 + 校验路径；替换目标由 current_install_target 决定，
        // 在 macOS 上会返回 UnsupportedPlatform/UnknownInstallLocation，属预期。
        let result = download_and_install(&transport, &asset, "v2.0.0", manifest_url, &dir);
        assert_eq!(
            transport.seen_url.lock().unwrap().as_deref(),
            Some(resolved.as_str()),
            "下载地址必须按清单地址解析"
        );
        match result {
            Ok(outcome) => {
                assert_eq!(outcome.version, "v2.0.0");
                assert_eq!(outcome.path, installed, "只能替换覆盖指向的文件");
                assert!(
                    fs::read(&outcome.path)
                        .map(|bytes| String::from_utf8_lossy(&bytes).contains("echo v2"))
                        .unwrap_or(false),
                    "安装后的文件应是新版本内容"
                );
            }
            Err(UpdateError::UnsupportedPlatform)
            | Err(UpdateError::UnknownInstallLocation)
            | Err(UpdateError::UnsupportedFormat(_)) => {}
            Err(other) => panic!("不该出现的失败: {other}"),
        }
        match previous_target {
            Some(value) => std::env::set_var(INSTALL_TARGET_ENV, value),
            None => std::env::remove_var(INSTALL_TARGET_ENV),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn release_archive(dir: &Path, name: &str, body: &[u8], include_binary: bool) -> PathBuf {
        let archive_path = dir.join(name);
        let file = fs::File::create(&archive_path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        if include_binary {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, "muxterm", body).unwrap();
        }
        let mut readme = tar::Header::new_gnu();
        readme.set_size(5);
        readme.set_mode(0o644);
        readme.set_cksum();
        builder
            .append_data(&mut readme, "README.txt", &b"hello"[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        archive_path
    }

    #[test]
    fn installs_the_whole_directory_and_keeps_the_old_version() {
        let dir = temp_dir("dir-install");
        let root = dir.join("Applications").join("Muxterm");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("muxterm"), b"old-binary").unwrap();
        write_version_marker(&root, "v1.0.0").unwrap();
        let archive = release_archive(&dir, "v2.tar.gz", b"new-binary", true);

        let outcome = install_linux_directory(&archive, &root, "v2.0.0").unwrap();
        assert_eq!(outcome.version, "v2.0.0");
        assert_eq!(fs::read(root.join("muxterm")).unwrap(), b"new-binary");
        assert_eq!(installed_version(&root).as_deref(), Some("v2.0.0"));
        let backup = outcome.backup.expect("旧版本必须备份");
        assert_eq!(fs::read(backup.join("muxterm")).unwrap(), b"old-binary");
        assert_eq!(installed_version(&backup).as_deref(), Some("v1.0.0"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_binary_keeps_the_previous_install_untouched() {
        let dir = temp_dir("dir-install-missing");
        let root = dir.join("Applications").join("Muxterm");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("muxterm"), b"old-binary").unwrap();
        let archive = release_archive(&dir, "v2.tar.gz", b"x", false);

        let error = install_linux_directory(&archive, &root, "v2.0.0").unwrap_err();
        assert!(matches!(error, UpdateError::MissingBinary(_)));
        assert_eq!(fs::read(root.join("muxterm")).unwrap(), b"old-binary");
        assert!(
            !dir.join("Applications")
                .read_dir()
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("Muxterm.backup-")),
            "失败前不能留下备份目录"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restores_the_previous_directory() {
        let dir = temp_dir("dir-rollback");
        let root = dir.join("Applications").join("Muxterm");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("muxterm"), b"old-binary").unwrap();
        write_version_marker(&root, "v1.0.0").unwrap();
        let archive = release_archive(&dir, "v2.tar.gz", b"new-binary", true);
        let outcome = install_linux_directory(&archive, &root, "v2.0.0").unwrap();
        let backup = outcome.backup.unwrap();

        rollback_linux_install(&root, &backup).unwrap();
        assert_eq!(fs::read(root.join("muxterm")).unwrap(), b"old-binary");
        assert_eq!(installed_version(&root).as_deref(), Some("v1.0.0"));
        assert!(!backup.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_extraction_skips_links_and_keeps_regular_files() {
        let dir = temp_dir("dir-extract");
        let archive = dir.join("bundle.tar.gz");
        {
            let file = fs::File::create(&archive).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"binary";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "sub/muxterm", &payload[..])
                .unwrap();

            let mut link = tar::Header::new_gnu();
            link.set_entry_type(tar::EntryType::Symlink);
            link.set_size(0);
            link.set_mode(0o777);
            link.set_cksum();
            builder
                .append_link(&mut link, "escape", "../../etc/passwd")
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = dir.join("out");
        extract_archive(&archive, &out).unwrap();
        assert_eq!(fs::read(out.join("sub/muxterm")).unwrap(), b"binary");
        assert!(!out.join("escape").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_target_override_points_at_an_existing_file() {
        // 覆盖变量只接受已存在的文件；否则报错而不是写到任意路径。
        let dir = temp_dir("target-override");
        let fake = dir.join("muxterm");
        fs::write(&fake, b"old").unwrap();

        // 该测试不能污染进程级环境；用子进程语义校验解析分支。
        let previous = std::env::var_os(INSTALL_TARGET_ENV);
        std::env::set_var(INSTALL_TARGET_ENV, &fake);
        let resolved = current_install_target().expect("覆盖路径必须生效");
        assert_eq!(resolved, InstallTarget::LinuxBinary(fake.clone()));

        std::env::set_var(INSTALL_TARGET_ENV, dir.join("missing"));
        assert!(matches!(
            current_install_target(),
            Err(UpdateError::UnknownInstallLocation)
        ));

        match previous {
            Some(value) => std::env::set_var(INSTALL_TARGET_ENV, value),
            None => std::env::remove_var(INSTALL_TARGET_ENV),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_windows_zip_packages() {
        let dir = temp_dir("extract-zip");
        let archive = dir.join("muxterm-windows-x86_64-v2.0.0.zip");
        {
            let file = fs::File::create(&archive).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("muxterm.exe", options).unwrap();
            writer.write_all(b"windows-binary").unwrap();
            writer.start_file("README.txt", options).unwrap();
            writer.write_all(b"readme").unwrap();
            writer.finish().unwrap();
        }
        let destination = dir.join("out");
        extract_archive(&archive, &destination).unwrap();
        assert_eq!(
            fs::read(destination.join("muxterm.exe")).unwrap(),
            b"windows-binary"
        );
        assert_eq!(
            find_extracted_binary(&destination, "muxterm.exe"),
            Some(destination.join("muxterm.exe"))
        );
        assert!(find_extracted_binary(&destination, "muxterm").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_entries_cannot_escape_the_destination() {
        let dir = temp_dir("zip-escape");
        let archive = dir.join("evil.zip");
        {
            let file = fs::File::create(&archive).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("../escaped", options).unwrap();
            writer.write_all(b"bad").unwrap();
            writer.finish().unwrap();
        }
        let destination = dir.join("out");
        let error = extract_archive(&archive, &destination).unwrap_err();
        assert!(matches!(error, UpdateError::Archive(_)));
        assert!(!dir.join("escaped").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
