# nudlr

<p align="center">
  <img src="assets/social/nudlr-readme-banner.png" alt="nudlr — stock firmware, without the terminal" width="100%">
</p>

<p align="center">
  <a href="#windows"><img src="assets/buttons/download-windows.svg" alt="Download for Windows x64" height="56"></a>
  <a href="#macos"><img src="assets/buttons/download-macos.svg" alt="Download for macOS, Apple silicon and Intel" height="56"></a>
  <a href="#linux"><img src="assets/buttons/download-linux.svg" alt="Download for Linux x64, DEB and AppImage" height="56"></a>
</p>

<p align="center">
  <a href="https://github.com/sponsors/distantsoil"><img src="https://img.shields.io/badge/Sponsor-GitHub-ea4aaa?style=for-the-badge&amp;logo=githubsponsors&amp;logoColor=white" alt="Sponsor on GitHub" height="28"></a>
  <a href="https://ko-fi.com/distantsoil"><img src="https://img.shields.io/badge/Support-Ko--fi-d13b20?style=for-the-badge&amp;logo=kofi&amp;logoColor=white" alt="Support Mark on Ko-fi" height="28"></a>
  <a href="https://donate.stripe.com/00wfZg3Hhgk3bV5eFw3Je00"><img src="https://img.shields.io/badge/Donate-Stripe-635bcb?style=for-the-badge&amp;logo=stripe&amp;logoColor=white" alt="Donate with Stripe" height="28"></a>
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/built_with-Rust-b7410e?logo=rust" alt="Built with Rust"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0--only-blue" alt="License: AGPL-3.0-only"></a>
  <a href="#windows"><img src="https://img.shields.io/badge/platform-Windows-333" alt="Windows"></a>
  <a href="#macos"><img src="https://img.shields.io/badge/platform-macOS-333?logo=apple" alt="macOS"></a>
  <a href="#linux"><img src="https://img.shields.io/badge/platform-Linux-333?logo=linux&amp;logoColor=white" alt="Linux"></a>
  <a href="https://github.com/distantsoil/nudlr"><img src="https://img.shields.io/badge/source-GitHub-181717?logo=github" alt="nudlr source on GitHub"></a>
</p>

