use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
};
use tokio_util::sync::CancellationToken;

pub const VERSION: &str = "1.4.0";
pub const REGIONS: &[&str] = &[
    "AU", "BR", "CA", "EU", "ID", "IN", "JP", "KR", "ME", "NZ", "RU", "SG", "TR", "US",
];
const MAX_OUTPUT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadIssue {
    Stopped,
    Offline,
    Connection,
    ReleaseChanged,
    Storage,
    Verification,
    Other,
}

impl std::fmt::Display for DownloadIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stopped => "Download stopped",
            Self::Offline => "Network unavailable",
            Self::Connection => "Download service temporarily unreachable",
            Self::ReleaseChanged => "Selected release changed",
            Self::Storage => "Insufficient storage",
            Self::Verification => "Downloaded files failed verification",
            Self::Other => "Download failed",
        })
    }
}

impl std::error::Error for DownloadIssue {}

pub fn download_issue(error: &anyhow::Error, stopped: bool) -> DownloadIssue {
    if stopped {
        return DownloadIssue::Stopped;
    }
    if let Some(issue) = error.downcast_ref::<DownloadIssue>() {
        return *issue;
    }
    let message = format!("{error:#}").to_ascii_lowercase();
    if [
        "network is unreachable",
        "no route to host",
        "network is down",
        "network is not reachable",
        "unreachable network",
        "internet connection appears to be offline",
    ]
    .iter()
    .any(|text| message.contains(text))
    {
        return DownloadIssue::Offline;
    }
    if [
        "no space left on device",
        "not enough space on the disk",
        "disk full",
        "disk is full",
    ]
    .iter()
    .any(|text| message.contains(text))
    {
        return DownloadIssue::Storage;
    }
    if message.contains("certificate") {
        return DownloadIssue::Other;
    }
    let transient_http = error.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some_and(|err| {
            err.is_connect()
                || err.is_timeout()
                || err.status().is_some_and(|status| {
                    status.is_server_error() || matches!(status.as_u16(), 408 | 429)
                })
        })
    });
    if transient_http
        || [
            "timed out",
            "connection reset",
            "connection refused",
            "connection aborted",
            "server closed the connection",
            "body from connection",
            "dns error",
            "failed to lookup address",
            "no such host is known",
            "temporary failure in name resolution",
            "http status server error (5",
            "http status client error (408",
            "http status client error (429",
        ]
        .iter()
        .any(|text| message.contains(text))
    {
        return DownloadIssue::Connection;
    }
    DownloadIssue::Other
}

pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(target_os = "linux")]
    host_env(&mut command);
    command
}

// The AppImage launcher points LD_LIBRARY_PATH and similar variables at the
// libraries it bundles. Host tools such as udisksctl and findmnt fail to start with those.
#[cfg(target_os = "linux")]
fn host_env(command: &mut Command) {
    let Some(appdir) = std::env::var_os("APPDIR").filter(|dir| !dir.is_empty()) else {
        return;
    };
    for (key, value) in std::env::vars_os() {
        match outside_appdir(&value, appdir.as_ref()) {
            Some(kept) if kept.is_empty() => command.env_remove(key),
            Some(kept) => command.env(key, kept),
            None => continue,
        };
    }
}

/// The value without its AppImage entries, or `None` if it has none.
#[cfg(target_os = "linux")]
fn outside_appdir(value: &std::ffi::OsStr, appdir: &Path) -> Option<std::ffi::OsString> {
    let (bundled, host): (Vec<_>, Vec<_>) =
        std::env::split_paths(value).partition(|path| path.starts_with(appdir));
    if bundled.is_empty() {
        return None;
    }
    std::env::join_paths(host.iter().filter(|path| !path.as_os_str().is_empty())).ok()
}

