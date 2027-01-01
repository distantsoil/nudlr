#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod archive;
mod stock;
mod usb;

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use stock::{Car, DownloadIssue, Manifest, REGIONS, VERSION, command, run};
use usb::Drive;

type Response<T> = Result<T, String>;
fn message(error: anyhow::Error) -> String {
    format!("{error:#}")
}

#[derive(Clone, Deserialize, Serialize)]
struct Job {
    car: Car,
    stage: Uuid,
    ready: bool,
}

struct App {
    root: PathBuf,
    runtime: tempfile::TempDir,
    data: Mutex<Data>,
    activity: Mutex<Option<CancellationToken>>,
    warning: Option<String>,
}
#[derive(Default)]
struct Data {
    exe: Option<PathBuf>,
    job: Option<Job>,
    catalog: Vec<Car>,
    chosen: Option<Car>,
    local_folder: Option<PathBuf>,
    archive: Option<Arc<archive::Session>>,
    archive_ids: HashSet<String>,
    verified: Option<Drive>,
    update: Option<Update>,
    log: String,
}

struct Activity<'a> {
    app: &'a App,
    cancel: CancellationToken,
}
impl Drop for Activity<'_> {
    fn drop(&mut self) {
        *self.app.activity.lock().unwrap() = None;
    }
}
impl App {
    fn begin(&self) -> Result<Activity<'_>> {
        let mut slot = self.activity.lock().unwrap();
        ensure!(slot.is_none(), "Wait for the current operation to finish.");
        let cancel = CancellationToken::new();
        *slot = Some(cancel.clone());
        Ok(Activity { app: self, cancel })
    }
    fn save(&self, job: Job) -> Result<()> {
        stock::atomic_write(&self.root.join("job.json"), &serde_json::to_vec(&job)?)?;
        self.data.lock().unwrap().job = Some(job);
        Ok(())
    }
    fn note(&self, handle: &AppHandle, line: &str) {
        let mut data = self.data.lock().unwrap();
        data.log.push_str(line);
        data.log.push('\n');
        if data.log.len() > 12_000 {
            let start = data.log.ceil_char_boundary(data.log.len() - 12_000);
            data.log.drain(..start);
        }
        let _ = handle.emit("log", &data.log);
    }
    fn staged(&self, job: &Job) -> PathBuf {
        self.root.join("staging").join(job.stage.to_string())
    }
    async fn tool(&self, handle: &AppHandle, token: &CancellationToken) -> Result<PathBuf> {
        let found = self.data.lock().unwrap().exe.clone();
        if let Some(path) = found {
            return Ok(path);
        }
        phase(handle, "Checking the downloader", VERSION);
        let path = stock::engine(&self.root, self.runtime.path(), token).await?;
        self.data.lock().unwrap().exe = Some(path.clone());
        Ok(path)
    }
    async fn list(
        &self,
        handle: &AppHandle,
        brand: &str,
        region: &str,
        token: &CancellationToken,
    ) -> Result<Vec<Car>> {
        ensure!(
            stock::brand_code(brand).is_some() && REGIONS.contains(&region),
            "Choose a brand and the car’s original market."
        );
        let tool = self.tool(handle, token).await?;
        let mut cmd = command(tool);
        cmd.args(["list", "-b", brand, "-r", region, "-o", "json-raw"]);
        let output = tokio::time::timeout(
            Duration::from_secs(60),
            run(&mut cmd, token, |_| {}, |line| self.note(handle, line)),
        )
        .await
        .context("The public catalog request timed out")??;
        stock::catalog(&output, brand, region)
    }
    async fn verify(
        &self,
        handle: &AppHandle,
        folder: &Path,
        car: Option<&Car>,
        token: &CancellationToken,
    ) -> Result<Manifest> {
        let manifest = stock::manifest(folder, car)?;
        let tool = self.tool(handle, token).await?;
        run(
            command(tool).arg("verify").arg("-d").arg(folder),
            token,
            |_| {},
            |line| self.note(handle, line),
        )
        .await?;
        Ok(manifest)
    }
}

fn phase(app: &AppHandle, message: impl AsRef<str>, detail: impl AsRef<str>) {
    let _ = app.emit(
        "phase",
        serde_json::json!({"message":message.as_ref(),"detail":detail.as_ref()}),
    );
}

