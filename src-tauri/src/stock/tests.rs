use super::*;

#[test]
fn distinguishes_temporary_download_failures_from_unsafe_retries() {
    let classify = |message: &str| download_issue(&anyhow::anyhow!("{message}"), false);
    assert_eq!(
        classify("HTTP request error: Network is unreachable (os error 101)"),
        DownloadIssue::Offline
    );
    assert_eq!(
        classify("error sending request: connection reset by peer"),
        DownloadIssue::Connection
    );
    assert_eq!(
        classify("HTTP status server error (503 Service Unavailable)"),
        DownloadIssue::Connection
    );
    assert_eq!(
        classify("HTTP status client error (404 Not Found)"),
        DownloadIssue::Other
    );
    assert_eq!(classify("No space left on device"), DownloadIssue::Storage);
    let changed = anyhow::anyhow!("Selected version is no longer available")
        .context(DownloadIssue::ReleaseChanged);
    assert_eq!(
        download_issue(&changed, false),
        DownloadIssue::ReleaseChanged
    );
    assert_eq!(download_issue(&changed, true), DownloadIssue::Stopped);
}

#[cfg(target_os = "linux")]
#[test]
fn host_tools_do_not_inherit_appimage_libraries() {
    let kept = |value: &str| outside_appdir(value.as_ref(), Path::new("/tmp/.mount_nudlr"));
    assert_eq!(
        kept("/tmp/.mount_nudlr/usr/lib/:/tmp/.mount_nudlr/lib64/:"),
        Some("".into())
    );
    assert_eq!(
        kept("/tmp/.mount_nudlr/usr/bin/:/usr/local/bin:/usr/bin"),
        Some("/usr/local/bin:/usr/bin".into())
    );
    assert_eq!(
        kept("/tmp/.mount_nudlr//usr/lib/gio/modules"),
        Some("".into())
    );
    assert_eq!(kept("/tmp/.mount_nudlr2/lib:/usr/lib"), None);
}

const NAME: &str = "EV6_DEMO.ver";
const HEADER: &str = "+|26Q2|EV6.1|KM|EV6_DEMO|1|1\n";
const FILE: &str = "EV6_DEMO\\payload|map.tar|1|-873187034|9|1\n";

fn car_json(code: &str, versions: &[&str]) -> serde_json::Value {
    serde_json::json!({"brand":"KM","destPath":"EV6_DEMO","dvcName":"EV6\u{a0}Demo","downloadCode":code,
        "platformCode":"GEN5_WIDE","mediaType":"USB","swVers":versions})
}
fn cars(rows: &[serde_json::Value]) -> Result<Vec<Car>> {
    catalog(&serde_json::json!({"cars":rows}).to_string(), "kia", "US")
}

#[test]
fn accepts_long_opaque_codes_and_rejects_ambiguity_from_aliases_or_changed_release() -> Result<()> {
    let row = car_json(&"x".repeat(550), &["EV6.1", "EV6.ALTERNATE"]);
    let list = cars(&[row.clone(), car_json("old", &[])])?;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "EV6 Demo");
    assert_eq!(list[0].versions.len(), 2);
    exact_release(&list, &list[0])?;
    assert!(
        exact_release(
            &cars(&[row, car_json("other", &["EV6.2", "EV6.1"])])?,
            &list[0]
        )
        .is_err()
    );
    assert!(
        exact_release(
            &cars(&[car_json("changed", &["EV6.1", "EV6.ALTERNATE"])])?,
            &list[0]
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn sums_file_sizes_when_the_header_total_is_zero() -> Result<()> {
    let mut list = FileList::default();
    for text in [
        "Size: 0 bytes",
        "Files:",
        "  payload/map.tar",
        "    CRC32: CBF43926",
        "    Size: 9 bytes",
        "  big.tar",
        "    CRC32: 00000000",
    ] {
        list.line(text);
    }
    assert_eq!(
        list.line("    Size: 9007199254740993 bytes"),
        Some(9007199254741002)
    );
    let manifest = parse_manifest(&format!("{HEADER}{FILE}"), NAME.to_owned(), None)?;
    let entry = &manifest.files[0];
    assert_eq!(list.files.get(&entry.path), Some(&(entry.size, entry.crc)));
    Ok(())
}

#[test]
fn staging_progress_counts_raw_parts_separately_from_prepared_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let folder = root.path().join("payload");
    fs::create_dir(&folder)?;
    fs::write(root.path().join(NAME), format!("{HEADER}{FILE}"))?;
    fs::write(folder.join("map.tar.nudl_extract"), b"123")?;
    fs::write(folder.join("map.z01"), b"12345")?;
    fs::write(folder.join("map.tar"), b"12")?;
    let mut files = FileList::default();
    for text in [
        "Size: 0 bytes",
        "Files:",
        "  payload/map.tar",
        "    CRC32: CBF43926",
        "    Size: 9 bytes",
    ] {
        files.line(text);
    }
    let sample = files.staged_progress(root.path())?;
    assert_eq!(
        (sample.on_disk, sample.prepared, files.listed_bytes()),
        (10, 0, 9)
    );
    fs::rename(
        folder.join("map.tar.nudl_extract"),
        folder.join("extracted"),
    )?;
    fs::remove_file(folder.join("map.z01"))?;
    fs::remove_file(folder.join("extracted"))?;
    fs::write(folder.join("map.tar"), b"123456789")?;
    let sample = files.staged_progress(root.path())?;
    assert_eq!((sample.on_disk, sample.prepared), (9, 9));
    Ok(())
}

#[test]
fn rejects_unsafe_manifests_before_copying() {
    for file in [
        String::new(),
        FILE.replace("payload", ".."),
        FILE.replace("map.tar", "NUL.tar"),
        FILE.replace("map.tar", "COM¹.tar"),
        format!("{FILE}{}", FILE.replace("map.tar", "MAP.tar")),
        format!("{FILE}EV6_DEMO|payload|1|0|0|1\n"),
    ] {
        assert!(
            parse_manifest(&format!("{HEADER}{file}"), NAME.to_owned(), None).is_err(),
            "{file}"
        );
    }
}

#[test]
fn preserves_manifest_layout_without_overwriting_or_copying_partial_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir_all(source.join("payload"))?;
    fs::create_dir(&destination)?;
    fs::write(source.join("payload/map.tar"), b"123456789")?;
    fs::write(source.join("other.nudl_download"), b"partial")?;
    fs::write(source.join(NAME), format!("{HEADER}{FILE}"))?;
    let info = manifest(&source, None)?;
    preflight(&destination, info.total, false)?;
    let mut dirs = HashSet::new();
    copy_entry(&source, &destination, &info.files[0], &mut dirs)?;
    assert!(copy_entry(&source, &destination, &info.files[0], &mut dirs).is_err());
    assert!(!destination.join(NAME).exists());
    copy_entry(&source, &destination, &info.manifest, &mut dirs)?;
    assert_eq!(manifest(&destination, None)?.total, info.total);
    assert_eq!(fs::read(destination.join("payload/map.tar"))?, b"123456789");
    assert!(!destination.join("other.nudl_download").exists());
    assert!(preflight(&destination, info.total, false).is_err());
    fs::write(destination.join("other.ver"), format!("{HEADER}{FILE}"))?;
    assert!(manifest(&destination, None).is_err());
    Ok(())
}