A desktop app built for the [nudl project](https://github.com/chenxiaolong/nudl). Find your Hyundai, Kia, or Genesis and prepare a stock infotainment update USB without using the command line. No account is needed for public downloads.

## Install

Download the latest installers below or browse [GitHub Releases][releases]. The Windows and macOS packages are signed by Mark Crowle-Groves, and the macOS app is notarized by Apple. The Linux packages are unsigned. Check your download against [SHA256SUMS][checksums].

### Windows

Download and run the [Windows x64 Setup installer][windows].

### macOS

Open the [universal macOS DMG][macos] on Apple silicon or Intel and drag **nudlr** to Applications.

Or install it with [Homebrew](https://brew.sh):

```sh
brew install --cask distantsoil/tap/nudlr
```

### Linux

On Debian or Ubuntu, download the [Linux x64 DEB][linux-deb]. On other compatible x64 distributions, download the [Linux x64 AppImage][linux-appimage], mark it executable, and open it. USB handling requires `lsblk`, `findmnt`, and `udisksctl`.

#### Uninstall on Linux

Close nudlr first.

- **DEB:** run `sudo apt remove nudlr`.
- **AppImage:** delete the `nudlr-x86_64.AppImage` file you downloaded. If you or an AppImage launcher added nudlr to the app menu, remove that entry too.

Neither removes nudlr’s saved data, which can include several gigabytes of downloaded firmware and any unfinished download. To delete it as well:

```sh
rm -rf ~/.local/share/com.distantsoil.nudlr
```

Firmware you saved to a USB drive or another folder is not affected.

### Updates

nudlr asks GitHub for a newer release each time it starts and shows **About · Update** when there is one. Open **About** and choose **Update and restart** to install it. You can also check there yourself. Nothing is installed until you choose it, and each update’s signature is checked first. Versions up to 0.1.6 cannot update themselves, so install the next release by hand once.

[releases]: https://github.com/distantsoil/nudlr/releases
[windows]: https://github.com/distantsoil/nudlr/releases/latest/download/nudlr-windows-x64-setup.exe
[macos]: https://github.com/distantsoil/nudlr/releases/latest/download/nudlr-macos-universal.dmg
[linux-deb]: https://github.com/distantsoil/nudlr/releases/latest/download/nudlr-linux-x64.deb
[linux-appimage]: https://github.com/distantsoil/nudlr/releases/latest/download/nudlr-x86_64.AppImage
[checksums]: https://github.com/distantsoil/nudlr/releases/latest/download/SHA256SUMS

## Prepare a USB update

![nudlr showing the stock firmware progress bar and temporary data on disk](docs/screenshots/download.png)

1. **Find your car.** Pick its brand and original market. Match the exact variant and software family to the **Software Version** shown in the car.
2. **Choose where to save it.** Select **Download to this computer** to pick an empty folder. Check the path before starting or select **Change destination**. nudlr downloads to its own storage first, then copies the verified files to your folder automatically. For USB, use an empty exFAT drive or choose to format the selected USB volume as exFAT. Formatting erases all data on that volume. Back it up first.
3. **Download.** Leave nudlr open while it downloads to your computer. The bar tracks the size of prepared firmware files and estimates the time left when enough progress is measured. Temporary files appear in the **on disk** count. nudlr retries temporary connection failures and can resume the same release from its staged files.
4. **Write, verify, and eject.** At **Ready to write to the USB**, choose **Begin**. If you chose to format the volume, confirm the warning before nudlr erases it. Wait for **Safe to remove**, then follow the manufacturer’s update instructions for your model. nudlr does not install anything on the car.

The public downloader offers complete stock releases, including any bundled maps. nudlr verifies the files listed in the release manifest.

File sizes and checksums detect corrupt copies. They do not verify OEM signatures or guarantee compatibility with your vehicle.

## Download sources and credits

- **Public stock firmware:** [Andrew Gunnerson (chenxiaolong)](https://github.com/chenxiaolong) created and maintains [nudl](https://github.com/chenxiaolong/nudl), the Navigation Update Downloader. The app runs the unmodified downloader as a separate program. The downloader gets publicly available firmware from Hyundai Motor Group, not from the private archive. See the [third-party notice](THIRD-PARTY-NOTICES.md) for the exact release, its source code, and its GPL-3.0-only license.
- **Desktop app:** **Mark Crowle-Groves (distantsoil)** built nudlr for the nudl project. [Support Mark on Ko-fi](https://ko-fi.com/distantsoil).

![Updated About nudlr screen: independent private archive, GitHub Sponsors, Ko-fi, and Stripe](docs/screenshots/about-private-archive.png)

## Optional private archive

The private archive is independent of the nudl project. Existing account holders can connect in **Source & tools** using their provider’s HTTPS hostname and API token. No server is preset, and Guided update never uses the archive.

## License

Starting with v0.1.12, nudlr’s original code is licensed under the [GNU Affero General Public License, version 3 only](LICENSE) (`AGPL-3.0-only`). This does not change the Apache-2.0 license granted for copies of earlier releases. See [NOTICE](NOTICE) for credits and [third-party notices](THIRD-PARTY-NOTICES.md) for the separate GPL-3.0-only nudl downloader.

## Build from source

Install Node.js 22+, Rust 1.94+, and the [Tauri 2 platform prerequisites](https://v2.tauri.app/start/prerequisites/). Then run `npm ci` and `npm start`. On the target OS, `npm run package` writes packages to `src-tauri/target/release/bundle/`. For Windows setup only, use `npm run package -- --bundles nsis`. Linux USB handling needs `lsblk`, `findmnt`, and `udisksctl`. Formatting on Linux also uses `busctl`, UDisks with exFAT formatting support (`exfatprogs`), and a kernel that exposes a disk sequence number in sysfs. The installed app needs neither Electron nor Node. Local packages are unsigned.

On first use, nudlr downloads the pinned [nudl binary release](https://github.com/chenxiaolong/nudl/releases/tag/v1.4.0) directly from upstream and checks its checksum. See the [third-party notice](THIRD-PARTY-NOTICES.md) for source and license details.