#[tauri::command]
fn state(data: State<'_, App>) -> serde_json::Value {
    let current = data.data.lock().unwrap();
    serde_json::json!({"job":current.job, "regions":REGIONS, "logText":current.log, "startupWarning":data.warning, "version":env!("CARGO_PKG_VERSION"), "downloaderVersion":VERSION})
}

#[tauri::command]
async fn engine(app: AppHandle, state: State<'_, App>) -> Response<&'static str> {
    let work = state.begin().map_err(message)?;
    state.tool(&app, &work.cancel).await.map_err(message)?;
    Ok(VERSION)
}

#[tauri::command]
async fn catalog(
    app: AppHandle,
    state: State<'_, App>,
    brand: String,
    region: String,
) -> Response<Vec<Car>> {
    let work = state.begin().map_err(message)?;
    {
        let mut data = state.data.lock().unwrap();
        data.chosen = None;
        data.catalog.clear();
    }
    let cars = state
        .list(&app, &brand, &region, &work.cancel)
        .await
        .map_err(message)?;
    state.data.lock().unwrap().catalog.clone_from(&cars);
    Ok(cars)
}

#[tauri::command]
fn select(state: State<'_, App>, index: usize) -> Response<serde_json::Value> {
    let _work = state.begin().map_err(message)?;
    let mut data = state.data.lock().unwrap();
    let car = data
        .catalog
        .get(index)
        .ok_or("Select a vehicle from the current list.")?
        .clone();
    stock::exact_release(&data.catalog, &car).map_err(message)?;
    let ready = data
        .job
        .as_ref()
        .is_some_and(|job| job.ready && job.car == car);
    data.chosen = Some(car.clone());
    Ok(serde_json::json!({"car":car,"ready":ready}))
}

async fn fetch_stock(
    state: &App,
    app: &AppHandle,
    fresh: bool,
    resume: bool,
    cancel: &CancellationToken,
) -> Result<Job> {
    let (car, previous) = {
        let data = state.data.lock().unwrap();
        let car = if resume {
            data.job.as_ref().map(|job| &job.car)
        } else {
            data.chosen.as_ref()
        };
        (
            car.cloned().context("Select a release first.")?,
            data.job.clone(),
        )
    };
    let resumable = previous.filter(|job| job.car == car && !fresh);
    let job = Job {
        car,
        stage: resumable.map_or_else(Uuid::new_v4, |job| job.stage),
        ready: false,
    };
    let mut delays = [5, 15, 30].into_iter().enumerate();
    loop {
        let error = match fetch_stock_attempt(state, app, &job, cancel).await {
            Ok(job) => return Ok(job),
            Err(error) => error,
        };
        let issue = stock::download_issue(&error, cancel.is_cancelled());
        if !matches!(issue, DownloadIssue::Connection | DownloadIssue::Offline) {
            return Err(error);
        }
        let Some((attempt, delay)) = delays.next() else {
            return Err(error.context(issue));
        };
        state.note(
            app,
            &format!("Stock download retry {}: {error:#}", attempt + 1),
        );
        let _ = app.emit(
            "stock-retry",
            serde_json::json!({
                "attempt": attempt + 1, "delay": delay, "issue": issue,
            }),
        );
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DownloadIssue::Stopped.into()),
            _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
        }
    }
}