pub async fn run(
    command: &mut Command,
    cancel: &CancellationToken,
    line: impl FnMut(&str) + Send,
    log: impl FnMut(&str) + Send,
) -> Result<String> {
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    async fn read(
        pipe: impl tokio::io::AsyncRead + Unpin,
        mut line: impl FnMut(&str),
        limit: usize,
    ) -> Result<String> {
        let mut lines = BufReader::new(pipe.take((limit + 1) as u64)).lines();
        let mut output = String::new();
        while let Some(value) = lines.next_line().await? {
            if output.len() + value.len() >= limit {
                bail!("The tool returned too much output.");
            }
            line(&value);
            output.push_str(&value);
            output.push('\n');
        }
        Ok(output)
    }
    let stdout = child.stdout.take().context("Missing tool output")?;
    let stderr = child.stderr.take().context("Missing tool error output")?;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => { let _ = child.kill().await; bail!("Stopped."); }
        result = async {
            tokio::try_join!(read(stdout, line, MAX_OUTPUT), read(stderr, log, MAX_OUTPUT), async { Ok(child.wait().await?) })
        } => {
            let (stdout, stderr, status) = result?;
            ensure!(status.success(), "{}", if stderr.trim().is_empty() { format!("The tool exited with {status}.") } else { stderr.trim().to_owned() });
            Ok(stdout)
        }
    }
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

// These hashes pin the upstream archives checked with the maintainer’s SSH release-signing key.
fn asset() -> Result<(&'static str, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok((
            "x86_64-pc-windows-msvc",
            "d9c441c108f4c0eab35fd8754c2dd58437c076d08e55801a04ab0e3f38429c2b",
        )),
        ("windows", "aarch64") => Ok((
            "aarch64-pc-windows-msvc",
            "432d24ba707c6d2f44dbbd320aca2d20bb05a992e059c9ba42731a667867b333",
        )),
        ("macos", "x86_64" | "aarch64") => Ok((
            "universal-apple-darwin",
            "78336f3aae7ae364114a81e96eaa637339173101a115a3edc766f35efbe99aa1",
        )),
        ("linux", "x86_64") => Ok((
            "x86_64-unknown-linux-musl",
            "2086560bb7222901d1491bc555676b72ce98d2d8421caa6368ff47ca95782b0f",
        )),
        ("linux", "aarch64") => Ok((
            "aarch64-unknown-linux-musl",
            "ff6858e819a0e12ffffbb46b4086554d9b9ea041791018f06ecc33f016690c6f",
        )),
        _ => bail!("No upstream nudl build is available for this platform."),
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("Missing parent directory")?)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub async fn engine(root: &Path, runtime: &Path, cancel: &CancellationToken) -> Result<PathBuf> {
    let (target, expected) = asset()?;
    let name = format!("nudl-{VERSION}-{target}.zip");
    let cache = root.join(&name);
    let cached = fs::read(&cache).unwrap_or_default();
    let bytes = if digest(&cached) == expected {
        cached
    } else {
        let url =
            format!("https://github.com/chenxiaolong/nudl/releases/download/v{VERSION}/{name}");
        let download = async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(90))
                .build()?;
            let mut response = client.get(url).send().await?.error_for_status()?;
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                ensure!(
                    bytes.len() + chunk.len() <= 8 * 1024 * 1024,
                    "Unexpected nudl archive size."
                );
                bytes.extend_from_slice(&chunk);
            }
            Ok::<_, anyhow::Error>(bytes)
        };
        let bytes = tokio::select! {
            _ = cancel.cancelled() => bail!("Stopped."),
            result = download => result.context("Could not download the pinned nudl release")?,
        };
        ensure!(
            digest(&bytes) == expected,
            "The nudl archive did not match the verified release checksum."
        );
        atomic_write(&cache, &bytes)?;
        bytes
    };
    let exe = if cfg!(windows) { "nudl.exe" } else { "nudl" };
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let entries: Vec<_> = zip
        .file_names()
        .filter(|entry| entry.rsplit('/').next() == Some(exe))
        .map(str::to_owned)
        .collect();
    ensure!(
        entries.len() == 1,
        "The verified archive did not contain exactly one downloader."
    );
    let path = runtime.join(exe);
    let mut input = zip.by_name(&entries[0])?;
    let mut file = File::create(&path)?;
    io::copy(&mut input, &mut file)?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    }
    let actual = run(command(&path).arg("--version"), cancel, |_| {}, |_| {}).await?;
    ensure!(
        actual.trim() == format!("nudl {VERSION}"),
        "The downloader did not report the pinned version."
    );
    Ok(path)
}

