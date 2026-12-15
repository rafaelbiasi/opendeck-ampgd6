use device::{
    handle_error, handle_set_image, redraw, set_brightness, shutdown_renderers,
    sleep_until_key_press,
};
use mappings::key_position;
use mirajazz::{device::Device, error::MirajazzError};
use openaction::*;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::sync::RwLock;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use watcher::watcher_task;

#[cfg(not(target_os = "windows"))]
use tokio::signal::unix::{SignalKind, signal};

/// Upper bound for a clean exit. Longer than a single USB write timeout, so an
/// in-flight write can finish, but a stuck device can't keep the process alive.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

mod animated_gif;
mod device;
mod input_watchdog;
mod inputs;
mod mappings;
mod pages;
mod parent_watchdog;
mod rgb;
mod sleep;
mod watcher;

pub static DEVICES: LazyLock<RwLock<HashMap<String, Arc<Device>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
pub static TOKENS: LazyLock<RwLock<HashMap<String, CancellationToken>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
pub static TRACKER: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);

/// Handles a device error from an event handler. openaction holds the outbound
/// manager lock while a handler runs and `handle_error` needs that same lock, so
/// awaiting it in the handler would deadlock the whole plugin.
fn report_error(id: String, err: MirajazzError) {
    TRACKER.spawn(async move {
        handle_error(&id, err).await;
    });
}

struct GlobalEventHandler {}
impl openaction::GlobalEventHandler for GlobalEventHandler {
    async fn plugin_ready(
        &self,
        _outbound: &mut openaction::OutboundEventManager,
    ) -> EventHandlerResult {
        let token = CancellationToken::new();
        TRACKER.spawn(watcher_task(token.clone()));

        TOKENS
            .write()
            .await
            .insert("_watcher_task".to_string(), token);

        log::info!("Plugin initialized");

        Ok(())
    }

    async fn set_image(
        &self,
        event: SetImageEvent,
        _outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        // Without the image itself, which is a long data URL
        log::debug!(
            "Asked to set image: device={}, controller={:?}, position={:?}, image_len={:?}",
            event.device,
            event.controller,
            event.position,
            event.image.as_ref().map(String::len)
        );

        // Skip knobs images
        if event.controller == Some("Encoder".to_string()) {
            log::debug!("Looks like a knob, no need to set image");
            return Ok(());
        }

        let id = event.device.clone();

        if let (Some(position), Some(_)) = (event.position, &event.image) {
            if animated_gif::is_playing(&id, position).await {
                return Ok(());
            }
        }

        let device = DEVICES.read().await.get(&event.device).cloned();

        if let Some(device) = device {
            if let Err(err) = handle_set_image(device.as_ref(), event).await {
                report_error(id, err);
            }
        } else {
            log::error!("Received event for unknown device: {}", event.device);
        }

        Ok(())
    }

    async fn set_brightness(
        &self,
        event: SetBrightnessEvent,
        _outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        log::debug!("Asked to set brightness: {:#?}", event);

        let id = event.device.clone();

        let device = DEVICES.read().await.get(&event.device).cloned();

        if let Some(device) = device {
            if let Err(err) = set_brightness(device.as_ref(), &id, event.brightness).await {
                report_error(id, err);
            }
        } else {
            log::error!("Received event for unknown device: {}", event.device);
        }

        Ok(())
    }

    async fn system_did_wake_up(
        &self,
        _event: SystemDidWakeUpEvent,
        _outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        log::info!("System woke up, redrawing devices");

        let devices = DEVICES.read().await.clone();

        for (id, device) in devices {
            if let Err(err) = redraw(device.as_ref(), &id).await {
                report_error(id, err);
            }
        }

        Ok(())
    }
}

struct ActionEventHandler {}
impl openaction::ActionEventHandler for ActionEventHandler {
    async fn key_down(
        &self,
        event: KeyEvent,
        _outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        if event.action == sleep::ACTION_UUID {
            let key = key_position(event.payload.coordinates);
            if sleep::sleep_pressed(&event.device, key) {
                if let Err(err) = sleep_until_key_press(&event.device).await {
                    report_error(event.device, err);
                }
            }
        } else if event.action == animated_gif::ACTION_UUID {
            animated_gif::key_down(&event.context).await;
        } else {
            rgb::key_down(&event.action, &event.device, &event.payload.settings);
            pages::key_down(&event.action, event.context, event.device);
        }
        Ok(())
    }