async fn fetch_stock_attempt(
    state: &App,
    app: &AppHandle,
    job: &Job,
    cancel: &CancellationToken,
) -> Result<Job> {
    let car = &job.car;
    phase(app, "Confirming the exact release", "");
    let catalog = state.list(app, &car.brand, &car.region, cancel).await?;
    stock::exact_release(&catalog, car).context(DownloadIssue::ReleaseChanged)?;
    let folder = state.staged(job);
    fs::create_dir_all(&folder)?;
    state.save(job.clone())?;
    let staging_capacity = stock::staging_capacity(&folder)?;
    let tool = state.tool(app, cancel).await?;
    phase(
        app,
        "Downloading stock firmware",
        "The USB has not been changed.",
    );
    let transfer = cancel.child_token();
    let mut insufficient = false;
    let files = Mutex::new(stock::FileList::default());
    let mut cmd = command(tool);
    cmd.args([
        "download",
        "-b",
        &car.brand,
        "-r",
        &car.region,
        "-m",
        &car.id,
        "-n",
        &car.name,
        "-v",
        &car.selected,
        "-o",
    ])
    .arg(&folder);
    let result = {
        let process = run(
            &mut cmd,
            &transfer,
            |line| {
                if let Some(bytes) = files.lock().unwrap().line(line)
                    && bytes > staging_capacity
                {
                    insufficient = true;
                    transfer.cancel();
                }
            },
            |line| state.note(app, line),
        );
        tokio::pin!(process);
        let mut ticks = tokio::time::interval(Duration::from_secs(2));
        let mut previous = None;
        let mut changed_at = Instant::now();
        let manifest_path = folder.join(format!("{}.ver", car.id));
        loop {
            tokio::select! {
                biased;
                result = &mut process => break result,
                _ = ticks.tick() => {
                    let files = files.lock().unwrap();
                    let Ok(sample) = files.staged_progress(&folder) else { continue };
                    if previous.as_ref() != Some(&sample) { changed_at = Instant::now(); }
                    let bytes = files.listed_bytes();
                    let total = (bytes > 0 && manifest_path.is_file()).then_some(bytes as f64);
                    let inactive = changed_at.elapsed() >= Duration::from_secs(20);
                    let _ = app.emit("staging-progress", serde_json::json!({
                        "onDisk": sample.on_disk as f64, "prepared": sample.prepared as f64, "total":total, "inactive":inactive
                    }));
                    previous = Some(sample);
                }
            }
        }
    };
    let files = files.into_inner().unwrap();
    if insufficient {
        return Err(DownloadIssue::Storage.into());
    }
    result?;
    phase(app, "Checking the downloaded files", "");
    let manifest = state
        .verify(app, &folder, Some(car), cancel)
        .await
        .context(DownloadIssue::Verification)?;
    if manifest.files.len() != files.files.len()
        || manifest
            .files
            .iter()
            .any(|entry| files.files.get(&entry.path) != Some(&(entry.size, entry.crc)))
    {
        return Err(anyhow::anyhow!("The manifest and nudl file list differ")
            .context(DownloadIssue::Verification));
    }
    let mut job = job.clone();
    job.ready = true;
    state.save(job.clone())?;
    Ok(job)
}

#[derive(Serialize)]
struct DownloadFailure {
    issue: DownloadIssue,
    job: Option<Job>,
}

#[tauri::command]
async fn download(
    app: AppHandle,
    state: State<'_, App>,
    fresh: bool,
    resume: bool,
) -> Result<Job, DownloadFailure> {
    let failure = |error: anyhow::Error, stopped| {
        state.note(&app, &format!("Stock download: {error:#}"));
        DownloadFailure {
            issue: stock::download_issue(&error, stopped),
            job: state.data.lock().unwrap().job.clone(),
        }
    };
    let work = state.begin().map_err(|error| failure(error, false))?;
    fetch_stock(&state, &app, fresh, resume, &work.cancel)
        .await
        .map_err(|error| failure(error, work.cancel.is_cancelled()))
}

#[tauri::command]
fn stop(state: State<'_, App>) {
    if let Some(cancel) = state.activity.lock().unwrap().as_ref() {
        cancel.cancel();
    }
}

#[tauri::command]
async fn drives(state: State<'_, App>) -> Response<Vec<Drive>> {
    let _work = state.begin().map_err(message)?;
    usb::connected().await.map_err(message)
}

#[tauri::command]
async fn usb_fingerprint() -> Response<String> {
    usb::fingerprint().await.map_err(message)
}

#[tauri::command]
async fn inspect_drive(state: State<'_, App>, id: String) -> Response<serde_json::Value> {
    let _work = state.begin().map_err(message)?;
    let drive = usb::selected(&id).await.map_err(message)?;
    let occupied = stock::has_contents(&drive.root, true).map_err(message)?;
    let can_format = drive.can_format();
    Ok(serde_json::json!({"drive":drive,"occupied":occupied,"canFormat":can_format}))
}

fn check_local_folder(path: &Path, drives: &[Drive], bytes: u128) -> Result<()> {
    ensure!(
        path.canonicalize().context("Choose an existing folder.")? == path,
        "The destination changed. Choose the folder again."
    );
    ensure!(
        !drives.iter().any(|drive| usb::in_drive(path, &drive.root)),
        "Use the USB destination option for removable USB media."
    );
    stock::preflight(path, bytes, false)
}

