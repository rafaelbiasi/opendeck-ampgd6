use futures_lite::StreamExt;
use mirajazz::{
    device::{DeviceWatcher, list_devices},
    error::MirajazzError,
    types::{DeviceLifecycleEvent, HidDeviceInfo},
};
use openaction::OUTBOUND_EVENT_MANAGER;
use std::time::Duration;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, TOKENS, TRACKER,
    device::{cleanup_device_state, device_task},
    mappings::{CandidateDevice, DEVICE_NAMESPACE, Kind, QUERIES},
};

/// How often to re-check the HID bus. The watcher only reports hotplug events, and a
/// device can come back (suspend/resume, hub reset) without one.
const RESCAN_INTERVAL: Duration = Duration::from_secs(10);

fn get_device_id(dev: &HidDeviceInfo) -> Option<String> {
    let kind = Kind::from_vid_pid(dev.vendor_id, dev.product_id)?;

    match kind.protocol_version() {
        2 | 3 => Some(format!(
            "{}-{}",
            DEVICE_NAMESPACE,
            dev.serial_number.clone()?,
        )),
        1 => {
            // All "v1" devices share the same serial. Keep a stable synthetic ID so
            // OpenDeck sees the same device identity across reconnects and restarts.
            Some(format!(
                "{}-355499441494-{}",
                DEVICE_NAMESPACE,
                kind.id_suffix()
            ))
        }
        _ => unreachable!(),
    }
}

fn device_info_to_candidate(dev: HidDeviceInfo) -> Option<CandidateDevice> {
    let id = get_device_id(&dev)?;
    let kind = Kind::from_vid_pid(dev.vendor_id, dev.product_id)?;

    Some(CandidateDevice { id, dev, kind })
}

/// Returns devices that matches known pid/vid pairs
async fn get_candidates() -> Result<Vec<CandidateDevice>, MirajazzError> {
    log::debug!("Looking for candidate devices");

    let mut candidates: Vec<CandidateDevice> = Vec::new();

    for dev in list_devices(&QUERIES).await? {
        if let Some(candidate) = device_info_to_candidate(dev.clone()) {
            candidates.push(candidate);
        } else {
            continue;
        }
    }

    Ok(candidates)
}

/// Starts a device task unless one is already running for this device.
async fn ensure_device_task(candidate: CandidateDevice) {
    if DEVICES.read().await.contains_key(&candidate.id) {
        return;
    }

    let token = CancellationToken::new();

    // Check and insert under a single write lock, so two scans or events for the
    // same device can't both start a task.
    {
        let mut tokens = TOKENS.write().await;
        if tokens.contains_key(&candidate.id) {
            return;
        }
        tokens.insert(candidate.id.clone(), token.clone());
    }

    log::info!("New candidate {:#?}", candidate);
    TRACKER.spawn(device_task(candidate, token));
}

pub async fn watcher_task(token: CancellationToken) -> Result<(), MirajazzError> {
    // Retry initial scan with exponential backoff in case the HID subsystem
    // is not yet available (e.g. plugin starts before udev settles).
    let candidates = {
        let mut delay = Duration::from_secs(1);
        let mut found = None;
        for attempt in 1..=3 {
            match get_candidates().await {
                Ok(c) => {
                    found = Some(c);
                    break;
                }
                Err(e) => {
                    log::warn!(
                        "Failed to scan for candidate devices (attempt {}/3): {}. Retrying in {:?}...",
                        attempt,
                        e,
                        delay
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {},
                        _ = token.cancelled() => return Ok(()),
                    }
                    delay *= 2;
                }
            }
        }
        match found {
            Some(c) => c,
            None => {
                log::error!("Initial device scan failed, relying on the periodic rescan");
                Vec::new()
            }
        }
    };

    log::info!("Looking for connected devices");

    for candidate in candidates {
        ensure_device_task(candidate).await;
    }

    let mut watcher = DeviceWatcher::new();
    let mut watcher_stream = match watcher.watch(&QUERIES).await {
        Ok(stream) => {
            log::info!("Watcher is ready");
            stream.boxed()
        }
        Err(err) => {
            log::warn!("Hotplug events unavailable, relying on the periodic rescan: {}", err);
            futures_lite::stream::pending().boxed()
        }
    };

    let mut rescan = tokio::time::interval(RESCAN_INTERVAL);
    rescan.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let ev = tokio::select! {
            v = watcher_stream.next() => v,
            _ = rescan.tick() => {
                match get_candidates().await {
                    Ok(candidates) => {
                        for candidate in candidates {
                            ensure_device_task(candidate).await;
                        }
                    }
                    Err(err) => log::warn!("Device rescan failed: {}", err),
                }
                continue;
            }
            _ = token.cancelled() => None
        };

        if let Some(ev) = ev {
            log::info!("New device event: {:?}", ev);

            match ev {
                DeviceLifecycleEvent::Connected(info) => {
                    if let Some(candidate) = device_info_to_candidate(info) {
                        ensure_device_task(candidate).await;
                    }
                }
                DeviceLifecycleEvent::Disconnected(info) => {
                    let Some(id) = get_device_id(&info) else {
                        log::warn!(
                            "Ignoring disconnect event for unmapped device: vid={:#06x}, pid={:#06x}",
                            info.vendor_id,
                            info.product_id
                        );
                        continue;
                    };

                    cleanup_device_state(&id).await;

                    if let Some(outbound) = OUTBOUND_EVENT_MANAGER.lock().await.as_mut() {
                        outbound.deregister_device(id.clone()).await.ok();
                    }

                    log::info!("Disconnected device {}", id);
                }
            }
        } else {
            log::info!("Watcher is shutting down");

            break Ok(());
        }
    }
}