pub fn brand_code(brand: &str) -> Option<&'static str> {
    match brand {
        "hyundai" => Some("HM"),
        "kia" => Some("KM"),
        "genesis" => Some("GN"),
        _ => None,
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Car {
    pub brand: String,
    pub region: String,
    pub id: String,
    pub name: String,
    pub platform: String,
    pub media: String,
    pub versions: Vec<String>,
    pub selected: String,
    fingerprint: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCar {
    brand: String,
    dest_path: String,
    dvc_name: String,
    download_code: String,
    platform_code: String,
    media_type: String,
    sw_vers: Vec<String>,
}

pub fn catalog(json: &str, brand: &str, region: &str) -> Result<Vec<Car>> {
    #[derive(Deserialize)]
    struct List {
        cars: Vec<RawCar>,
    }
    let code = brand_code(brand).context("Choose a vehicle brand.")?;
    let list: List = serde_json::from_str(json)
        .context("The downloader returned an unreadable vehicle catalog")?;
    let mut cars = Vec::with_capacity(list.cars.len());
    for raw in list.cars {
        let Some(version) = raw.sw_vers.first().filter(|v| !v.is_empty()) else {
            continue;
        };
        if raw.brand != code
            || !segment(&raw.dest_path)
            || raw.dvc_name.trim().is_empty()
            || raw.download_code.is_empty()
        {
            continue;
        }
        cars.push(Car {
            brand: brand.to_owned(),
            region: region.to_owned(),
            id: raw.dest_path,
            name: raw
                .dvc_name
                .chars()
                .map(|c| if c.is_whitespace() { ' ' } else { c })
                .collect(),
            platform: raw.platform_code,
            media: raw.media_type,
            selected: version.clone(),
            versions: raw.sw_vers,
            fingerprint: digest(raw.download_code.as_bytes()),
        });
    }
    Ok(cars)
}

pub fn exact_release(rows: &[Car], selected: &Car) -> Result<()> {
    // nudl matches the selected version against all aliases, not just the first one.
    let mut matches = rows.iter().filter(|row| {
        row.id == selected.id
            && row.name == selected.name
            && row.versions.contains(&selected.selected)
    });
    ensure!(
        matches.next() == Some(selected) && matches.next().is_none(),
        "This exact release is no longer uniquely listed. Search again and confirm the release."
    );
    Ok(())
}

#[derive(Default)]
pub struct FileList {
    pub files: HashMap<String, (u64, u32)>,
    listed: bool,
    path: Option<String>,
    crc: Option<u32>,
    bytes: u128,
}
impl FileList {
    pub fn line(&mut self, text: &str) -> Option<u128> {
        if text == "Files:" {
            self.listed = true;
        } else if self.listed {
            if let Some(path) = text.strip_prefix("  ").filter(|v| !v.starts_with(' ')) {
                self.path = Some(path.to_owned());
                self.crc = None;
            } else if let Some(crc) = text.strip_prefix("    CRC32: ") {
                self.crc = u32::from_str_radix(crc, 16).ok();
            } else if let Some(size) = text
                .strip_prefix("    Size: ")
                .and_then(|s| s.strip_suffix(" bytes"))
                .and_then(|s| s.parse::<u64>().ok())
                && let (Some(path), Some(crc)) = (self.path.take(), self.crc.take())
                && !self.files.contains_key(&path)
            {
                self.files.insert(path, (size, crc));
                self.bytes += u128::from(size);
                return Some(self.bytes);
            }
        }
        None
    }
}

#[derive(Default, PartialEq, Eq)]
pub struct StagedProgress {
    pub on_disk: u128,
    pub prepared: u128,
}

// This is an upper bound on space usable by this release. Nudl can reuse or
// remove staged files as it works. The bound does not estimate temporary peak use.
pub fn staging_capacity(root: &Path) -> io::Result<u128> {
    let existing = FileList::default().staged_progress(root)?.on_disk;
    Ok(u128::from(fs2::available_space(root)?) + existing)
}

impl FileList {
    pub fn staged_progress(&self, root: &Path) -> io::Result<StagedProgress> {
        fn walk(
            list: &FileList,
            dir: &Path,
            relative: &mut String,
            progress: &mut StagedProgress,
        ) -> io::Result<()> {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let prefix_len = relative.len();
                if kind.is_dir() {
                    relative.push_str(&name);
                    relative.push('/');
                    walk(list, &entry.path(), relative, progress)?;
                } else if kind.is_file() && !(prefix_len == 0 && name.ends_with(".ver")) {
                    // Parts can be renamed or removed while nudl unpacks them.
                    let size = match entry.metadata() {
                        Ok(metadata) => metadata.len(),
                        Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                        Err(err) => return Err(err),
                    };
                    progress.on_disk += u128::from(size);
                    relative.push_str(&name);
                    if list
                        .files
                        .get(relative.as_str())
                        .is_some_and(|&(expected, _)| expected == size)
                    {
                        progress.prepared += u128::from(size);
                    }
                }
                relative.truncate(prefix_len);
            }
            Ok(())
        }
        let mut progress = StagedProgress::default();
        walk(self, root, &mut String::new(), &mut progress)?;
        Ok(progress)
    }

    pub fn listed_bytes(&self) -> u128 {
        self.bytes
    }
}

#[derive(Debug)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub crc: u32,
}
#[derive(Debug)]
pub struct Manifest {
    pub manifest: Entry,
    pub files: Vec<Entry>,
    pub total: u128,
}

