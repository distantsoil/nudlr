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
    shared: bool,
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
      @{ root=($p.DriveLetter + ':\'); device=$pnp; volume=$v.UniqueId; fs=[string]$v.FileSystem; label=$v.FileSystemLabel; shared=($parts.Count -gt 1) }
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
async fn volumes() -> Result<Vec<Volume>> {
    use plist::{Dictionary, Value};
    async fn diskutil(args: &[&str]) -> Result<Dictionary> {
        let output = run(
            command("/usr/sbin/diskutil").args(args),
            &CancellationToken::new(),
            |_| {},
            |_| {},
        )
        .await?;
        Ok(plist::from_bytes(output.as_bytes())?)
    }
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
fn linux_volumes(json: &str) -> Result<Vec<Volume>> {
    #[derive(Deserialize)]
    struct List {
        blockdevices: Vec<Disk>,
    }
    #[derive(Deserialize)]
    struct Disk {
        path: String,
        #[serde(rename = "type")]
        kind: String,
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
    let mut volumes = Vec::new();
    for disk in serde_json::from_str::<List>(json)?.blockdevices {
        if disk.kind != "disk" || disk.tran.as_deref() != Some("usb") {
            continue;
        }
        let mut mounts = Vec::new();
        mounted(&disk, &mut mounts);
        if mounts.iter().any(|(_, root)| {
            !["/run/media/", "/media/", "/mnt/"]
                .iter()
                .any(|prefix| root.starts_with(prefix))
                || root.split('/').any(|part| matches!(part, "." | ".."))
        }) {
            continue;
        }
        let shared = mounts.len() > 1;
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
                    shared,
                });
            }
        }
    }
    Ok(volumes)
}

// NAME is required: without a tree column lsblk prints partitions as flat
// top-level entries, so mounted partitions would be skipped.
#[cfg(target_os = "linux")]
const LSBLK_COLUMNS: &str = "NAME,PATH,TYPE,TRAN,FSTYPE,MOUNTPOINTS,LABEL,UUID,MAJ:MIN";

#[cfg(target_os = "linux")]
async fn volumes() -> Result<Vec<Volume>> {
    linux_volumes(
        &run(
            command("lsblk").args(["--json", "--output", LSBLK_COLUMNS]),
            &CancellationToken::new(),
            |_| {},
            |_| {},
        )
        .await?,
    )
}

pub async fn drives() -> Result<Vec<Drive>> {
    let mut drives = Vec::new();
    for volume in volumes().await? {
        let Ok(space) = fs2::available_space(&volume.root) else {
            continue;
        };
        let id = serde_json::to_string(&(
            &volume.root,
            &volume.device,
            &volume.partition,
            &volume.volume,
        ))?;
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
        "Unmount other filesystems inside the USB before overwriting it."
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
        let result = linux_volumes(data)?;
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|v| v.device == "/dev/sdb" && v.shared));
        assert_eq!(result[0].root, Path::new("/run/media/user/USB 64GB"));
        Ok(())
    }
}