#[tauri::command]
async fn pick_folder(app: AppHandle, state: State<'_, App>) -> Response<Option<PathBuf>> {
    let _work = state.begin().map_err(message)?;
    state.data.lock().unwrap().local_folder = None;
    let selected = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Choose an empty folder for the stock firmware")
            .blocking_pick_folder()
    })
    .await
    .map_err(|error| error.to_string())?;
    let Some(selected) = selected else {
        return Ok(None);
    };
    let path = selected.into_path().map_err(|error| error.to_string())?;
    let folder = path.canonicalize().map_err(|error| error.to_string())?;
    let drives = usb::drives().await.map_err(message)?;
    check_local_folder(&folder, &drives, 0).map_err(message)?;
    // Only the native picker can authorize a local write, never a path from the webview.
    state.data.lock().unwrap().local_folder = Some(folder);
    Ok(Some(path))
}

#[test]
fn local_folder_must_still_be_empty_after_download() -> Result<()> {
    let root = tempfile::tempdir()?;
    let folder = root.path().join("Stock update");
    fs::create_dir(&folder)?;
    let selected = folder.canonicalize()?;
    check_local_folder(&selected, &[], 0)?;

    let other = folder.join("other file");
    fs::write(&other, b"keep")?;
    assert!(check_local_folder(&selected, &[], 1).is_err());
    assert_eq!(fs::read(&other)?, b"keep");
    fs::rename(&folder, root.path().join("moved"))?;
    assert!(check_local_folder(&selected, &[], 1).is_err());
    Ok(())
}

async fn guard(drive: Option<&Drive>, token: &CancellationToken) -> Result<()> {
    ensure!(!token.is_cancelled(), "Stopped.");
    if let Some(drive) = drive {
        let live = usb::selected(&drive.id).await?;
        ensure!(
            live.fs == drive.fs,
            "The USB filesystem changed. Select the drive again."
        );
    }
    Ok(())
}

async fn confirm_overwrite(app: &AppHandle, drive: &Drive) -> Result<bool> {
    let app = app.clone();
    let warning = format!(
        "Permanently delete the existing files on {} ({}) and replace them with this firmware?\n\nBack up anything you want to keep. The drive will not be formatted.",
        drive.label,
        drive.root.display()
    );
    Ok(tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .message(warning)
            .title("Overwrite the USB?")
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Delete files and copy".into(),
                "Cancel".into(),
            ))
            .blocking_show()
    })
    .await?)
}

async fn confirm_format(app: &AppHandle, drive: &Drive) -> Result<bool> {
    let app = app.clone();
    let warning = format!(
        "Formatting {} ({}) as exFAT will permanently erase all data on this USB volume. Back up anything you want to keep.",
        drive.label,
        drive.root.display()
    );
    Ok(tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .message(warning)
            .title("Erase and format the USB?")
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Erase and format".into(),
                "Leave drive alone".into(),
            ))
            .blocking_show()
    })
    .await?)
}