#[test]
fn overwrite_clears_existing_usb_files_but_preserves_system_entries() -> Result<()> {
    let root = tempfile::tempdir()?;
    let usb = root.path().join("usb");
    fs::create_dir_all(usb.join("old-update/nested"))?;
    fs::create_dir(usb.join("System Volume Information"))?;
    fs::write(usb.join("System Volume Information/system"), b"keep")?;
    fs::write(usb.join("old-update/nested/file"), b"old")?;
    fs::write(usb.join("old.ver"), b"old manifest")?;
    fs::write(root.path().join("unrelated"), b"outside drive")?;

    assert!(has_contents(&usb, true)?);
    assert!(preflight(&usb, 0, true).is_err());
    assert!(check_usb_capacity(&usb, u128::MAX).is_err());
    assert_eq!(fs::read(usb.join("old.ver"))?, b"old manifest");

    clear_usb(cap_std::fs::Dir::open_ambient_dir(
        &usb,
        cap_std::ambient_authority(),
    )?)?;
    preflight(&usb, 0, true)?;
    assert!(preflight(&usb, 0, false).is_err());
    assert!(!usb.join("old-update").exists());
    assert!(!usb.join("old.ver").exists());
    assert_eq!(
        fs::read(usb.join("System Volume Information/system"))?,
        b"keep"
    );
    assert_eq!(fs::read(root.path().join("unrelated"))?, b"outside drive");
    Ok(())
}

#[cfg(unix)]
#[test]
fn overwrite_does_not_follow_symlinks_outside_the_selected_root() -> Result<()> {
    let root = tempfile::tempdir()?;
    let usb = root.path().join("usb");
    let outside = root.path().join("outside");
    fs::create_dir_all(usb.join("nested"))?;
    fs::create_dir(&outside)?;
    fs::write(outside.join("keep"), b"keep")?;
    std::os::unix::fs::symlink(&outside, usb.join("nested/link"))?;
    clear_usb(cap_std::fs::Dir::open_ambient_dir(
        &usb,
        cap_std::ambient_authority(),
    )?)?;
    assert!(fs::read_dir(&usb)?.next().is_none());
    assert_eq!(fs::read(outside.join("keep"))?, b"keep");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_cannot_report_a_successful_transfer() -> Result<()> {
    let cancel = CancellationToken::new();
    #[cfg(windows)]
    let mut child = {
        let mut cmd = command("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-Command",
            "Write-Output 'started'; Start-Sleep -Seconds 10",
        ]);
        cmd
    };
    #[cfg(unix)]
    let mut child = {
        let mut cmd = command("sh");
        cmd.args(["-c", "echo started; exec sleep 10"]);
        cmd
    };
    let error = run(
        &mut child,
        &cancel,
        |line| {
            if line == "started" {
                cancel.cancel();
            }
        },
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "Stopped.");
    Ok(())
}