fn segment(text: &str) -> bool {
    if text.is_empty()
        || matches!(text, "." | "..")
        || text.ends_with(['.', ' '])
        || text
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        return false;
    }
    let stem = text
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn parse_manifest(text: &str, name: String, car: Option<&Car>) -> Result<Manifest> {
    let mut lines = text.lines();
    let header = lines
        .next()
        .context("The firmware manifest is empty.")?
        .split('|')
        .collect::<Vec<_>>();
    let ["+", _, version, brand, id, _, "1"] = header.as_slice() else {
        bail!("Invalid firmware manifest header.");
    };
    ensure!(
        segment(id)
            && format!("{id}.ver") == name
            && !version.is_empty()
            && car.is_none_or(|c| {
                c.id == *id
                    && brand_code(&c.brand) == Some(*brand)
                    && c.versions.first().is_some_and(|v| v == version)
            }),
        "The firmware manifest does not match the selected release."
    );
    let mut seen = HashSet::from([name.to_lowercase()]);
    let mut parents = HashMap::new();
    let mut files = Vec::new();
    let length = text.len() as u64;
    let mut total = u128::from(length);
    for line in lines {
        let fields = line.split('|').collect::<Vec<_>>();
        let [location, file, _, crc, size, "1"] = fields.as_slice() else {
            bail!("Invalid firmware file entry.");
        };
        let mut parts = location.split('\\');
        ensure!(
            parts.next() == Some(*id) && segment(file),
            "The firmware manifest contains an invalid vehicle ID or path."
        );
        let mut path = String::new();
        for part in parts {
            ensure!(
                segment(part),
                "The firmware manifest contains an unsafe folder name."
            );
            path.push_str(part);
            let key = path.to_lowercase();
            ensure!(
                !seen.contains(&key) && parents.get(&key).is_none_or(|old| old == &path),
                "The firmware manifest contains conflicting paths."
            );
            parents.entry(key).or_insert_with(|| path.clone());
            path.push('/');
        }
        path.push_str(file);
        let key = path.to_lowercase();
        ensure!(
            !parents.contains_key(&key) && seen.insert(key),
            "The firmware manifest contains conflicting paths."
        );
        let size = size.parse::<u64>().context("Invalid firmware file size")?;
        files.push(Entry {
            path,
            size,
            crc: crc.parse::<i32>().context("Invalid firmware checksum")? as u32,
        });
        total += u128::from(size);
    }
    ensure!(!files.is_empty(), "The firmware manifest lists no files.");
    Ok(Manifest {
        manifest: Entry {
            path: name,
            size: length,
            crc: 0,
        },
        files,
        total,
    })
}

fn checked_path(root: &Path, entry: &Entry) -> Result<PathBuf> {
    let mut path = root.to_owned();
    let mut parts = entry.path.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("Missing firmware file: {}", entry.path))?;
        let valid = if parts.peek().is_some() {
            meta.is_dir()
        } else {
            meta.is_file() && meta.len() == entry.size
        };
        ensure!(valid, "Incomplete or unsafe firmware file: {}", entry.path);
    }
    Ok(path)
}