async fn export_stock(
    app: &AppHandle,
    state: &App,
    id: Option<String>,
    overwrite: bool,
    format: bool,
    cancel: &CancellationToken,
) -> Result<Option<serde_json::Value>> {
    ensure!(
        !(overwrite || format) || id.is_some(),
        "Select a USB drive before preparing it."
    );
    ensure!(!(overwrite && format), "Choose one way to prepare the USB.");
    let job = {
        let mut data = state.data.lock().unwrap();
        data.verified = None;
        data.job
            .as_ref()
            .filter(|job| job.ready)
            .cloned()
            .context("Download and check the stock package first.")?
    };
    let mut drive = if let Some(id) = id {
        ensure!(
            job.car.media == "USB",
            "This firmware is not listed for USB media. Save it to a local folder instead."
        );
        let drive = usb::selected(&id).await?;
        ensure!(format || drive.fs == "exfat", "Choose an exFAT drive.");
        ensure!(
            !format || drive.can_format(),
            "Select a USB device that nudlr can identify safely for formatting."
        );
        Some(drive)
    } else {
        None
    };
    let mut destination = if let Some(drive) = &drive {
        drive.root.clone()
    } else {
        state
            .data
            .lock()
            .unwrap()
            .local_folder
            .take()
            .context("Choose an empty folder for the stock firmware.")?
    };
    phase(app, "Rechecking the staged files", "");
    let folder = state.staged(&job);
    let manifest = state.verify(app, &folder, Some(&job.car), cancel).await?;
    guard(drive.as_ref(), cancel).await?;
    if format {
        let selected = drive
            .as_ref()
            .context("Select a USB drive before formatting it.")?;
        ensure!(
            !usb::in_drive(&folder.canonicalize()?, &destination)
                && !usb::in_drive(&state.root.canonicalize()?, &destination),
            "nudlr's files are on the selected USB. Choose another drive."
        );
        stock::check_usb_capacity(&destination, manifest.total)?;
        if !confirm_format(app, selected).await? {
            return Ok(None);
        }
        ensure!(!cancel.is_cancelled(), "Stopped.");
        phase(
            app,
            "Formatting the USB as exFAT",
            "Leave the drive connected.",
        );
        let formatted = usb::format_exfat(&selected.id).await
            .context("Could not finish preparing the USB. Check the volume in your operating system before retrying")?;
        destination = formatted.root.clone();
        drive = Some(formatted);
        guard(drive.as_ref(), cancel).await?;
    }
    if let Some(drive) = &drive
        && overwrite
        && stock::has_contents(&destination, true)?
    {
        ensure!(
            !usb::in_drive(&folder.canonicalize()?, &destination),
            "The staged firmware is on the selected USB. Choose another drive."
        );
        stock::check_usb_capacity(&destination, manifest.total)?;
        if !confirm_overwrite(app, drive).await? {
            return Ok(None);
        }
        let root = cap_std::fs::Dir::open_ambient_dir(&destination, cap_std::ambient_authority())?;
        guard(Some(drive), cancel).await?;
        #[cfg(target_os = "linux")]
        {
            usb::check_no_nested_mounts(&destination).await?;
            guard(Some(drive), cancel).await?;
        }
        stock::check_usb_capacity(&destination, manifest.total)?;
        phase(app, "Clearing the USB", "Leave the drive connected.");
        tauri::async_runtime::spawn_blocking(move || stock::clear_usb(root))
            .await?
            .context("Could not clear the USB. Some files may already have been deleted")?;
        guard(Some(drive), cancel).await?;
    }
    if drive.is_some() {
        stock::preflight(&destination, manifest.total, true)?;
    } else {
        check_local_folder(&destination, &usb::drives().await?, manifest.total)?;
    }
    let count = manifest.files.len() + 1;
    let mut dirs = HashSet::new();
    for (i, file) in manifest
        .files
        .into_iter()
        .chain([manifest.manifest])
        .enumerate()
    {
        guard(drive.as_ref(), cancel).await?;
        phase(
            app,
            format!("Copying file {} of {count}", i + 1),
            "Leave the destination connected.",
        );
        let from = folder.clone();
        let to = destination.clone();
        dirs = tauri::async_runtime::spawn_blocking(move || {
            stock::copy_entry(&from, &to, &file, &mut dirs)?;
            Ok::<_, anyhow::Error>(dirs)
        })
        .await?
        .context("The copy was not verified. Use an empty destination when you retry")?;
    }
    phase(app, "Verifying the copied files", "");
    state
        .verify(app, &destination, Some(&job.car), cancel)
        .await
        .context("The copy was not verified. Use an empty destination when you retry")?;
    guard(drive.as_ref(), cancel).await?;
    let result =
        serde_json::json!({"destination":destination,"usb":drive.is_some(),"brand":job.car.brand});
    state.data.lock().unwrap().verified = drive;
    Ok(Some(result))
}

#[tauri::command]
async fn export(
    app: AppHandle,
    state: State<'_, App>,
    id: Option<String>,
    overwrite: bool,
    format: Option<bool>,
) -> Response<Option<serde_json::Value>> {
    let work = state.begin().map_err(message)?;
    export_stock(
        &app,
        &state,
        id,
        overwrite,
        format.unwrap_or(false),
        &work.cancel,
    )
    .await
    .map_err(message)
}

#[tauri::command]
async fn verify_usb(app: AppHandle, state: State<'_, App>, id: String) -> Response<Drive> {
    let work = state.begin().map_err(message)?;
    state.data.lock().unwrap().verified = None;
    let drive = usb::selected(&id).await.map_err(message)?;
    phase(&app, "Checking the USB files", "");
    state
        .verify(&app, &drive.root, None, &work.cancel)
        .await
        .map_err(message)?;
    guard(Some(&drive), &work.cancel).await.map_err(message)?;
    state.data.lock().unwrap().verified = Some(drive.clone());
    Ok(drive)
}

