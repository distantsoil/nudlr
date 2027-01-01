use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::stock::{command, run};

#[derive(Clone, Deserialize)]
struct Volume {
    root: PathBuf,
    device: String,
    volume: String,
    #[serde(default)]
    partition: Option<String>,
    #[serde(default)]
    fs: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    disk_sequence: Option<u64>,
    shared: bool,
}

impl Volume {
    fn id(&self) -> Result<String> {
        Ok(serde_json::to_string(&(
            &self.root,
            &self.device,
            &self.partition,
            &self.volume,
            self.disk_sequence,
        ))?)
    }
}

#[derive(Clone, Serialize)]
pub struct Drive {
    pub id: String,
    pub root: PathBuf,
    pub fs: String,
    pub label: String,
    pub available: String,
    #[serde(skip)]
    volume: Volume,
}

impl Drive {
    pub fn can_format(&self) -> bool {
        !self.volume.shared
            && self.volume.partition.is_some()
            && (!cfg!(target_os = "linux")
                || self.volume.disk_sequence.is_some()
                    && removable_mount(&self.volume.root.to_string_lossy()))
    }

    fn is_format_result(&self, source: &Volume, label: &str) -> bool {
        self.volume.device == source.device
            && self.volume.partition == source.partition
            && self.volume.disk_sequence == source.disk_sequence
            && self.fs == "exfat"
            && self.label.eq_ignore_ascii_case(label)
            && self.can_format()
    }
}

#[cfg(windows)]
fn powershell(script: &str) -> Result<tokio::process::Command> {
    let exe =
        PathBuf::from(std::env::var_os("SystemRoot").context("Missing Windows system directory")?)
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let mut cmd = command(exe);
    cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &format!("$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); {script}")]);
    Ok(cmd)
}