pub fn manifest(root: &Path, car: Option<&Car>) -> Result<Manifest> {
    ensure!(
        fs::symlink_metadata(root)?.is_dir(),
        "Choose a real folder, not a symbolic link."
    );
    let mut result = None;
    for child in fs::read_dir(root)? {
        let child = child?;
        if child
            .path()
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("ver"))
        {
            continue;
        }
        ensure!(
            result.is_none(),
            "The folder must contain exactly one .ver file at its root."
        );
        ensure!(
            child.file_type()?.is_file(),
            "The firmware manifest must be a regular file."
        );
        let name = child
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Invalid manifest name."))?;
        let mut text = String::new();
        File::open(child.path())?
            .take(1024 * 1024 + 1)
            .read_to_string(&mut text)?;
        ensure!(
            text.len() <= 1024 * 1024,
            "The firmware manifest is too large."
        );
        result = Some(parse_manifest(&text, name, car)?);
    }
    let result = result.context("The folder must contain exactly one .ver file at its root.")?;
    for file in &result.files {
        checked_path(root, file)?;
    }
    Ok(result)
}

fn system_entry(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_string_lossy().to_ascii_lowercase().as_str(),
        "system volume information"
            | "$recycle.bin"
            | ".spotlight-v100"
            | ".fseventsd"
            | ".trashes"
            | ".temporaryitems"
    )
}

pub fn has_contents(root: &Path, usb: bool) -> Result<bool> {
    ensure!(
        fs::symlink_metadata(root)?.is_dir(),
        "Choose a real folder, not a symbolic link."
    );
    for item in fs::read_dir(root)? {
        if !usb || !system_entry(&item?.file_name()) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn check_usb_capacity(root: &Path, bytes: u128) -> Result<()> {
    ensure!(
        u128::from(fs2::total_space(root)?) >= bytes,
        "This USB is too small for the firmware, even after clearing it. No files were deleted."
    );
    Ok(())
}

pub fn clear_usb(root: cap_std::fs::Dir) -> Result<()> {
    // Delete relative to the open directory, never by a drive letter that may be reused.
    #[cfg(unix)]
    use cap_std::fs::MetadataExt;
    #[cfg(unix)]
    let device = root.dir_metadata()?.dev();
    for entry in root.entries()?.collect::<io::Result<Vec<_>>>()? {
        let name = entry.file_name();
        if system_entry(&name) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            #[cfg(unix)]
            {
                clear_directory(&root.open_dir(&name)?, device)?;
                root.remove_dir(&name)?;
            }
            #[cfg(windows)]
            root.remove_dir_all(&name)?;
        } else {
            root.remove_file(&name)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn clear_directory(dir: &cap_std::fs::Dir, device: u64) -> Result<()> {
    use cap_std::fs::MetadataExt;
    ensure!(
        dir.dir_metadata()?.dev() == device,
        "A different filesystem is mounted inside the USB."
    );
    for entry in dir.entries()?.collect::<io::Result<Vec<_>>>()? {
        let name = entry.file_name();
        if entry.file_type()?.is_dir() {
            clear_directory(&dir.open_dir(&name)?, device)?;
            dir.remove_dir(&name)?;
        } else {
            dir.remove_file(&name)?;
        }
    }
    Ok(())
}

pub fn preflight(root: &Path, bytes: u128, usb: bool) -> Result<()> {
    ensure!(
        !has_contents(root, usb)?,
        "{}",
        if usb {
            "This USB contains files. Choose Overwrite the USB, or select another drive."
        } else {
            "Choose an empty folder. nudlr does not overwrite local files."
        }
    );
    ensure!(
        u128::from(fs2::available_space(root)?) >= bytes,
        "Not enough free space. The package needs at least {bytes} bytes."
    );
    Ok(())
}

pub fn copy_entry(
    from: &Path,
    to: &Path,
    entry: &Entry,
    dirs: &mut HashSet<PathBuf>,
) -> Result<()> {
    let source = checked_path(from, entry)?;
    let mut target = to.to_owned();
    let mut parts = entry.path.split('/').peekable();
    while let Some(part) = parts.next() {
        target.push(part);
        if parts.peek().is_some() {
            if dirs.insert(target.clone()) {
                fs::create_dir(&target)?;
            }
            ensure!(
                fs::symlink_metadata(&target)?.is_dir(),
                "A destination folder changed during copying."
            );
        }
    }
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .with_context(|| format!("Cannot create {} without overwriting", entry.path))?;
    ensure!(
        io::copy(&mut input, &mut output)? == entry.size,
        "A staged file changed during copying: {}",
        entry.path
    );
    output.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests;
