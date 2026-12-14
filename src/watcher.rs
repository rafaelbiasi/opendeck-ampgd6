use futures_lite::StreamExt;
use mirajazz::{
    device::{DeviceWatcher, list_devices},
    error::MirajazzError,
    types::{DeviceLifecycleEvent, HidDeviceInfo},
};
use openaction::OUTBOUND_EVENT_MANAGER;
use std::time::Duration;
use tokio::{sync::mpsc, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, TOKENS, TRACKER,
    device::{cleanup_device_state, device_task},
    mappings::{CandidateDevice, DEVICE_NAMESPACE, Kind, QUERIES},
};

/// How often to re-check the HID bus. The watcher only reports hotplug events, and a
/// device can come back (suspend/resume, hub reset) without one.
const RESCAN_INTERVAL: Duration = Duration::from_secs(10);
/// The periodic rescan finds the devices in the meantime
const HOTPLUG_RETRY_DELAY: Duration = Duration::from_secs(30);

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

/// Sends hotplug events until the receiver is gone
async fn forward_hotplug_events(
    events: mpsc::UnboundedSender<DeviceLifecycleEvent>,
) -> Result<(), MirajazzError> {
    let mut watcher = DeviceWatcher::new();
    let mut stream = watcher.watch(&QUERIES).await?;
    log::info!("Watcher is ready");

    while let Some(event) = stream.next().await {
        if events.send(event).is_err() {
            break;
        }
    }
    Ok(())
}

/// Runs a task again whenever it ends, even by a panic, until the token is cancelled
async fn keep_running<F, Fut>(token: CancellationToken, retry_delay: Duration, mut start: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), MirajazzError>> + Send + 'static,
{
    loop {
        let mut task = tokio::spawn(start());

        tokio::select! {
            result = &mut task => match result {
                Ok(Ok(())) => log::warn!("Hotplug events have ended"),
                Ok(Err(err)) => log::warn!("Hotplug events are unavailable: {}", err),
                Err(err) => log::error!("Hotplug events have failed: {}", err),
            },
            _ = token.cancelled() => {
                task.abort();
                return;
            }
        }

        log::info!("Relying on the periodic rescan for {:?}", retry_delay);
        tokio::select! {
            _ = tokio::time::sleep(retry_delay) => {}
            _ = token.cancelled() => return,
        }
    }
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

    // mirajazz panics if a HID device, of any kind, is gone right after it was connected.
    // In a task of its own that can't take the rescan down too.
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    TRACKER.spawn(keep_running(
        token.clone(),
        HOTPLUG_RETRY_DELAY,
        move || forward_hotplug_events(event_tx.clone()),
    ));

    let mut rescan = tokio::time::interval(RESCAN_INTERVAL);
    rescan.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let ev = tokio::select! {
            v = event_rx.recv() => v,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tasks_are_restarted_after_a_panic() {
        let token = CancellationToken::new();
        let (run_tx, mut run_rx) = mpsc::unbounded_channel();
        let mut runs = 0;
        let supervisor = tokio::spawn(keep_running(
            token.clone(),
            Duration::from_millis(1),
            move || {
                runs += 1;
                let run = runs;
                let run_tx = run_tx.clone();
                async move {
                    run_tx.send(run).ok();
                    if run == 1 {
                        panic!("expected by the test");
                    }
                    std::future::pending().await
                }
            },
        ));

        let timeout = Duration::from_secs(5);
        for run in [1, 2] {
            let started = tokio::time::timeout(timeout, run_rx.recv()).await;
            assert_eq!(started.expect("the task was not started"), Some(run));
        }

        token.cancel();
        tokio::time::timeout(timeout, supervisor)
            .await
            .expect("the supervisor did not stop")
            .unwrap();
    }
}