#[cfg(windows)]
async fn volumes() -> Result<Vec<Volume>> {
    let script = r#"
$volumes = @(foreach($d in Get-Disk | Where-Object { $_.BusType -eq 'USB' -and -not $_.IsBoot -and -not $_.IsSystem }) {
  $pnp = (Get-CimInstance Win32_DiskDrive -Filter ('Index = ' + $d.Number)).PNPDeviceID
  if (!$pnp) { continue }
  $parts = @(Get-Partition -DiskNumber $d.Number | Where-Object { $_.DriveLetter -match '^[A-Z]$' })
  foreach($p in $parts) {
    $v = Get-Volume -DriveLetter $p.DriveLetter
    if ($v.UniqueId) {
      @{ root=($p.DriveLetter + ':\'); device=$pnp; partition=[string]$p.PartitionNumber; volume=$v.UniqueId; fs=[string]$v.FileSystem; label=$v.FileSystemLabel; shared=($parts.Count -gt 1) }
    }
  }
}); ConvertTo-Json -InputObject $volumes -Compress"#;
    Ok(serde_json::from_str(
        &run(
            &mut powershell(script)?,
            &CancellationToken::new(),
            |_| {},
            |_| {},
        )
        .await?,
    )?)
}

#[cfg(target_os = "macos")]
async fn diskutil(args: &[&str]) -> Result<plist::Dictionary> {
    let output = usb_command(command("/usr/sbin/diskutil").args(args)).await?;
    Ok(plist::from_bytes(output.as_bytes())?)
}

#[cfg(target_os = "macos")]
async fn volumes() -> Result<Vec<Volume>> {
    use plist::Value;
    let list = diskutil(&["list", "-plist", "external", "physical"]).await?;
    let mut result = Vec::new();
    for disk in list
        .get("AllDisksAndPartitions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_dictionary)
    {
        let Some(device) = disk.get("DeviceIdentifier").and_then(Value::as_string) else {
            continue;
        };
        let mut mounted = Vec::new();
        let mut partitions = 0;
        let parts = disk.get("Partitions").and_then(Value::as_array);
        for part in parts
            .into_iter()
            .flatten()
            .filter_map(Value::as_dictionary)
            .chain(parts.is_none().then_some(disk))
        {
            let Some(id) = part.get("DeviceIdentifier").and_then(Value::as_string) else {
                continue;
            };
            let info = diskutil(&["info", "-plist", id]).await?;
            let get = |key| info.get(key).and_then(Value::as_string);
            let Some(root) = get("MountPoint").filter(|s| s.starts_with("/Volumes/")) else {
                continue;
            };
            partitions += 1;
            let Some(volume) = get("VolumeUUID").or_else(|| get("DiskUUID")) else {
                continue;
            };
            if get("BusProtocol") == Some("USB") {
                mounted.push(Volume {
                    root: root.into(),
                    device: device.to_owned(),
                    volume: volume.to_owned(),
                    partition: Some(id.to_owned()),
                    fs: get("FilesystemType").map(str::to_owned),
                    label: get("VolumeName").map(str::to_owned),
                    disk_sequence: None,
                    shared: false,
                });
            }
        }
        for mut volume in mounted {
            volume.shared = partitions > 1;
            result.push(volume);
        }
    }
    Ok(result)
}

#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
struct List {
    blockdevices: Vec<Disk>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
struct Disk {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    size: u64,
    tran: Option<String>,
    fstype: Option<String>,
    label: Option<String>,
    uuid: Option<String>,
    #[serde(rename = "maj:min")]
    numbers: Option<String>,
    mountpoints: Option<Vec<Option<String>>>,
    #[serde(default)]
    children: Vec<Disk>,
}

#[cfg(any(target_os = "linux", test))]
fn mounted<'a>(disk: &'a Disk, mounts: &mut Vec<(&'a Disk, &'a str)>) {
    mounts.extend(
        disk.mountpoints
            .iter()
            .flatten()
            .flatten()
            .filter(|root| !root.is_empty())
            .map(|root| (disk, root.as_str())),
    );
    for child in &disk.children {
        mounted(child, mounts);
    }
}

/// The main partition of each USB disk that has nothing mounted. Other filesystems are
/// left alone so an external system disk is not offered for formatting.
#[cfg(any(target_os = "linux", test))]
fn linux_unmounted(json: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for disk in serde_json::from_str::<List>(json)?.blockdevices {
        let mut mounts = Vec::new();
        mounted(&disk, &mut mounts);
        if disk.kind != "disk" || disk.tran.as_deref() != Some("usb") || !mounts.is_empty() {
            continue;
        }
        let main = disk.children.iter().max_by_key(|part| part.size);
        let main = main.unwrap_or(&disk);
        if matches!(main.fstype.as_deref(), Some("vfat" | "exfat" | "ntfs")) {
            parts.push(main.path.clone());
        }
    }
    Ok(parts)
}

fn mount_parts(root: &str) -> Vec<&str> {
    let mut parts: Vec<_> = root.split('/').filter(|part| !part.is_empty()).collect();
    // Fedora Atomic desktops keep /home and /mnt under /var.
    if matches!(parts[..], ["var", "home" | "mnt", ..]) {
        parts.remove(0);
    }
    parts
}

/// Where people mount their own drives. A drive mounted anywhere else can be used but not formatted.
fn removable_mount(root: &str) -> bool {
    matches!(
        mount_parts(root)[..],
        ["home", _, _, ..] | ["run", "media", _, ..] | ["media" | "mnt", _, ..]
    )
}

/// True if the running system uses this mount, including swap, which lsblk shows as `[SWAP]`.
#[cfg(any(target_os = "linux", test))]
fn system_mount(root: &str) -> bool {
    let parts = mount_parts(root);
    !root.starts_with('/')
        || parts.iter().any(|part| matches!(*part, "." | ".."))
        || match parts[..] {
            [] | ["home"] | ["home", _] => true,
            ["run", "media", _, ..] => false,
            [top, ..] => matches!(
                top,
                "bin"
                    | "boot"
                    | "cdrom"
                    | "dev"
                    | "efi"
                    | "etc"
                    | "gnu"
                    | "lib"
                    | "lib32"
                    | "lib64"
                    | "nix"
                    | "opt"
                    | "ostree"
                    | "proc"
                    | "root"
                    | "run"
                    | "sbin"
                    | "snap"
                    | "sys"
                    | "sysroot"
                    | "tmp"
                    | "usr"
                    | "var"
            ),
        }
}

#[cfg(any(target_os = "linux", test))]
fn linux_volumes(json: &str, disk_sequence: impl Fn(&str) -> Option<u64>) -> Result<Vec<Volume>> {
    let mut volumes = Vec::new();
    for disk in serde_json::from_str::<List>(json)?.blockdevices {
        if disk.kind != "disk" || disk.tran.as_deref() != Some("usb") {
            continue;
        }
        let mut mounts = Vec::new();
        mounted(&disk, &mut mounts);
        // One system mount rules out the whole disk.
        if mounts.iter().any(|(_, root)| system_mount(root)) {
            continue;
        }
        let shared = mounts.len() > 1;
        let disk_sequence = disk_sequence(&disk.path);
        for (part, root) in mounts {
            if let (Some(uuid), Some(numbers)) = (&part.uuid, &part.numbers)
                && matches!(part.kind.as_str(), "part" | "disk")
            {
                volumes.push(Volume {
                    root: root.into(),
                    device: disk.path.clone(),
                    volume: format!("{uuid}:{numbers}"),
                    partition: Some(part.path.clone()),
                    fs: part.fstype.clone(),
                    label: part.label.clone(),
                    disk_sequence,
                    shared,
                });
            }
        }
    }
    Ok(volumes)
}

#[cfg(target_os = "linux")]
fn linux_disk_sequence(device: &str) -> Option<u64> {
    let name = Path::new(device).strip_prefix("/dev").ok()?.file_name()?;
    let path = Path::new("/sys/class/block").join(name).join("diskseq");
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

// NAME is required: without a tree column lsblk prints partitions as flat
// top-level entries, so mounted partitions would be skipped.
#[cfg(target_os = "linux")]
const LSBLK_COLUMNS: &str = "NAME,PATH,TYPE,SIZE,TRAN,FSTYPE,MOUNTPOINTS,LABEL,UUID,MAJ:MIN";

#[cfg(target_os = "linux")]
async fn lsblk() -> Result<String> {
    usb_command(command("lsblk").args(["--json", "--bytes", "--output", LSBLK_COLUMNS])).await
}

#[cfg(target_os = "linux")]
async fn volumes() -> Result<Vec<Volume>> {
    linux_volumes(&lsblk().await?, linux_disk_sequence)
}

/// Lists USB drives, first mounting any that the desktop shows but has not mounted.
/// KDE, for example, waits until the drive is opened in the file manager.
#[cfg(target_os = "linux")]
pub async fn connected() -> Result<Vec<Drive>> {
    let mut failed = None;
    for part in linux_unmounted(&lsblk().await?)? {
        let mut mount = command("udisksctl");
        mount.args(["mount", "-b", &part, "--no-user-interaction"]);
        if let Err(error) = usb_command(&mut mount).await {
            failed = Some(error.context(format!("Could not mount the USB drive {part}")));
        }
    }
    let drives = drives().await?;
    match failed {
        Some(error) if drives.is_empty() => Err(error),
        _ => Ok(drives),
    }
}

#[cfg(not(target_os = "linux"))]
pub use drives as connected;

/// A cheap value that changes when a USB drive is plugged in or removed. On Linux it leaves
/// out mount points, so unmounting a stick to eject it does not make nudlr mount it again.
#[cfg(target_os = "linux")]
pub async fn fingerprint() -> Result<String> {
    linux_fingerprint(
        &usb_command(command("lsblk").args(["--json", "--output", "NAME,TRAN,FSTYPE,UUID"]))
            .await?,
    )
}

#[cfg(any(target_os = "linux", test))]
fn linux_fingerprint(json: &str) -> Result<String> {
    let mut list: serde_json::Value = serde_json::from_str(json)?;
    let disks = list["blockdevices"]
        .as_array_mut()
        .context("Could not read the list of drives")?;
    disks.retain(|disk| disk["tran"] == "usb");
    Ok(serde_json::to_string(disks)?)
}

#[cfg(target_os = "macos")]
pub async fn fingerprint() -> Result<String> {
    let mut volumes = std::fs::read_dir("/Volumes")?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    volumes.sort();
    Ok(volumes.join("/"))
}

#[cfg(windows)]
pub async fn fingerprint() -> Result<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        safe fn GetLogicalDrives() -> u32;
    }
    Ok(GetLogicalDrives().to_string())
}

pub async fn drives() -> Result<Vec<Drive>> {
    let mut drives = Vec::new();
    for volume in volumes().await? {
        let Ok(space) = fs2::available_space(&volume.root) else {
            continue;
        };
        let id = volume.id()?;
        drives.push(Drive {
            id,
            root: volume.root.clone(),
            fs: volume
                .fs
                .as_deref()
                .unwrap_or("unknown")
                .to_ascii_lowercase(),
            label: volume
                .label
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("USB drive")
                .to_owned(),
            available: space.to_string(),
            volume,
        });
    }
    Ok(drives)
}

pub async fn selected(id: &str) -> Result<Drive> {
    drives()
        .await?
        .into_iter()
        .find(|drive| drive.id == id)
        .context("That USB drive is no longer mounted. Reconnect it and select it again.")
}

async fn usb_command(cmd: &mut tokio::process::Command) -> Result<String> {
    run(cmd, &CancellationToken::new(), |_| {}, |_| {}).await
}

pub async fn format_exfat(id: &str) -> Result<Drive> {
    let current = selected(id).await?;
    ensure!(
        current.can_format(),
        "Select a USB device that nudlr can identify safely for formatting."
    );
    let random = uuid::Uuid::new_v4().simple().to_string();
    let label = format!("NUDLR{}", &random[..6]).to_ascii_uppercase();
    let volume = &current.volume;
    format_volume(volume, &label).await?;
    for _ in 0..5 {
        if let Some(drive) = drives()
            .await?
            .into_iter()
            .find(|drive| drive.is_format_result(volume, &label))
        {
            return Ok(drive);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    anyhow::bail!("The formatted USB could not be located. Remount it and select it again.")
}

#[cfg(windows)]
async fn format_volume(volume: &Volume, label: &str) -> Result<()> {
    let script = r#"
$target = @(foreach($d in Get-Disk | Where-Object { $_.BusType -eq 'USB' -and -not $_.IsBoot -and -not $_.IsSystem }) {
  $pnp = (Get-CimInstance Win32_DiskDrive -Filter ('Index = ' + $d.Number)).PNPDeviceID
  if ($pnp -ne $env:NUDLR_FORMAT_DEVICE) { continue }
  $parts = @(Get-Partition -DiskNumber $d.Number | Where-Object { $_.DriveLetter -match '^[A-Z]$' })
  if ($parts.Count -ne 1 -or [string]$parts[0].PartitionNumber -ne $env:NUDLR_FORMAT_PARTITION) { continue }
  $v = Get-Volume -DriveLetter $parts[0].DriveLetter
  if ($v.UniqueId -eq $env:NUDLR_FORMAT_VOLUME) { $v }
})
if ($target.Count -ne 1) { throw 'The selected USB volume changed.' }
Format-Volume -InputObject $target[0] -FileSystem exFAT -NewFileSystemLabel $env:NUDLR_FORMAT_LABEL -Confirm:$false | Out-Null"#;
    usb_command(
        powershell(script)?
            .env("NUDLR_FORMAT_DEVICE", &volume.device)
            .env(
                "NUDLR_FORMAT_PARTITION",
                volume
                    .partition
                    .as_deref()
                    .context("Missing USB partition")?,
            )
            .env("NUDLR_FORMAT_VOLUME", &volume.volume)
            .env("NUDLR_FORMAT_LABEL", label),
    )
    .await?;
    Ok(())
}

#[cfg(target_os = "macos")]
async fn format_volume(volume: &Volume, label: &str) -> Result<()> {
    let part = volume
        .partition
        .as_deref()
        .context("Missing USB volume identifier")?;
    let info = diskutil(&["info", "-plist", part]).await?;
    let get = |key| info.get(key).and_then(plist::Value::as_string);
    ensure!(
        get("BusProtocol") == Some("USB")
            && get("MountPoint").map(Path::new) == Some(volume.root.as_path())
            && get("VolumeUUID").or_else(|| get("DiskUUID")) == Some(volume.volume.as_str()),
        "The selected USB volume changed."
    );
    usb_command(command("/usr/sbin/diskutil").args(["eraseVolume", "ExFAT", label, part])).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn format_volume(volume: &Volume, label: &str) -> Result<()> {
    let part = volume
        .partition
        .as_deref()
        .context("Missing USB partition")?;
    let (uuid, _) = volume
        .volume
        .split_once(':')
        .context("Missing USB filesystem identity")?;
    let sequence = volume
        .disk_sequence
        .context("Could not identify this USB device for formatting")?;
    let check_disk = || {
        ensure!(
            linux_disk_sequence(&volume.device) == Some(sequence),
            "The selected USB device changed."
        );
        Ok(())
    };
    check_no_nested_mounts(&volume.root).await?;
    let info = usb_command(command("udisksctl").args(["info", "-b", part])).await?;
    let object = info
        .lines()
        .next()
        .and_then(|line| line.strip_suffix(':'))
        .context("Could not identify the USB volume in UDisks")?;
    let path = object
        .strip_prefix("/org/freedesktop/UDisks2/")
        .filter(|path| path.starts_with("block_devices/"))
        .context("Could not identify the USB block device in UDisks")?;
    let service = "org.freedesktop.UDisks2";
    let interface = "org.freedesktop.UDisks2.Block";
    let check_identity = || async {
        let identity = usb_command(command("busctl").args([
            "get-property",
            service,
            object,
            interface,
            "IdUUID",
        ]))
        .await?;
        ensure!(
            identity
                .trim()
                .eq_ignore_ascii_case(&format!("s \"{uuid}\"")),
            "The selected USB volume changed."
        );
        check_disk()
    };
    check_identity().await?;
    usb_command(command("udisksctl").args(["unmount", "-p", path])).await?;
    check_identity().await?;
    usb_command(command("busctl").args([
        "--timeout=120s",
        "call",
        service,
        object,
        interface,
        "Format",
        "sa{sv}",
        "exfat",
        "1",
        "label",
        "s",
        label,
    ]))
    .await?;
    check_disk()?;
    // Successful formatting changes the UUID. Mount the same block object for re-identification.
    if let Err(error) = usb_command(command("udisksctl").args(["mount", "-p", path])).await {
        // A desktop automounter may already have mounted it.
        if !drives()
            .await?
            .iter()
            .any(|drive| drive.is_format_result(volume, label))
        {
            return Err(error).context("The USB was formatted. Mount it before retrying");
        }
    }
    Ok(())
}

pub fn in_drive(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let path = path.to_string_lossy();
        path.strip_prefix(r"\\?\")
            .unwrap_or(&path)
            .to_ascii_lowercase()
            .starts_with(&root.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

#[cfg(target_os = "linux")]
pub async fn check_no_nested_mounts(root: &Path) -> Result<()> {
    let mounts = run(
        command("findmnt")
            .args([
                "--submounts",
                "--raw",
                "--noheadings",
                "--output",
                "TARGET",
                "--mountpoint",
            ])
            .arg(root),
        &CancellationToken::new(),
        |_| {},
        |_| {},
    )
    .await
    .context("Could not check for other filesystems mounted inside the USB")?;
    ensure!(
        mounts.lines().count() == 1,
        "Unmount other filesystems inside the USB before preparing it."
    );
    Ok(())
}

async fn os_eject(volume: &Volume) -> Result<()> {
    let cancel = CancellationToken::new();
    #[cfg(windows)]
    {
        let script = r#"
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class NudlrDevice {
  [DllImport("cfgmgr32.dll", CharSet=CharSet.Unicode)]
  public static extern uint CM_Locate_DevNodeW(out uint dev, string id, uint flags);
  [DllImport("cfgmgr32.dll", CharSet=CharSet.Unicode)]
  public static extern uint CM_Request_Device_EjectW(uint dev, out uint veto, StringBuilder name, uint length, uint flags);
}
'@
[uint32]$node=0; [uint32]$veto=0
$result=[NudlrDevice]::CM_Locate_DevNodeW([ref]$node,$env:NUDLR_EJECT_DEVICE,0)
if($result -ne 0){ throw 'The USB device is no longer available.' }
$name=[Text.StringBuilder]::new(512)
$result=[NudlrDevice]::CM_Request_Device_EjectW($node,[ref]$veto,$name,512,0)
if($result -ne 0){ throw ('Windows did not eject the drive (status ' + $result + ', veto ' + $veto + '). Close open files and retry.') }"#;
        run(
            powershell(script)?.env("NUDLR_EJECT_DEVICE", &volume.device),
            &cancel,
            |_| {},
            |_| {},
        )
        .await?;
    }
    #[cfg(target_os = "macos")]
    run(
        command("/usr/sbin/diskutil").args(["eject", &volume.device]),
        &cancel,
        |_| {},
        |_| {},
    )
    .await?;
    #[cfg(target_os = "linux")]
    {
        let part = volume
            .partition
            .as_deref()
            .context("No Linux USB partition selected")?;
        run(
            command("udisksctl").args(["unmount", "-b", part, "--no-user-interaction"]),
            &cancel,
            |_| {},
            |_| {},
        )
        .await?;
        if run(
            command("udisksctl").args(["power-off", "-b", &volume.device, "--no-user-interaction"]),
            &cancel,
            |_| {},
            |_| {},
        )
        .await
        .is_err()
        {
            anyhow::bail!(
                "The volume was unmounted but not powered off. Use your desktop’s Safely Remove command."
            );
        }
    }
    Ok(())
}

pub async fn eject(drive: &Drive) -> Result<()> {
    let current = selected(&drive.id).await?;
    ensure!(
        !current.volume.shared,
        "This device has multiple mounted volumes. Use the operating system to eject the whole device."
    );
    os_eject(&current.volume).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn excludes_external_boot_disks_and_marks_shared_devices() -> Result<()> {
        let data = r#"{"blockdevices":[{"name":"sda","path":"/dev/sda","type":"disk","tran":"usb","mountpoints":["/"]},{"name":"sdb","path":"/dev/sdb","type":"disk","tran":"usb","mountpoints":[null],"children":[{"name":"sdb1","path":"/dev/sdb1","type":"part","tran":"usb","fstype":"exfat","label":"USB 64GB","uuid":"first","maj:min":"8:1","mountpoints":["/run/media/user/USB 64GB"]},{"name":"sdb2","path":"/dev/sdb2","type":"part","tran":"usb","uuid":"second","maj:min":"8:2","mountpoints":["/media/OTHER"]}]}]}"#;
        let result = linux_volumes(data, |_| Some(1))?;
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|v| v.device == "/dev/sdb" && v.shared));
        assert_eq!(result[0].root, Path::new("/run/media/user/USB 64GB"));
        Ok(())
    }

    #[test]
    fn lists_usb_at_any_mount_point_unless_its_disk_runs_the_system() -> Result<()> {
        let roots = |mounts: &[&str]| -> Result<Vec<PathBuf>> {
            let parts: Vec<_> = mounts.iter().enumerate().map(|(i, root)| serde_json::json!({"path":format!("/dev/sdb{}", i + 1),"type":"part","tran":null,"fstype":"exfat","label":"USB 64GB","uuid":"6B33-F1BF","maj:min":format!("8:{}", 17 + i),"mountpoints":[root]})).collect();
            let data = serde_json::json!({"blockdevices":[{"path":"/dev/sdb","type":"disk","tran":"usb","mountpoints":[null],"children":parts}]});
            Ok(linux_volumes(&data.to_string(), |_| Some(1))?
                .into_iter()
                .map(|volume| volume.root)
                .collect())
        };
        let usb = "/home/user/Documents/USB64";
        for (root, formattable) in [
            (usb, true),
            ("/var/home/user/USB64", true),
            ("/run/media/user/USB64", true),
            ("/media/USB64", true),
            ("/mnt/usb", true),
            ("/mnt", false),
            ("/data/usb", false),
            ("/usb", false),
        ] {
            assert_eq!(roots(&[root])?, [Path::new(root)]);
            assert_eq!(removable_mount(root), formattable, "{root}");
        }
        for system in [
            "/",
            "/boot",
            "/boot/efi",
            "/efi",
            "/usr",
            "/var",
            "/var/lib/docker",
            "/nix/store",
            "/home",
            "/home/user",
            "/home/user/",
            "/var/home",
            "/var/home/user",
            "/run/archiso/bootmnt",
            "/cdrom",
            "[SWAP]",
            "/home/user/../other",
        ] {
            assert!(roots(&[system])?.is_empty(), "{system}");
            assert!(roots(&[usb, system])?.is_empty(), "{system}");
        }
        Ok(())
    }

    #[test]
    fn notices_usb_sticks_but_not_other_disks() -> Result<()> {
        let list = |disks: &str| linux_fingerprint(&format!(r#"{{"blockdevices":[{disks}]}}"#));
        let internal = r#"{"name":"nvme0n1","tran":"nvme","fstype":null,"uuid":null}"#;
        // udev fills in the filesystem shortly after the partition first appears.
        let new = r#"{"name":"sdb","tran":"usb","children":[{"name":"sdb1","tran":null,"fstype":null,"uuid":null}]}"#;
        let ready = r#"{"name":"sdb","tran":"usb","children":[{"name":"sdb1","tran":null,"fstype":"exfat","uuid":"1"}]}"#;
        assert_eq!(list("")?, list(internal)?);
        assert_ne!(list("")?, list(new)?);
        assert_ne!(list(new)?, list(ready)?);
        Ok(())
    }

    #[test]
    fn mounts_only_the_main_partition_of_unmounted_usb_sticks() -> Result<()> {
        let part = |path: &str, size: u64, fs: &str, root: Option<&str>| serde_json::json!({"path":path,"type":"part","size":size,"tran":null,"fstype":fs,"mountpoints":[root]});
        let disk = |path: &str, tran: &str, fs: Option<&str>, children: Vec<serde_json::Value>| serde_json::json!({"path":path,"type":"disk","size":100,"tran":tran,"fstype":fs,"mountpoints":[],"children":children});
        let data = serde_json::json!({"blockdevices":[
            disk("/dev/sda", "usb", None, vec![part("/dev/sda1", 1, "vfat", None), part("/dev/sda2", 99, "exfat", None)]),
            disk("/dev/sdb", "usb", Some("vfat"), vec![]),
            disk("/dev/sdc", "usb", None, vec![part("/dev/sdc1", 99, "exfat", None), part("/dev/sdc2", 1, "vfat", Some("/media/USED"))]),
            disk("/dev/sdd", "usb", None, vec![part("/dev/sdd1", 1, "vfat", None), part("/dev/sdd2", 99, "ext4", None)]),
            disk("/dev/sde", "usb", None, vec![]),
            disk("/dev/nvme0n1", "nvme", None, vec![part("/dev/nvme0n1p1", 99, "ntfs", None)]),
        ]});
        assert_eq!(
            linux_unmounted(&data.to_string())?,
            ["/dev/sda2", "/dev/sdb"]
        );
        Ok(())
    }

    #[test]
    fn recognizes_only_the_confirmed_volume_after_formatting() {
        let before = Volume {
            root: "/media/OLD".into(),
            device: "/dev/sdb".into(),
            volume: "old:8:1".into(),
            partition: Some("/dev/sdb1".into()),
            fs: Some("vfat".into()),
            label: Some("OLD".into()),
            disk_sequence: Some(10),
            shared: false,
        };
        let mut after = Drive {
            id: "new".into(),
            root: "/media/NUDLR000001".into(),
            fs: "exfat".into(),
            label: "NUDLR000001".into(),
            available: "200".into(),
            volume: Volume {
                volume: "new:8:1".into(),
                ..before.clone()
            },
        };
        assert!(after.is_format_result(&before, "NUDLR000001"));
        assert!(!after.is_format_result(&before, "NUDLR000002"));
        let swapped = Volume {
            disk_sequence: Some(11),
            ..before.clone()
        };
        assert_ne!(before.id().unwrap(), swapped.id().unwrap());
        assert!(!after.is_format_result(&swapped, "NUDLR000001"));
        #[cfg(target_os = "linux")]
        {
            after.volume.disk_sequence = None;
            assert!(!after.can_format());
            after.volume.disk_sequence = before.disk_sequence;
        }
        after.volume.shared = true;
        assert!(!after.can_format());
        assert!(!after.is_format_result(&before, "NUDLR000001"));
        after.volume.shared = false;
        after.volume.partition = Some("/dev/sdb2".into());
        assert!(!after.is_format_result(&before, "NUDLR000001"));
    }
}