#[tauri::command]
async fn eject(app: AppHandle, state: State<'_, App>) -> Response<String> {
    let _work = state.begin().map_err(message)?;
    let drive = state
        .data
        .lock()
        .unwrap()
        .verified
        .clone()
        .ok_or("Verify the USB drive before ejecting.")?;
    phase(
        &app,
        "Waiting for the operating system to eject the USB",
        "",
    );
    usb::eject(&drive).await.map_err(message)?;
    state.data.lock().unwrap().verified = None;
    Ok(drive.label)
}

async fn archive_request<T>(
    cancel: &CancellationToken,
    request: impl Future<Output = Result<T>>,
) -> Response<T> {
    tokio::select! {
        _ = cancel.cancelled() => Err("Stopped.".into()),
        result = tokio::time::timeout(Duration::from_secs(35), request) => result
            .map_err(|_| "The archive did not respond in time.")?
            .map_err(message),
    }
}

#[tauri::command]
async fn archive_connect(
    state: State<'_, App>,
    host: String,
    token: String,
) -> Response<serde_json::Value> {
    let work = state.begin().map_err(message)?;
    let (session, can_download) =
        archive_request(&work.cancel, archive::Session::connect(&host, &token)).await?;
    let result = serde_json::json!({"origin":session.origin(), "canDownload":can_download});
    let mut data = state.data.lock().unwrap();
    data.archive_ids.clear();
    data.archive = Some(Arc::new(session));
    Ok(result)
}

#[tauri::command]
fn archive_disconnect(state: State<'_, App>) -> Response<()> {
    let _work = state.begin().map_err(message)?;
    let mut data = state.data.lock().unwrap();
    data.archive = None;
    data.archive_ids.clear();
    Ok(())
}

#[tauri::command]
async fn archive_search(
    state: State<'_, App>,
    brand: String,
    region: String,
    query: String,
    offset: usize,
) -> Response<archive::Search> {
    let work = state.begin().map_err(message)?;
    if (!brand.is_empty() && stock::brand_code(&brand).is_none())
        || query.len() > 800
        || region.len() > 2
        || !region.bytes().all(|b| b.is_ascii_uppercase())
    {
        return Err("Check the brand, two-letter market code, and search text.".into());
    }
    let session = {
        let mut data = state.data.lock().unwrap();
        data.archive_ids.clear();
        data.archive.clone().ok_or("Connect to an archive first.")?
    };
    let results = archive_request(
        &work.cancel,
        session.search(&brand, &region, &query, offset),
    )
    .await?;
    state.data.lock().unwrap().archive_ids.extend(
        results
            .packages
            .iter()
            .filter(|row| row.complete)
            .map(|row| row.id.clone()),
    );
    Ok(results)
}

#[tauri::command]
async fn archive_save(
    app: AppHandle,
    state: State<'_, App>,
    package: Option<String>,
) -> Response<Option<PathBuf>> {
    let work = state.begin().map_err(message)?;
    let session = {
        let data = state.data.lock().unwrap();
        if package
            .as_ref()
            .is_some_and(|id| !data.archive_ids.contains(id))
        {
            return Err("Choose a complete stock release from the current results.".into());
        }
        data.archive.clone().ok_or("Connect to an archive first.")?
    };
    let client = if package.is_none() {
        Some(archive_request(&work.cancel, session.platform_client()).await?)
    } else {
        None
    };
    let name = match &client {
        Some(file) => file.name.clone(),
        None => archive::tar_name(package.as_deref().unwrap()),
    };
    let picker = app.clone();
    let destination = tauri::async_runtime::spawn_blocking(move || {
        picker
            .dialog()
            .file()
            .set_title("Save archive download")
            .set_file_name(name)
            .blocking_save_file()
    })
    .await
    .map_err(|error| error.to_string())?;
    let Some(destination) = destination else {
        return Ok(None);
    };
    let destination = destination.into_path().map_err(|error| error.to_string())?;
    let name = destination.file_name().ok_or("Choose a filename.")?;
    let parent = destination
        .parent()
        .ok_or("Choose a destination folder.")?
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if usb::drives()
        .await
        .map_err(message)?
        .iter()
        .any(|drive| usb::in_drive(&parent, &drive.root))
    {
        return Err("Choose a folder on your computer, not a removable USB drive.".into());
    }
    let destination = parent.join(name);
    let response = match &client {
        Some(file) => archive_request(&work.cancel, session.client_binary(file)).await?,
        None => {
            archive_request(&work.cancel, session.stock_tar(package.as_deref().unwrap())).await?
        }
    };
    archive::save(
        response,
        &destination,
        client.as_ref(),
        &work.cancel,
        |received, total| {
            let _ = app.emit(
                "transfer-progress",
                serde_json::json!({"received":received, "total":total}),
            );
        },
    )
    .await
    .map_err(message)?;
    Ok(Some(destination))
}

