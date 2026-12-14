//! Recovers the key input when the D6 firmware breaks it.
//!
//! Pressing keys while images are being drawn can leave the firmware sending malformed
//! input packets. The Linux HID driver rejects every one of them with
//! `input irq status -75` and keeps asking for more, so no key works until a replug. A
//! USB reset fixes it, and the open HID device survives the reset.
//!
//! Based on the watchdog by tboneishh. Linux only: it needs the kernel log and usbfs.

use mirajazz::{device::Device, types::HidDeviceInfo};
use tokio::sync::Notify;

/// Watches a device and resets it when its input breaks. Never returns. `input_reset` is
/// notified after each reset, since key releases may have been lost.
#[cfg(not(target_os = "linux"))]
pub async fn run(
    _device: &Device,
    _device_id: &str,
    _info: &HidDeviceInfo,
    _input_reset: &Notify,
) {
    std::future::pending().await
}

#[cfg(target_os = "linux")]
pub async fn run(device: &Device, device_id: &str, info: &HidDeviceInfo, input_reset: &Notify) {
    if let Err(err) = linux::watch(device, device_id, info, input_reset).await {
        log::warn!("Input watchdog is off for {}: {}", device_id, err);
    }
    std::future::pending().await
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        collections::VecDeque,
        fs::{File, OpenOptions},
        io,
        os::fd::AsRawFd,
        path::{Path, PathBuf},
        process::Stdio,
        time::{Duration, Instant},
    };

    use async_hid::DeviceId;
    use mirajazz::{device::Device, types::HidDeviceInfo};
    use tokio::{
        io::{AsyncBufRead, AsyncBufReadExt, BufReader},
        process::Command,
        sync::Notify,
        task::spawn_blocking,
    };

    use crate::device::{device_io_lock, redraw};

    /// Broken input logs an error per USB poll, while a few stray ones are harmless
    const STORM_ERRORS: usize = 10;
    const STORM_WINDOW: Duration = Duration::from_secs(2);
    /// Errors from before the reset can still be on their way
    const RESET_COOLDOWN: Duration = Duration::from_secs(10);
    const RESET_SETTLE_TIME: Duration = Duration::from_millis(500);
    const LOG_RETRY_DELAY: Duration = Duration::from_secs(30);

    /// Only returns if the watchdog can't work at all
    pub async fn watch(
        device: &Device,
        device_id: &str,
        info: &HidDeviceInfo,
        input_reset: &Notify,
    ) -> io::Result<()> {
        let DeviceId::DevPath(hid_path) = &info.id else {
            return Err(io::Error::other("unexpected HID device ID"));
        };
        let usb_dir = usb_device_dir(hid_path)
            .ok_or_else(|| io::Error::other("the USB device was not found"))?;
        let needle = error_message(&usb_dir)
            .ok_or_else(|| io::Error::other("the USB port was not found"))?;

        // Without permission journalctl stays silent instead of failing
        let probe = journalctl(&["-n", "1"]).output().await?;
        if probe.stdout.is_empty() {
            return Err(io::Error::other(
                "the kernel log is not readable, the user may need to be in the systemd-journal group",
            ));
        }

        loop {
            if let Err(err) = follow_log(device, device_id, &usb_dir, &needle, input_reset).await {
                log::warn!(
                    "Input watchdog of {} was interrupted: {}. Restarting in {:?}",
                    device_id,
                    err,
                    LOG_RETRY_DELAY
                );
            }
            tokio::time::sleep(LOG_RETRY_DELAY).await;
        }
    }

    /// Resets the device each time its input breaks, until the log can't be read anymore
    async fn follow_log(
        device: &Device,
        device_id: &str,
        usb_dir: &Path,
        needle: &str,
        input_reset: &Notify,
    ) -> io::Result<()> {
        let mut follower = journalctl(&["-f", "-n", "0"])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut log = BufReader::new(
            follower
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("journalctl has no output"))?,
        );
        log::info!("Input watchdog is on for {}", device_id);

        loop {
            wait_for_storm(&mut log, needle).await?;
            log::warn!("Key input of {} is broken, resetting the USB device", device_id);

            let result = {
                // Keep image uploads and keepalives away from the reset
                let io_lock = device_io_lock(device_id).await;
                let _io = io_lock.lock().await;
                let usb_dir = usb_dir.to_path_buf();
                let result = spawn_blocking(move || usb_reset(&usb_dir))
                    .await
                    .map_err(io::Error::other)?;
                tokio::time::sleep(RESET_SETTLE_TIME).await;
                result
            };

            match result {
                Ok(()) => {
                    log::info!("USB reset of {} is done", device_id);
                    input_reset.notify_one();
                    if let Err(err) = redraw(device, device_id).await {
                        log::warn!("Failed to redraw {} after the reset: {}", device_id, err);
                    }
                }
                Err(err) => log::error!(
                    "USB reset of {} failed, check the udev rules: {}",
                    device_id,
                    err
                ),
            }

            let _ = tokio::time::timeout(RESET_COOLDOWN, skip_log(&mut log)).await;
        }
    }

    fn journalctl(args: &[&str]) -> Command {
        let mut command = Command::new("journalctl");
        command
            .args(["-k", "-q", "-o", "cat"])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// The HID path is inside the USB device directory
    fn usb_device_dir(hid_path: &Path) -> Option<PathBuf> {
        hid_path
            .ancestors()
            .find(|dir| dir.join("busnum").exists() && dir.join("devnum").exists())
            .map(Path::to_path_buf)
    }

    /// What the kernel logs for each bad packet (-75 is EOVERFLOW)
    fn error_message(usb_dir: &Path) -> Option<String> {
        let port = usb_dir.file_name()?.to_str()?;
        Some(format!("usb {port}: input irq status -75"))
    }

    #[derive(Default)]
    struct StormDetector {
        errors: VecDeque<Instant>,
    }

    impl StormDetector {
        /// Records an error, returns true if there were too many of them lately
        fn record(&mut self, now: Instant) -> bool {
            self.errors.push_back(now);
            while self
                .errors
                .front()
                .is_some_and(|first| now.duration_since(*first) > STORM_WINDOW)
            {
                self.errors.pop_front();
            }
            self.errors.len() >= STORM_ERRORS
        }
    }

    async fn wait_for_storm(log: &mut (impl AsyncBufRead + Unpin), needle: &str) -> io::Result<()> {
        let mut detector = StormDetector::default();

        loop {
            let line = next_line(log).await?;
            if line.contains(needle) && detector.record(Instant::now()) {
                return Ok(());
            }
        }
    }

    async fn skip_log(log: &mut (impl AsyncBufRead + Unpin)) -> io::Result<()> {
        loop {
            next_line(log).await?;
        }
    }

    /// Kernel messages are not always valid UTF-8
    async fn next_line(log: &mut (impl AsyncBufRead + Unpin)) -> io::Result<String> {
        let mut line = Vec::new();
        if log.read_until(b'\n', &mut line).await? == 0 {
            return Err(io::Error::other("journalctl stopped"));
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    }

    fn usb_reset(usb_dir: &Path) -> io::Result<()> {
        let node = open_usb_node(usb_dir)?;

        // SAFETY: the file descriptor is open, and USBDEVFS_RESET takes no argument
        if unsafe { libc::ioctl(node.as_raw_fd(), USBDEVFS_RESET as _, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// `_IO('U', 20)`
    const USBDEVFS_RESET: u32 = 0x5514;

    fn open_usb_node(usb_dir: &Path) -> io::Result<File> {
        OpenOptions::new().write(true).open(usb_node_path(usb_dir)?)
    }

    fn usb_node_path(usb_dir: &Path) -> io::Result<PathBuf> {
        let read = |name: &str| -> io::Result<u32> {
            std::fs::read_to_string(usb_dir.join(name))?
                .trim()
                .parse()
                .map_err(io::Error::other)
        };
        Ok(PathBuf::from(format!(
            "/dev/bus/usb/{:03}/{:03}",
            read("busnum")?,
            read("devnum")?
        )))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const NEEDLE: &str = "usb 1-2: input irq status -75";

        async fn detects_storm(log: String) -> bool {
            wait_for_storm(&mut log.as_bytes(), NEEDLE).await.is_ok()
        }

        #[tokio::test]
        async fn storm_is_detected() {
            let line = format!("{NEEDLE} received\n");

            assert!(detects_storm(line.repeat(STORM_ERRORS)).await);
            assert!(!detects_storm(line.repeat(STORM_ERRORS - 1)).await);
        }

        #[tokio::test]
        async fn errors_of_other_devices_are_ignored() {
            for line in [
                "usb 1-2.1: input irq status -75 received\n",
                "usb 11-2: input irq status -75 received\n",
                "usb 1-2: input irq status -71 received\n",
            ] {
                assert!(!detects_storm(line.repeat(100)).await, "{line}");
            }
        }

        #[test]
        fn stray_errors_are_not_a_storm() {
            let mut detector = StormDetector::default();
            let start = Instant::now();

            assert!((0..100).all(|second| !detector.record(start + Duration::from_secs(second))));
        }

        #[test]
        fn usb_device_is_found_from_the_hid_path() {
            let root = std::env::temp_dir().join(format!("ampgd6-watchdog-{}", std::process::id()));
            let usb_dir = root.join("usb1/1-2");
            let hid_path = usb_dir.join("1-2:1.0/0003:3142:0007.0001/hidraw/hidraw0");
            std::fs::create_dir_all(&hid_path).unwrap();
            std::fs::write(usb_dir.join("busnum"), "1\n").unwrap();
            std::fs::write(usb_dir.join("devnum"), "12\n").unwrap();

            let found = usb_device_dir(&hid_path);
            let node = usb_node_path(&usb_dir);
            std::fs::remove_dir_all(&root).unwrap();

            assert_eq!(found, Some(usb_dir.clone()));
            assert_eq!(error_message(&usb_dir).unwrap(), NEEDLE);
            assert_eq!(node.unwrap(), Path::new("/dev/bus/usb/001/012"));
        }
    }
}