    async fn key_up(
        &self,
        event: KeyEvent,
        _outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        if event.action == animated_gif::ACTION_UUID {
            animated_gif::key_up(&event.context).await;
            animated_gif::run_command(&event.payload.settings);
        }
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        event: DidReceiveSettingsEvent,
        _outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        if event.action == animated_gif::ACTION_UUID {
            let key = key_position(event.payload.coordinates);
            animated_gif::start(event.context, event.device, key, &event.payload.settings).await;
        } else {
            rgb::settings_changed(&event.action, &event.device, &event.payload.settings);
        }
        Ok(())
    }

    async fn will_appear(
        &self,
        event: AppearEvent,
        outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        if event.action == animated_gif::ACTION_UUID {
            let key = key_position(event.payload.coordinates);
            animated_gif::start(event.context, event.device, key, &event.payload.settings).await;
        } else if event.action == pages::COUNTER_UUID {
            pages::show_counter(event.context, &event.device, outbound).await;
        }
        Ok(())
    }

    async fn will_disappear(
        &self,
        event: AppearEvent,
        _outbound: &mut OutboundEventManager,
    ) -> EventHandlerResult {
        if event.action == animated_gif::ACTION_UUID {
            animated_gif::stop(&event.context).await;
        }
        Ok(())
    }
}

async fn shutdown() {
    animated_gif::stop_all().await;
    rgb::stop_all();

    let tokens = TOKENS.write().await;

    for (_, token) in tokens.iter() {
        token.cancel();
    }
    drop(tokens);

    shutdown_renderers().await;
}

async fn connect() -> EventHandlerResult {
    init_plugin(GlobalEventHandler {}, ActionEventHandler {})
        .await
        .map_err(|error| {
            log::error!("Failed to initialize plugin: {}", error);
            error
        })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn sigterm() -> EventHandlerResult {
    let mut sig = signal(SignalKind::terminate())?;

    sig.recv().await;

    Ok(())
}

#[cfg(target_os = "windows")]
async fn sigterm() -> EventHandlerResult {
    tokio::signal::ctrl_c().await?;
    Ok(())
}

/// Windows cancels a pending overlapped read when the thread that issued it exits.
/// mirajazz's image conversion uses `block_in_place`, which turns worker threads into
/// blocking threads that tokio stops after 10s idle, aborting the HID read with
/// ERROR_OPERATION_ABORTED. Keep those threads alive; the pool reuses them.
const THREAD_KEEP_ALIVE: Duration = Duration::from_secs(60 * 60 * 24 * 365);

fn main() -> EventHandlerResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_keep_alive(THREAD_KEEP_ALIVE)
        .build()?
        .block_on(run())
}

async fn run() -> EventHandlerResult {
    let log_level = std::env::var("OPENDECK_AMPGD6_LOG")
        .ok()
        .and_then(|level| level.parse().ok())
        .unwrap_or(simplelog::LevelFilter::Info);

    simplelog::TermLogger::init(
        log_level,
        simplelog::Config::default(),
        simplelog::TerminalMode::Stdout,
        simplelog::ColorChoice::Never,
    )
    .unwrap_or_else(|err| eprintln!("Failed to initialize logger: {err}"));

    // Leave no orphan behind if OpenDeck dies without closing the socket.
    parent_watchdog::spawn();

    let result = tokio::select! {
        result = connect() => result,
        result = sigterm() => result,
    };

    log::info!("Shutting down");

    shutdown().await;

    log::info!("Waiting for tasks to finish");

    TRACKER.close();
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, TRACKER.wait())
        .await
        .is_err()
    {
        log::warn!("Tasks did not finish in {:?}, exiting anyway", SHUTDOWN_TIMEOUT);
        std::process::exit(1);
    }

    log::info!("Tasks are finished, exiting now");

    result
}