// Runs at startup, so it must not hold the activity slot and block the first click.
#[tauri::command]
async fn check_update(app: AppHandle, state: State<'_, App>) -> Response<Option<String>> {
    let updater = app
        .updater_builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let update = updater.check().await.map_err(|error| match error {
        tauri_plugin_updater::Error::TargetsNotFound(_) => {
            "A new version is out, but this copy cannot update itself. Download the installer from the release page.".into()
        }
        error => format!("Could not check for updates: {error}"),
    })?;
    let version = update.as_ref().map(|update| update.version.clone());
    state.data.lock().unwrap().update = update;
    Ok(version)
}

#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, App>) -> Response<()> {
    let work = state.begin().map_err(message)?;
    let update = state.data.lock().unwrap().update.clone();
    let update = update.ok_or("Check for updates first.")?;
    let (mut received, mut percent) = (0, 0);
    let download = update.download(
        |chunk, total| {
            received += chunk as u64;
            if let Some(total) = total.filter(|total| *total > 0)
                && received * 100 / total != percent
            {
                percent = received * 100 / total;
                let _ = app.emit(
                    "transfer-progress",
                    serde_json::json!({"received":received, "total":total}),
                );
            }
        },
        || {},
    );
    let bytes = tokio::select! {
        _ = work.cancel.cancelled() => return Err("Stopped.".into()),
        result = download => result.map_err(|error| format!("Could not download the update: {error}"))?,
    };
    phase(
        &app,
        "Installing the update",
        "nudlr will reopen when it is done.",
    );
    let _ = app.emit("update-installing", ());
    // On Windows this exits the app and the installer reopens it.
    tauri::async_runtime::spawn_blocking(move || update.install(bytes))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("Could not install the update: {error}"))?;
    app.restart()
}

#[tauri::command]
fn link(key: &str) -> Response<()> {
    let url = match key {
        "nudlr-repo" => "https://github.com/distantsoil/nudlr",
        "wiki" => "https://github.com/distantsoil/nudlr/wiki",
        "nudlr-release" => "https://github.com/distantsoil/nudlr/releases/latest",
        "release" => "https://github.com/chenxiaolong/nudl/releases/tag/v1.4.0",
        "upstream" => "https://github.com/chenxiaolong/nudl",
        "upstream-license" => "https://github.com/chenxiaolong/nudl/blob/v1.4.0/LICENSE",
        "github-sponsors" => "https://github.com/sponsors/distantsoil",
        "kofi" => "https://ko-fi.com/distantsoil",
        "stripe" => "https://donate.stripe.com/00wfZg3Hhgk3bV5eFw3Je00",
        "hyundai" => "https://update.hyundai.com/",
        "kia" => "https://update.kia.com/",
        "genesis" => "https://update.genesis.com/",
        _ => return Err("Unknown link.".into()),
    };
    open::that_detached(url).map_err(|error| error.to_string())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.get_webview_window("main") { let _ = window.unminimize(); let _ = window.set_focus(); }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let root = app.path().app_local_data_dir()?;
            fs::create_dir_all(&root)?;
            let mut data = Data::default();
            let mut warning = None;
            match fs::read(root.join("job.json")) {
                Ok(bytes) => match serde_json::from_slice(&bytes) {
                    Ok(job) => data.job = Some(job),
                    Err(_) => warning = Some("The previous download record could not be read. Existing files were not changed.".into()),
                },
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => warning = Some("Could not open the previous download record.".into()),
                Err(_) => (),
            }
            app.manage(App { root, runtime: tempfile::tempdir()?, data: Mutex::new(data), activity: Mutex::new(None), warning });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event && let Some(state) = window.try_state::<App>()
                && state.activity.lock().unwrap().is_some() {
                api.prevent_close();
                let _ = window.emit("close-blocked", ());
            }
        })
        .invoke_handler(tauri::generate_handler![state, engine, catalog, select, download, stop, drives, usb_fingerprint, inspect_drive, pick_folder, export, verify_usb, eject, archive_connect, archive_disconnect, archive_search, archive_save, check_update, install_update, link])
        .run(tauri::generate_context!())
        .expect("could not start nudlr");
}
