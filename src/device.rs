use ahash::AHasher;
use data_url::DataUrl;
use image::{
    DynamicImage, GenericImage, ImageBuffer, Rgb, RgbImage, imageops::FilterType,
    load_from_memory_with_format,
};
use lru::LruCache;
use mirajazz::{
    device::Device, error::MirajazzError, images::convert_image_with_format,
    state::DeviceStateUpdate, types::ImageFormat,
};
use openaction::{OUTBOUND_EVENT_MANAGER, SetImageEvent};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    num::NonZeroUsize,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify, mpsc},
    task::spawn_blocking,
};
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, TOKENS, TRACKER, input_watchdog,
    inputs::{apply_input_event, decode_input_report, ignore_process_input, opendeck_to_device},
    mappings::{
        COL_COUNT, CandidateDevice, ENCODER_COUNT, KEY_COUNT, Kind, ROW_COUNT,
        get_image_format_for_key,
    },
    rgb, sleep,
};

const IMAGE_CACHE_LIMIT: usize = 64;
// OpenDeck clears the screen on a page switch and only then renders and sends each key.
// Wait for the whole page, so the old one is replaced at once instead of going black.
const PAGE_SWITCH_TIMEOUT: Duration = Duration::from_millis(300);
const PAGE_SWITCH_QUIET: Duration = Duration::from_millis(50);
const IMAGE_BATCH_WINDOW: Duration = Duration::from_millis(1);
// Long enough not to cut off intentional holds (push-to-talk, hold actions). A lost
// release is also recovered as soon as the same key is pressed again.
const STUCK_BUTTON_TIMEOUT: Duration = Duration::from_secs(60);
const HID_READ_TIMEOUT: Duration = Duration::from_secs(1);
/// The D6 stops reporting its keys when it gets too many images, no matter for how many
/// keys: around 17 per second did it, while 7 were fine. So it rests after each draw,
/// counting from the start of the draw.
const DEFAULT_IMAGE_INTERVAL: Duration = Duration::from_millis(120);
/// Overrides the interval, in milliseconds, to find out how much a device can take
const IMAGE_INTERVAL_VARIABLE: &str = "OPENDECK_AMPGD6_IMAGE_INTERVAL";
/// The shortest one is about the rate that is known to break the keys
const IMAGE_INTERVAL_LIMITS: (u64, u64) = (60, 400);
/// The rest after a draw that was slow enough to use up its interval
const MIN_REST: Duration = Duration::from_millis(40);
/// Only page switches and the like send enough images at once to get here
const MAX_REST: Duration = Duration::from_millis(400);
/// Keys that change again this soon are animated, and take turns
const ANIMATED_WITHIN: Duration = Duration::from_secs(2);
const LARGE_BATCH_WRITE_DELAY: Duration = Duration::from_millis(1);
const LARGE_BATCH_THRESHOLD: usize = 5;
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(8);
const USB_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_BRIGHTNESS: u8 = 50;
// A device can be temporarily unavailable while the host starts (another process
// still holds it, USB enumeration is late, ...), so keep retrying.
const INIT_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_INIT_RETRY_DELAY: Duration = Duration::from_secs(30);

/// The time between two images, also the pace of the animations
pub static IMAGE_INTERVAL: LazyLock<Duration> = LazyLock::new(|| {
    let setting = std::env::var(IMAGE_INTERVAL_VARIABLE).ok();
    let interval = parse_image_interval(setting.as_deref());
    if interval < DEFAULT_IMAGE_INTERVAL {
        log::warn!("Sending an image every {:?}, keys may stop working", interval);
    }
    interval
});

fn parse_image_interval(setting: Option<&str>) -> Duration {
    let (min, max) = IMAGE_INTERVAL_LIMITS;
    setting
        .and_then(|millis| millis.trim().parse::<u64>().ok())
        .map_or(DEFAULT_IMAGE_INTERVAL, |millis| {
            Duration::from_millis(millis.clamp(min, max))
        })
}

static DEVICE_RENDERERS: LazyLock<Mutex<HashMap<String, Arc<DeviceRenderHandle>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// mirajazz locks the HID writer per report, so other commands (keepalive, brightness)
/// could land in the middle of a multi-report image upload and corrupt the key. Every
/// write to a registered device takes this per-device lock.
static DEVICE_IO_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<DeviceIo>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub struct DeviceIo {
    /// Last requested brightness, restored when the system wakes up
    brightness: u8,
}

impl Default for DeviceIo {
    fn default() -> Self {
        Self {
            brightness: DEFAULT_BRIGHTNESS,
        }
    }
}

pub async fn device_io_lock(device_id: &str) -> Arc<Mutex<DeviceIo>> {
    DEVICE_IO_LOCKS
        .lock()
        .await
        .entry(device_id.to_string())
        .or_default()
        .clone()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RenderCommand {
    SetImage {
        position: u8,
        image_hash: u64,
        payload: Arc<str>,
    },
    ClearButton {
        position: u8,
    },
    ClearAll,
    /// Shows an image that is already in the format of the device
    ShowImage {
        position: u8,
        image: KeyImage,
    },
    /// Sends every key again, whatever the device is believed to show
    Redraw,
    SetBrightness(u8),
    /// Turns the display off. [`sleep`] keeps it that way until a key is pressed.
    Sleep,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BatchedRenderOp {
    Clear,
    Image { image_hash: u64, payload: Arc<str> },
    Converted(KeyImage),
}

struct DeviceRenderHandle {
    // Unbounded so updates are never dropped: the sender runs inside an openaction
    // handler and must not block. The worker collapses the backlog into one batch.
    command_tx: mpsc::UnboundedSender<RenderCommand>,
    shutdown_token: CancellationToken,
}

#[derive(Default)]
struct RenderBatch {
    ops: [Option<BatchedRenderOp>; KEY_COUNT],
    clear_all: bool,
    /// The keys that follow a `clear_all` may still be on their way
    await_page: bool,
    redraw: bool,
    sleep: bool,
    brightness: Option<u8>,
}

/// An image in the format of the device
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyImage {
    hash: u64,
    data: Arc<Vec<u8>>,
}

#[cfg(test)]
impl KeyImage {
    /// An image to check where frames go, without the conversion of a real one
    pub fn for_tests() -> Self {
        Self {
            hash: 0,
            data: Arc::new(Vec::new()),
        }
    }
}

/// What has to be sent to a key
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyUpdate {
    Keep,
    Blank,
    /// Send the image the key already had
    Resend,
    Draw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ConvertedImageCacheKey {
    image_hash: u64,
    width: usize,
    height: usize,
    mode: u8,
    rotation: u8,
    mirror: u8,
}

/// Connects to a device and brings it to a known state
async fn init_device(candidate: &CandidateDevice) -> Result<Device, MirajazzError> {
    log::info!("Connecting to device...");
    let device = connect(candidate).await?;
    log::info!("Device connected successfully");

    if candidate.kind.supports_brightness() {
        log::info!("Setting brightness...");
        if let Err(e) = device.set_brightness(DEFAULT_BRIGHTNESS).await {
            log::warn!(
                "Failed to set brightness (this may be normal for this device): {}",
                e
            );
        } else {
            log::info!("Brightness set successfully");
        }
    }

    log::info!("Clearing all button images...");
    if let Err(e) = clear_screen_for_kind(&device, &candidate.id, &candidate.kind).await {
        log::warn!(
            "Failed to clear all button images during init for device {}: {}",
            candidate.id,
            e
        );
    } else {
        log::info!("Button images cleared successfully");
    }

    Ok(device)
}

/// Initializes a device and listens for events
pub async fn device_task(candidate: CandidateDevice, token: CancellationToken) {
    log::info!("Running device task for {:?}", candidate);
    if candidate.kind.known_singleton_limit() {
        log::info!(
            "Device {} uses a stable synthetic identity; multiple identical D6 units are not supported simultaneously",
            candidate.id
        );
    }
    if !candidate.kind.supports_keepalive() {
        log::debug!("Keepalive is disabled for {}", candidate.id);
    }

    let mut retry_delay = INIT_RETRY_DELAY;
    let device = loop {
        // Biased so a cancelled task never starts another connection attempt.
        let attempt = tokio::select! {
            biased;
            _ = token.cancelled() => None,
            result = init_device(&candidate) => Some(result),
        };

        match attempt {
            Some(Ok(device)) => break device,
            Some(Err(err)) => {
                // Do not call handle_error here: it cancels this task's own token and
                // deregisters a device that was never registered.
                log::error!(
                    "Failed to initialize device {}: {}. Retrying in {:?}",
                    candidate.id,
                    err,
                    retry_delay
                );
            }
            None => {
                log::info!("Device task cancelled before {} connected", candidate.id);
                return;
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(retry_delay) => {}
            _ = token.cancelled() => {}
        }
        retry_delay = (retry_delay * 2).min(MAX_INIT_RETRY_DELAY);
    };

    // What `init_device` has set. OpenDeck sends the right one after the registration.
    {
        let io_lock = device_io_lock(&candidate.id).await;
        io_lock.lock().await.brightness = DEFAULT_BRIGHTNESS;
    }

    sleep::forget(&candidate.id);

    // Before the registration: OpenDeck answers it with the images right away
    let device = Arc::new(device);
    DEVICES
        .write()
        .await
        .insert(candidate.id.clone(), device.clone());

    if register(&candidate, &token).await {
        // A reconnected device is back to the LED color of its firmware
        rgb::restore(&candidate.id).await;
        run_device(&device, &candidate, &token).await;
    }

    log::info!("Shutting down device {:?}", candidate);

    {
        let io_lock = device_io_lock(&candidate.id).await;
        let _io = io_lock.lock().await;
        device.shutdown().await.ok();
    }

    // If the device was unplugged while it was still initializing, the cleanup ran
    // before the insert above. A leftover entry would block every later rescan.
    {
        let mut devices = DEVICES.write().await;
        if devices
            .get(&candidate.id)
            .is_some_and(|current| Arc::ptr_eq(current, &device))
        {
            devices.remove(&candidate.id);
        }
    }
    if !token.is_cancelled() {
        cleanup_device_state(&candidate.id).await;
    }

    log::info!("Device task finished for {:?}", candidate);
}

/// Registers a device with OpenDeck, unless its task was cancelled
async fn register(candidate: &CandidateDevice, token: &CancellationToken) -> bool {
    log::info!("Registering device {}", candidate.id);
    let mut manager = OUTBOUND_EVENT_MANAGER.lock().await;

    // A disconnected device is deregistered after the cancellation, with the same lock.
    // Registering it later than that would leave it in OpenDeck for good.
    if token.is_cancelled() {
        log::info!("Device {} is gone before its registration", candidate.id);
        return false;
    }

    let Some(outbound) = manager.as_mut() else {
        log::error!("Not connected to OpenDeck, can't register {}", candidate.id);
        return false;
    };

    let result = outbound
        .register_device(
            candidate.id.clone(),
            candidate.kind.human_name().to_string(),
            ROW_COUNT as u8,
            COL_COUNT as u8,
            ENCODER_COUNT as u8,
            0,
        )
        .await;
    if let Err(err) = &result {
        log::error!("Failed to register device {}: {}", candidate.id, err);
    }
    result.is_ok()
}

/// Serves a registered device until it fails or its task is cancelled
async fn run_device(device: &Device, candidate: &CandidateDevice, token: &CancellationToken) {
    let input_reset = Notify::new();

    tokio::select! {
        _ = device_events_task(candidate, &input_reset) => {},
        _ = input_watchdog::run(device, &candidate.id, &candidate.dev, &input_reset) => {},
        _ = keepalive_task(device, candidate) => {},
        _ = token.cancelled() => {}
    };
}

/// Sends a periodic heartbeat so the firmware does not go to sleep. Never returns.
async fn keepalive_task(device: &Device, candidate: &CandidateDevice) {
    if !candidate.kind.supports_keepalive() {
        return std::future::pending().await;
    }

    let io_lock = device_io_lock(&candidate.id).await;
    let mut interval = tokio::time::interval(KEEPALIVE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        interval.tick().await;

        let _io = io_lock.lock().await;
        // It could turn the display back on
        if sleep::is_asleep(&candidate.id) {
            continue;
        }
        match tokio::time::timeout(USB_WRITE_TIMEOUT, device.keep_alive()).await {
            Ok(Ok(())) => log::trace!("Keepalive sent to {}", candidate.id),
            // Not fatal: if the device is really gone, the reader reports it.
            Ok(Err(err)) => log::warn!("Keepalive failed for {}: {}", candidate.id, err),
            Err(_elapsed) => log::warn!("Keepalive timed out for {}", candidate.id),
        }
    }
}

/// Sets the brightness. Goes through the renderer: the caller is an openaction handler,
/// which would hold back every other event while it waits for the device.
pub async fn set_brightness(
    device: &Device,
    device_id: &str,
    brightness: u8,
) -> Result<(), MirajazzError> {
    enqueue_render_command(device, device_id, RenderCommand::SetBrightness(brightness)).await
}

/// Writes the brightness without interleaving with an image upload
async fn write_brightness(
    device: &Device,
    device_id: &str,
    brightness: u8,
) -> Result<(), MirajazzError> {
    let io_lock = device_io_lock(device_id).await;
    let mut io = io_lock.lock().await;
    io.brightness = brightness;
    if sleep::is_asleep(device_id) {
        // Applied on wake up
        return Ok(());
    }
    with_write_timeout("brightness", device.set_brightness(brightness)).await
}

/// Whether the brightness is zero. OpenDeck does that to idle devices, and when the
/// computer is locked.
async fn is_dark(device_id: &str) -> bool {
    let io_lock = device_io_lock(device_id).await;
    let io = io_lock.lock().await;
    io.brightness == 0
}

/// The LED strip command of the D6, as the official software sends it: `CRT` without the
/// two zeros of the other commands, `Ad`, the number of LEDs, then their colors
fn led_report(colors: &[[u8; 3]]) -> Vec<u8> {
    let mut report = b"\0CRTAd".to_vec();
    report.push(colors.len() as u8);
    report.extend(colors.iter().flatten());
    report
}

/// Sets the colors of the LED strip. Returns false if the device is not connected.
pub async fn write_led_colors(device_id: &str, colors: &[[u8; 3]]) -> Result<bool, MirajazzError> {
    let Some(device) = DEVICES.read().await.get(device_id).cloned() else {
        return Ok(false);
    };
    let io_lock = device_io_lock(device_id).await;
    let _io = io_lock.lock().await;
    with_write_timeout(
        "LED colors",
        device.write_extended_data(&mut led_report(colors)),
    )
    .await?;
    Ok(true)
}

/// Handles errors, returning true if should continue, returning false if an error is fatal
pub async fn handle_error(id: &String, err: MirajazzError) -> bool {
    log::error!("Device {} error: {}", id, err);

    if matches!(err, MirajazzError::ImageError(_) | MirajazzError::BadData) {
        return true;
    }

    log::info!("Deregistering device {}", id);
    if let Some(outbound) = OUTBOUND_EVENT_MANAGER.lock().await.as_mut() {
        if let Err(err) = outbound.deregister_device(id.clone()).await {
            log::warn!("Failed to deregister device {}: {}", id, err);
        }
    }

    cleanup_device_state(id).await;

    log::info!("Finished clean-up for {}", id);

    false
}

pub async fn cleanup_device_state(id: &str) {
    log::info!("Cancelling tasks for device {}", id);
    if let Some(token) = TOKENS.write().await.remove(id) {
        token.cancel();
    }

    log::info!("Removing device {} from the list", id);
    DEVICES.write().await.remove(id);

    if let Some(renderer) = DEVICE_RENDERERS.lock().await.remove(id) {
        renderer.shutdown_token.cancel();
    }
}

/// Stops every render worker. Workers own a sender to their own queue, so they never
/// finish on their own and would keep `TRACKER.wait()` blocked on shutdown.
pub async fn shutdown_renderers() {
    for (_, renderer) in DEVICE_RENDERERS.lock().await.drain() {
        renderer.shutdown_token.cancel();
    }
}

pub async fn connect(candidate: &CandidateDevice) -> Result<Device, MirajazzError> {
    let result = Device::connect(
        &candidate.dev,
        candidate.kind.protocol_version(),
        KEY_COUNT,
        ENCODER_COUNT,
    )
    .await;

    match result {
        Ok(device) => Ok(device),
        Err(e) => {
            log::error!("Error while connecting to device: {e}");
            Err(e)
        }
    }
}

/// Handles events from device to OpenDeck
async fn device_events_task(
    candidate: &CandidateDevice,
    input_reset: &Notify,
) -> Result<(), MirajazzError> {
    log::info!("Connecting to {} for incoming events", candidate.id);

    let device = DEVICES.read().await.get(&candidate.id).cloned();
    let mut reader = match device {
        Some(device) => device.get_reader(ignore_process_input),
        None => return Ok(()),
    };

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    TRACKER.spawn(input_dispatch_worker(candidate.id.clone(), event_rx));

    // Force event reader to use protocol 3 while keeping device write protocol unchanged.
    if let Some(reader_mut) = std::sync::Arc::get_mut(&mut reader) {
        reader_mut.protocol_version = 3;
    }

    log::info!("Connected to {} for incoming events", candidate.id);
    log::info!(
        "Reader is ready for {} (pv={})",
        candidate.id,
        candidate.kind.protocol_version(),
    );

    let mut pressed_buttons = 0u16;

    let mut pressed_since: [Option<Instant>; KEY_COUNT] = [None; KEY_COUNT];

    loop {
        log::debug!("Reading updates...");

        let read = tokio::select! {
            read = tokio::time::timeout(HID_READ_TIMEOUT, reader.raw_read_data(512)) => read,
            _ = input_reset.notified() => {
                release_all_pressed(
                    &mut pressed_buttons,
                    &mut pressed_since,
                    &event_tx,
                    "usb_reset",
                );
                continue;
            }
        };

        let report = match read {
            Ok(Ok(report)) => report,
            Ok(Err(e)) => {
                // HID read error — release all pressed buttons to avoid stuck state
                release_all_pressed(
                    &mut pressed_buttons,
                    &mut pressed_since,
                    &event_tx,
                    "hid_read_error",
                );
                if !handle_error(&candidate.id, e).await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            Err(_timeout) => {
                // No data within timeout — check for stuck buttons
                check_stuck_buttons(
                    &mut pressed_buttons,
                    &mut pressed_since,
                    &event_tx,
                );
                continue;
            }
        };

        let updates = match decode_input_report(&report) {
            Ok(Some(event)) => apply_input_event(&mut pressed_buttons, event),
            Ok(None) => continue,
            Err(e) => {
                if !handle_error(&candidate.id, e).await {
                    break;
                }
                continue;
            }
        };

        // Update pressed_since timestamps based on state changes
        for update in &updates {
            match update {
                DeviceStateUpdate::ButtonDown(key) => {
                    pressed_since[*key as usize] = Some(Instant::now());
                }
                DeviceStateUpdate::ButtonUp(key) => {
                    pressed_since[*key as usize] = None;
                }
                _ => {}
            }
        }

        for update in updates {
            if event_tx.send(update).is_err() {
                return Ok(());
            }
        }
    }

    Ok(())
}

/// Releases all currently pressed buttons and sends ButtonUp events.
/// Used on HID read errors and during shutdown to prevent stuck buttons.
fn release_all_pressed(
    pressed_buttons: &mut u16,
    pressed_since: &mut [Option<Instant>; KEY_COUNT],
    event_tx: &mpsc::UnboundedSender<DeviceStateUpdate>,
    reason: &str,
) {
    if *pressed_buttons == 0 {
        return;
    }
    log::warn!(
        "Releasing all pressed buttons (reason: {}, mask: {:#06x})",
        reason,
        *pressed_buttons
    );
    for key in 0..KEY_COUNT {
        if (*pressed_buttons & (1 << key)) != 0 {
            let _ = event_tx.send(DeviceStateUpdate::ButtonUp(key as u8));
        }
    }
    *pressed_buttons = 0;
    pressed_since.fill(None);
}

/// Checks for buttons that have been pressed longer than STUCK_BUTTON_TIMEOUT
/// and synthesizes release events for them.
fn check_stuck_buttons(
    pressed_buttons: &mut u16,
    pressed_since: &mut [Option<Instant>; KEY_COUNT],
    event_tx: &mpsc::UnboundedSender<DeviceStateUpdate>,
) {
    if *pressed_buttons == 0 {
        return;
    }
    let now = Instant::now();
    for (key, slot) in pressed_since.iter_mut().enumerate() {
        if let Some(since) = *slot {
            if now.duration_since(since) >= STUCK_BUTTON_TIMEOUT {
                log::warn!(
                    "Button {} stuck for {:?}, synthesizing release",
                    key,
                    now.duration_since(since)
                );
                *pressed_buttons &= !(1u16 << key);
                *slot = None;
                let _ = event_tx.send(DeviceStateUpdate::ButtonUp(key as u8));
            }
        }
    }
}

async fn dispatch_single_update(
    outbound: &mut openaction::OutboundEventManager,
    device_id: &str,
    update: DeviceStateUpdate,
) {
    match update {
        DeviceStateUpdate::ButtonDown(key) => {
            log::debug!(
                "Sending key_down event: device_id={}, key={}",
                device_id,
                key
            );
            if let Err(err) = outbound.key_down(device_id.to_string(), key).await {
                log::warn!(
                    "Failed to send key_down event: device_id={}, key={}, err={}",
                    device_id,
                    key,
                    err
                );
            }
        }
        DeviceStateUpdate::ButtonUp(key) => {
            log::debug!("Sending key_up event: device_id={}, key={}", device_id, key);
            if let Err(err) = outbound.key_up(device_id.to_string(), key).await {
                log::warn!(
                    "Failed to send key_up event: device_id={}, key={}, err={}",
                    device_id,
                    key,
                    err
                );
            }
        }
        DeviceStateUpdate::EncoderDown(encoder) => {
            if let Err(err) = outbound.encoder_down(device_id.to_string(), encoder).await {
                log::warn!("Failed to send encoder_down event: {}", err);
            }
        }
        DeviceStateUpdate::EncoderUp(encoder) => {
            if let Err(err) = outbound.encoder_up(device_id.to_string(), encoder).await {
                log::warn!("Failed to send encoder_up event: {}", err);
            }
        }
        DeviceStateUpdate::EncoderTwist(encoder, val) => {
            if let Err(err) = outbound
                .encoder_change(device_id.to_string(), encoder, val as i16)
                .await
            {
                log::warn!("Failed to send encoder_change event: {}", err);
            }
        }
    }
}

async fn input_dispatch_worker(
    device_id: String,
    mut event_rx: mpsc::UnboundedReceiver<DeviceStateUpdate>,
) {
    while let Some(first) = event_rx.recv().await {
        let mut updates = vec![first];
        while let Ok(more) = event_rx.try_recv() {
            updates.push(more);
        }

        for update in &updates {
            if let DeviceStateUpdate::ButtonDown(key) = update {
                if sleep::key_pressed(&device_id, *key) {
                    wake_up(&device_id).await;
                }
            }
        }

        if let Some(outbound) = OUTBOUND_EVENT_MANAGER.lock().await.as_mut() {
            for update in updates {
                dispatch_single_update(outbound, &device_id, update).await;
            }
        }
    }
}

fn normalize_button_image(image: DynamicImage, width: u32, height: u32) -> DynamicImage {
    let resized = image.resize(width, height, FilterType::Triangle).to_rgb8();
    let mut canvas: RgbImage = ImageBuffer::from_pixel(width, height, Rgb([0, 0, 0]));
    let x = (width.saturating_sub(resized.width())) / 2;
    let y = (height.saturating_sub(resized.height())) / 2;

    let _ = canvas.copy_from(&resized, x, y);

    DynamicImage::ImageRgb8(canvas)
}

fn blank_button_image(width: u32, height: u32) -> DynamicImage {
    let blank: RgbImage = ImageBuffer::from_pixel(width, height, Rgb([0, 0, 0]));
    DynamicImage::ImageRgb8(blank)
}

async fn with_write_timeout(
    what: &str,
    write: impl Future<Output = Result<(), MirajazzError>>,
) -> Result<(), MirajazzError> {
    match tokio::time::timeout(USB_WRITE_TIMEOUT, write).await {
        Ok(result) => result,
        Err(_elapsed) => {
            log::error!("USB write timed out: {}", what);
            Err(MirajazzError::InvalidDeviceError)
        }
    }
}

/// Splits an image upload into HID reports: a `BAT` header followed by the image data
fn image_reports(device_key: u8, image_data: &[u8], packet_size: usize) -> Vec<Vec<u8>> {
    let [len_high, len_low] = (image_data.len() as u16).to_be_bytes();
    let mut header = b"\0CRT\0\0BAT\0\0".to_vec();
    header.extend([len_high, len_low, device_key + 1]);

    let chunks = image_data.chunks(packet_size).map(|chunk| {
        let mut report = vec![0];
        report.extend_from_slice(chunk);
        report
    });

    std::iter::once(header)
        .chain(chunks)
        .map(|mut report| {
            report.resize(packet_size + 1, 0);
            report
        })
        .collect()
}

/// Uploads an image right away. mirajazz can only queue images and send them all in a
/// single burst on flush, which leaves no room for a pause between keys. The image only
/// shows up after [`commit`].
async fn upload_button_image(
    device: &Device,
    kind: &Kind,
    position: u8,
    image_data: &[u8],
) -> Result<(), MirajazzError> {
    with_write_timeout("button image", async {
        for report in image_reports(
            opendeck_to_device(position),
            image_data,
            kind.packet_size(),
        ) {
            device.write_data(&report).await?;
        }
        Ok(())
    })
    .await
}

/// Makes the device show everything sent so far (`STP`)
async fn commit(device: &Device) -> Result<(), MirajazzError> {
    with_write_timeout("commit", async {
        device
            .write_extended_data(&mut b"\0CRT\0\0STP".to_vec())
            .await
    })
    .await
}

/// Turns the display on (`DIS`). mirajazz only does it once per connection.
async fn turn_display_on(device: &Device) -> Result<(), MirajazzError> {
    with_write_timeout("display on", async {
        device
            .write_extended_data(&mut b"\0CRT\0\0DIS".to_vec())
            .await
    })
    .await
}

/// Turns the display off (`HAN`)
async fn turn_display_off(device: &Device, device_id: &str) -> Result<(), MirajazzError> {
    let io_lock = device_io_lock(device_id).await;
    let _io = io_lock.lock().await;
    with_write_timeout("display off", device.sleep()).await
}

fn resolve_device_kind(device: &Device, device_id: &str) -> Result<Kind, MirajazzError> {
    Kind::from_vid_pid(device.vid, device.pid).ok_or_else(|| {
        log::error!(
            "Unable to resolve device kind: vid={:#06x}, pid={:#06x}, device_id={}",
            device.vid,
            device.pid,
            device_id
        );
        MirajazzError::BadData
    })
}

fn hash_image_payload(image: &str) -> u64 {
    let mut hasher = AHasher::default();
    image.hash(&mut hasher);
    hasher.finish()
}

fn image_mode_code(format: ImageFormat) -> u8 {
    match format.mode {
        mirajazz::types::ImageMode::None => 0,
        mirajazz::types::ImageMode::BMP => 1,
        mirajazz::types::ImageMode::JPEG => 2,
    }
}

fn image_rotation_code(format: ImageFormat) -> u8 {
    match format.rotation {
        mirajazz::types::ImageRotation::Rot0 => 0,
        mirajazz::types::ImageRotation::Rot90 => 1,
        mirajazz::types::ImageRotation::Rot180 => 2,
        mirajazz::types::ImageRotation::Rot270 => 3,
    }
}

fn image_mirror_code(format: ImageFormat) -> u8 {
    match format.mirror {
        mirajazz::types::ImageMirroring::None => 0,
        mirajazz::types::ImageMirroring::X => 1,
        mirajazz::types::ImageMirroring::Y => 2,
        mirajazz::types::ImageMirroring::Both => 3,
    }
}

fn converted_image_cache_key(image_hash: u64, format: ImageFormat) -> ConvertedImageCacheKey {
    ConvertedImageCacheKey {
        image_hash,
        width: format.size.0,
        height: format.size.1,
        mode: image_mode_code(format),
        rotation: image_rotation_code(format),
        mirror: image_mirror_code(format),
    }
}

fn validate_button_position(position: u8) -> Result<usize, MirajazzError> {
    let index = position as usize;
    if index < KEY_COUNT {
        Ok(index)
    } else {
        log::warn!(
            "Ignoring out-of-range button position {} (max {})",
            position,
            KEY_COUNT - 1
        );
        Err(MirajazzError::BadData)
    }
}

fn decode_button_image(
    device_id: &str,
    position: u8,
    format: ImageFormat,
    image: &str,
) -> Result<DynamicImage, MirajazzError> {
    let url = match DataUrl::process(image) {
        Ok(url) => url,
        Err(err) => {
            log::error!(
                "Received malformed data URL for device {}, button {}: {}",
                device_id,
                position,
                err
            );
            return Err(MirajazzError::BadData);
        }
    };
    let (body, _fragment) = match url.decode_to_vec() {
        Ok(decoded) => decoded,
        Err(err) => {
            log::error!(
                "Failed to decode data URL for device {}, button {}: {}",
                device_id,
                position,
                err
            );
            return Err(MirajazzError::BadData);
        }
    };

    if url.mime_type().subtype != "jpeg" {
        log::error!("Incorrect mime type: {}", url.mime_type());
        return Err(MirajazzError::BadData);
    }

    let image = load_from_memory_with_format(body.as_slice(), image::ImageFormat::Jpeg)?;
    Ok(normalize_button_image(
        image,
        format.size.0 as u32,
        format.size.1 as u32,
    ))
}

/// Decodes a data-URL payload and converts it to the device's native image
/// format in a single `spawn_blocking` call, keeping all CPU work off the
/// Tokio runtime.
async fn decode_and_convert_button_image(
    device_id: &str,
    position: u8,
    format: ImageFormat,
    payload: Arc<str>,
) -> Result<Vec<u8>, MirajazzError> {
    let worker_device_id = device_id.to_string();
    let join_device_id = worker_device_id.clone();

    spawn_blocking(move || {
        let decoded = decode_button_image(&worker_device_id, position, format, &payload)?;
        convert_image_with_format_sync(format, decoded)
    })
    .await
    .map_err(|err| {
        log::error!(
            "Image decode+convert task panicked for device {}, button {}: {}",
            join_device_id,
            position,
            err
        );
        MirajazzError::BadData
    })?
}

/// Synchronous wrapper for mirajazz image conversion, usable inside
/// `spawn_blocking`. The upstream `convert_image_with_format` uses
/// `block_in_place` internally, but we call the same image operations
/// directly here to avoid the extra async layer.
fn convert_image_with_format_sync(
    image_format: ImageFormat,
    image: DynamicImage,
) -> Result<Vec<u8>, MirajazzError> {
    // We can safely call the async version in a blocking context via
    // a lightweight single-threaded runtime, but since mirajazz's impl
    // is actually sync behind block_in_place, we use futures_lite to
    // drive it.
    futures_lite::future::block_on(convert_image_with_format(image_format, image))
        .map_err(MirajazzError::ImageError)
}

/// Decides what to do with a key, given the queued operation and what it shows now
fn plan_key_update(
    op: Option<&BatchedRenderOp>,
    shown_hash: Option<u64>,
    clear_all: bool,
    redraw: bool,
) -> KeyUpdate {
    let new_hash = match op {
        Some(BatchedRenderOp::Image { image_hash, .. }) => Some(*image_hash),
        Some(BatchedRenderOp::Converted(image)) => Some(image.hash),
        Some(BatchedRenderOp::Clear) | None => None,
    };

    match op {
        _ if new_hash.is_some() => {
            if shown_hash != new_hash {
                KeyUpdate::Draw
            } else if redraw {
                KeyUpdate::Resend
            } else {
                KeyUpdate::Keep
            }
        }
        None if !clear_all => match shown_hash {
            _ if !redraw => KeyUpdate::Keep,
            Some(_) => KeyUpdate::Resend,
            None => KeyUpdate::Blank,
        },
        // Cleared, either on its own or along with the whole screen
        _ if redraw || shown_hash.is_some() => KeyUpdate::Blank,
        _ => KeyUpdate::Keep,
    }
}

impl RenderBatch {
    fn has_images(&self) -> bool {
        self.ops
            .iter()
            .any(|op| !matches!(op, None | Some(BatchedRenderOp::Clear)))
    }

    /// Page switches and changes to the whole screen don't wait for the device to rest
    fn is_urgent(&self) -> bool {
        self.clear_all || self.redraw || self.sleep || self.brightness.is_some()
    }

    fn apply(&mut self, command: RenderCommand) {
        match command {
            RenderCommand::SetImage {
                position,
                image_hash,
                payload,
            } => self.set(
                position,
                BatchedRenderOp::Image {
                    image_hash,
                    payload,
                },
            ),
            RenderCommand::ClearButton { position } => self.set(position, BatchedRenderOp::Clear),
            RenderCommand::ClearAll => {
                self.clear_all = true;
                self.await_page = true;
                self.ops.fill(None);
            }
            RenderCommand::ShowImage { position, image } => {
                self.set(position, BatchedRenderOp::Converted(image));
            }
            RenderCommand::Redraw => self.redraw = true,
            RenderCommand::SetBrightness(brightness) => self.brightness = Some(brightness),
            RenderCommand::Sleep => self.sleep = true,
        }
    }

    /// Takes everything but the animation frames, which stay here until the screen is lit
    fn take_without_frames(&mut self) -> RenderBatch {
        let mut batch = std::mem::take(self);
        for (kept, op) in self.ops.iter_mut().zip(batch.ops.iter_mut()) {
            if matches!(op, Some(BatchedRenderOp::Converted(_))) {
                *kept = op.take();
            }
        }
        batch
    }

    /// Takes the keys for the next draw: a single animated one, the one that was drawn the
    /// longest ago, and all the others. The rest of the animated keys stay here.
    fn take_turn(&mut self, drawn_at: &[Option<Instant>; KEY_COUNT]) -> RenderBatch {
        let mut batch = std::mem::take(self);
        let animated =
            drawn_at.map(|drawn_at| drawn_at.is_some_and(|at| at.elapsed() < ANIMATED_WITHIN));
        let next = (0..KEY_COUNT)
            .filter(|index| animated[*index] && batch.ops[*index].is_some())
            .min_by_key(|index| drawn_at[*index]);

        for (index, animated) in animated.into_iter().enumerate() {
            if animated && Some(index) != next {
                self.ops[index] = batch.ops[index].take();
            }
        }
        batch
    }

    fn set(&mut self, position: u8, op: BatchedRenderOp) {
        // Out-of-range positions are logged by the validation
        if let Ok(index) = validate_button_position(position) {
            self.ops[index] = Some(op);
        }
    }
}

/// Images that were sent to the device
struct Drawn {
    images: usize,
    started: Instant,
    finished: Instant,
}

impl Drawn {
    /// When the device is ready for more images
    fn rested_at(&self, interval: Duration) -> Instant {
        let rest = (interval * self.images as u32).min(MAX_REST);
        (self.started + rest).max(self.finished + MIN_REST)
    }
}

/// Waits until the device has rested. Newer images replace the ones that are waiting.
async fn wait_for_rest(
    command_rx: &mut mpsc::UnboundedReceiver<RenderCommand>,
    batch: &mut RenderBatch,
    rested_at: Instant,
) {
    while !batch.is_urgent() {
        match tokio::time::timeout_at(rested_at.into(), command_rx.recv()).await {
            Ok(Some(command)) => batch.apply(command),
            Ok(None) | Err(_) => break,
        }
    }
}

/// Waits for the keys of a new page: until all of them are in, they stop coming, or
/// `PAGE_SWITCH_TIMEOUT` passes.
async fn collect_page(
    command_rx: &mut mpsc::UnboundedReceiver<RenderCommand>,
    batch: &mut RenderBatch,
) {
    let mut deadline = Instant::now() + PAGE_SWITCH_TIMEOUT;

    while batch.ops.iter().any(Option::is_none) {
        // Animation frames come right away, before OpenDeck has rendered anything
        let page_started = batch
            .ops
            .iter()
            .any(|op| !matches!(op, None | Some(BatchedRenderOp::Converted(_))));
        let wait_until = if page_started {
            deadline.min(Instant::now() + PAGE_SWITCH_QUIET)
        } else {
            deadline
        };

        match tokio::time::timeout_at(wait_until.into(), command_rx.recv()).await {
            Ok(Some(command)) => {
                if command == RenderCommand::ClearAll {
                    // Yet another page, start over
                    deadline = Instant::now() + PAGE_SWITCH_TIMEOUT;
                }
                batch.apply(command);
            }
            Ok(None) | Err(_) => break,
        }
    }
    batch.await_page = false;
}

async fn build_render_assets(
    kind: &Kind,
) -> Result<(Vec<ImageFormat>, Vec<Arc<Vec<u8>>>), MirajazzError> {
    let button_formats = (0..KEY_COUNT)
        .map(|position| get_image_format_for_key(kind, position as u8))
        .collect::<Vec<_>>();

    // Every key has the same format
    let format = get_image_format_for_key(kind, 0);
    let black_image = blank_button_image(format.size.0 as u32, format.size.1 as u32);
    let black_frame = Arc::new(convert_image_with_format(format, black_image).await?);

    Ok((button_formats, vec![black_frame; KEY_COUNT]))
}

async fn clear_screen(
    device: &Device,
    device_id: &str,
    kind: &Kind,
    black_frames: &[Arc<Vec<u8>>],
) -> Result<(), MirajazzError> {
    match device.clear_all_button_images().await {
        // mirajazz only commits the clear on protocol v2 and newer, and its flush sends
        // nothing without queued images, so v1 could keep showing the old icons.
        Ok(()) if kind.protocol_version() >= 2 => return Ok(()),
        Ok(()) => {}
        Err(err) => {
            log::warn!(
                "Failed to clear all button images natively for device {}, falling back to per-key black frames: {}",
                device_id,
                err
            );

            for (position, frame) in black_frames.iter().enumerate() {
                upload_button_image(device, kind, position as u8, frame).await?;
            }
        }
    }

    commit(device).await
}

async fn clear_screen_for_kind(
    device: &Device,
    device_id: &str,
    kind: &Kind,
) -> Result<(), MirajazzError> {
    let (_, black_frames) = build_render_assets(kind).await?;
    clear_screen(device, device_id, kind, &black_frames).await
}

async fn remove_renderer_handle(device_id: &str, handle: &Arc<DeviceRenderHandle>) {
    let mut renderers = DEVICE_RENDERERS.lock().await;
    if renderers
        .get(device_id)
        .is_some_and(|existing| Arc::ptr_eq(existing, handle))
    {
        renderers.remove(device_id);
    }
}

async fn get_device_renderer(
    device: &Device,
    device_id: &str,
) -> Result<Arc<DeviceRenderHandle>, MirajazzError> {
    use std::collections::hash_map::Entry;

    let mut renderers = DEVICE_RENDERERS.lock().await;
    match renderers.entry(device_id.to_string()) {
        Entry::Occupied(e) => Ok(e.get().clone()),
        Entry::Vacant(e) => {
            let kind = resolve_device_kind(device, device_id)?;
            let (command_tx, command_rx) = mpsc::unbounded_channel();
            let handle = Arc::new(DeviceRenderHandle {
                command_tx,
                shutdown_token: CancellationToken::new(),
            });
            e.insert(handle.clone());
            drop(renderers);
            TRACKER.spawn(render_worker(
                device_id.to_string(),
                kind,
                handle.clone(),
                command_rx,
            ));
            Ok(handle)
        }
    }
}

async fn enqueue_render_command(
    device: &Device,
    device_id: &str,
    command: RenderCommand,
) -> Result<(), MirajazzError> {
    for _ in 0..2 {
        let renderer = get_device_renderer(device, device_id).await?;
        if renderer.command_tx.send(command.clone()).is_ok() {
            return Ok(());
        }
        remove_renderer_handle(device_id, &renderer).await;
    }

    log::warn!("Render queue is unavailable for device {}", device_id);
    Err(MirajazzError::BadData)
}

/// Draws a batch, returns what was sent to the device, if anything
#[allow(clippy::too_many_arguments)]
async fn process_render_batch(
    device: &Device,
    device_id: &str,
    kind: &Kind,
    button_formats: &[ImageFormat],
    black_frames: &[Arc<Vec<u8>>],
    converted_image_cache: &mut LruCache<ConvertedImageCacheKey, Arc<Vec<u8>>>,
    shown: &mut [Option<KeyImage>; KEY_COUNT],
    batch: RenderBatch,
) -> Result<Option<Drawn>, MirajazzError> {
    let io_lock = device_io_lock(device_id).await;

    if batch.clear_all && !batch.has_images() && !batch.redraw {
        let _io = io_lock.lock().await;
        clear_screen(device, device_id, kind, black_frames).await?;
        shown.fill(None);
        return Ok(None);
    }

    let RenderBatch {
        ops,
        clear_all,
        redraw,
        ..
    } = batch;

    // Phase 1: Work out what to send to each key (`None` blanks it), resolving cache hits.
    // Cache misses are launched in parallel so all CPU work overlaps.
    let mut uploads: Vec<(usize, Option<KeyImage>)> = Vec::new();
    let mut decode_tasks: tokio::task::JoinSet<(usize, Result<KeyImage, MirajazzError>)> =
        tokio::task::JoinSet::new();

    for (index, op) in ops.into_iter().enumerate() {
        let shown_hash = shown[index].as_ref().map(|image| image.hash);

        match plan_key_update(op.as_ref(), shown_hash, clear_all, redraw) {
            KeyUpdate::Keep => {}
            KeyUpdate::Blank => uploads.push((index, None)),
            KeyUpdate::Resend => uploads.push((index, shown[index].clone())),
            KeyUpdate::Draw => {
                let (image_hash, payload) = match op {
                    Some(BatchedRenderOp::Image {
                        image_hash,
                        payload,
                    }) => (image_hash, payload),
                    Some(BatchedRenderOp::Converted(image)) => {
                        uploads.push((index, Some(image)));
                        continue;
                    }
                    Some(BatchedRenderOp::Clear) | None => continue,
                };
                let format = button_formats[index];
                let cache_key = converted_image_cache_key(image_hash, format);

                if let Some(cached) = converted_image_cache.get(&cache_key) {
                    // Cache hit — resolve immediately
                    let image = KeyImage {
                        hash: image_hash,
                        data: cached.clone(),
                    };
                    uploads.push((index, Some(image)));
                } else {
                    // Cache miss — launch decode+convert in parallel
                    let dev_id = device_id.to_string();
                    decode_tasks.spawn(async move {
                        let result =
                            decode_and_convert_button_image(&dev_id, index as u8, format, payload)
                                .await
                                .map(|data| KeyImage {
                                    hash: image_hash,
                                    data: Arc::new(data),
                                });
                        (index, result)
                    });
                }
            }
        }
    }

    // Wait for all parallel decode tasks to complete
    while let Some(result) = decode_tasks.join_next().await {
        match result {
            Ok((index, Ok(image))) => {
                // Insert into cache (LRU evicts the oldest entry automatically when full)
                let cache_key = converted_image_cache_key(image.hash, button_formats[index]);
                converted_image_cache.put(cache_key, image.data.clone());
                uploads.push((index, Some(image)));
            }
            Ok((index, Err(MirajazzError::BadData | MirajazzError::ImageError(_)))) => {
                // Non-fatal image error, skip this button. After a page switch or a wake
                // up the key can't keep what it had, so blank it.
                if clear_all || redraw {
                    uploads.push((index, None));
                }
            }
            Ok((_, Err(err))) => return Err(err),
            Err(join_err) => {
                log::error!("Image decode task panic: {}", join_err);
            }
        }
    }

    let images = uploads.len();
    if images == 0 {
        return Ok(None);
    }

    // Deterministic device write order
    uploads.sort_by_key(|(index, _)| *index);

    log::debug!(
        "Processing render batch: device_id={}, clear_all={}, redraw={}, uploads={}",
        device_id,
        clear_all,
        redraw,
        images
    );

    // Phase 2: Write to device sequentially (required by USB/HID protocol)
    // For large batches, add a small delay between writes: the firmware drops button
    // reports when it gets images without a break.
    let is_large_batch = images > LARGE_BATCH_THRESHOLD;
    let io = io_lock.lock().await;

    if redraw {
        turn_display_on(device).await?;
        with_write_timeout("brightness", device.set_brightness(io.brightness)).await?;
    }

    let started = Instant::now();
    let mut bytes = 0;
    for (index, image) in uploads {
        let data = image
            .as_ref()
            .map_or(&black_frames[index], |image| &image.data);
        upload_button_image(device, kind, index as u8, data).await?;
        bytes += data.len();
        shown[index] = image;

        if is_large_batch {
            tokio::time::sleep(LARGE_BATCH_WRITE_DELAY).await;
        }
    }

    commit(device).await?;
    let finished = Instant::now();
    log::debug!(
        "Sent {} images ({} bytes) to {} in {:?}",
        images,
        bytes,
        device_id,
        finished - started
    );
    Ok(Some(Drawn {
        images,
        started,
        finished,
    }))
}

async fn render_worker(
    device_id: String,
    kind: Kind,
    handle: Arc<DeviceRenderHandle>,
    mut command_rx: mpsc::UnboundedReceiver<RenderCommand>,
) {
    let (button_formats, black_frames) = match build_render_assets(&kind).await {
        Ok(assets) => assets,
        Err(err) => {
            handle_error(&device_id, err).await;
            remove_renderer_handle(&device_id, &handle).await;
            return;
        }
    };
    let mut converted_image_cache =
        LruCache::new(NonZeroUsize::new(IMAGE_CACHE_LIMIT).expect("cache limit must be non-zero"));
    let mut shown: [Option<KeyImage>; KEY_COUNT] = Default::default();
    // Outlives an iteration while the device sleeps or is dark, to draw the latest images
    // when it lights up
    let mut batch = RenderBatch::default();
    let mut rested_at = Instant::now();
    let mut drawn_at: [Option<Instant>; KEY_COUNT] = [None; KEY_COUNT];
    // Some keys are still waiting for their turn
    let mut turns_left = false;

    loop {
        if !std::mem::take(&mut turns_left) {
            let recv = tokio::select! {
                recv = command_rx.recv() => recv,
                _ = handle.shutdown_token.cancelled() => None,
            };

            let Some(command) = recv else {
                break;
            };

            if matches!(command, RenderCommand::SetImage { .. }) {
                // Images usually come in bursts. A short window collapses them into one batch.
                tokio::select! {
                    _ = tokio::time::sleep(IMAGE_BATCH_WINDOW) => {},
                    _ = handle.shutdown_token.cancelled() => break,
                }
            }

            batch.apply(command);
        }

        while let Ok(command) = command_rx.try_recv() {
            batch.apply(command);
        }

        tokio::select! {
            _ = wait_for_rest(&mut command_rx, &mut batch, rested_at) => {},
            _ = handle.shutdown_token.cancelled() => break,
        }

        if batch.await_page {
            tokio::select! {
                _ = collect_page(&mut command_rx, &mut batch) => {},
                _ = handle.shutdown_token.cancelled() => break,
            }
        }

        let Some(device) = DEVICES.read().await.get(&device_id).cloned() else {
            break;
        };

        let turn_off = std::mem::take(&mut batch.sleep);

        let brightness_result = match batch.brightness.take() {
            Some(brightness) => write_brightness(&device, &device_id, brightness).await,
            None => Ok(()),
        };

        let result = if let Err(err) = brightness_result {
            Err(err)
        } else if sleep::is_asleep(&device_id) {
            // A USB reset and the system waking up ask for a redraw, and may have turned
            // the display on
            if std::mem::take(&mut batch.redraw) || turn_off {
                turn_display_off(&device, &device_id).await.map(|()| None)
            } else {
                Ok(None)
            }
        } else {
            // Drawing can break the key input, so don't animate a screen nobody can see
            let ready = if is_dark(&device_id).await {
                batch.take_without_frames()
            } else if batch.clear_all || batch.redraw {
                drawn_at.fill(None);
                std::mem::take(&mut batch)
            } else {
                let turn = batch.take_turn(&drawn_at);
                turns_left = batch.ops.iter().any(Option::is_some);
                for (drawn_at, op) in drawn_at.iter_mut().zip(&turn.ops) {
                    if op.is_some() {
                        *drawn_at = Some(Instant::now());
                    }
                }
                turn
            };
            process_render_batch(
                device.as_ref(),
                &device_id,
                &kind,
                &button_formats,
                &black_frames,
                &mut converted_image_cache,
                &mut shown,
                ready,
            )
            .await
        };

        match result {
            Ok(None) => {}
            Ok(Some(drawn)) => rested_at = drawn.rested_at(*IMAGE_INTERVAL),
            Err(err) => {
                if !handle_error(&device_id, err).await {
                    break;
                }
            }
        }

        // Yield to let the input reader task process any pending HID reports
        // that arrived while the device was busy with image writes.
        tokio::task::yield_now().await;
    }

    remove_renderer_handle(&device_id, &handle).await;
}

/// Restores the display after the system wakes up or a USB reset: the device may have lost its images
/// without disconnecting, and unchanged images are otherwise never sent again.
pub async fn redraw(device: &Device, device_id: &str) -> Result<(), MirajazzError> {
    enqueue_render_command(device, device_id, RenderCommand::Redraw).await
}

/// Turns the display off until a key is pressed
pub async fn sleep_until_key_press(device_id: &str) -> Result<(), MirajazzError> {
    log::info!("Putting {} to sleep", device_id);
    let Some(device) = DEVICES.read().await.get(device_id).cloned() else {
        return Ok(());
    };
    enqueue_render_command(&device, device_id, RenderCommand::Sleep).await
}

async fn wake_up(device_id: &str) {
    log::info!("Waking {} up", device_id);
    let Some(device) = DEVICES.read().await.get(device_id).cloned() else {
        return;
    };
    if let Err(err) = redraw(&device, device_id).await {
        log::warn!("Failed to wake {} up: {}", device_id, err);
    }
}

/// The kind of a device, if it is connected
pub async fn device_kind(device_id: &str) -> Option<Kind> {
    let devices = DEVICES.read().await;
    let device = devices.get(device_id)?;
    Kind::from_vid_pid(device.vid, device.pid)
}

/// Converts an image to the format of the device. CPU heavy, keep it off the runtime.
pub fn encode_key_image(kind: &Kind, image: DynamicImage) -> Result<KeyImage, MirajazzError> {
    // Every key has the same format
    let format = get_image_format_for_key(kind, 0);
    let image = normalize_button_image(image, format.size.0 as u32, format.size.1 as u32);
    let data = convert_image_with_format_sync(format, image)?;

    let mut hasher = AHasher::default();
    data.hash(&mut hasher);
    Ok(KeyImage {
        hash: hasher.finish(),
        data: Arc::new(data),
    })
}

/// Shows a converted image on a key. Returns false if the device is not connected.
pub async fn show_key_image(device_id: &str, position: u8, image: KeyImage) -> bool {
    let Some(device) = DEVICES.read().await.get(device_id).cloned() else {
        return false;
    };
    enqueue_render_command(
        &device,
        device_id,
        RenderCommand::ShowImage { position, image },
    )
    .await
    .is_ok()
}

/// Handles different combinations of "set image" event, including clearing the specific buttons and whole device
pub async fn handle_set_image(device: &Device, evt: SetImageEvent) -> Result<(), MirajazzError> {
    let device_id = evt.device.clone();

    match (evt.position, evt.image) {
        (Some(position), Some(image)) => {
            validate_button_position(position)?;
            enqueue_render_command(
                device,
                &device_id,
                RenderCommand::SetImage {
                    position,
                    image_hash: hash_image_payload(&image),
                    payload: Arc::from(image),
                },
            )
            .await?;
        }
        (Some(position), None) => {
            validate_button_position(position)?;
            enqueue_render_command(device, &device_id, RenderCommand::ClearButton { position })
                .await?;
        }
        (None, None) => {
            enqueue_render_command(device, &device_id, RenderCommand::ClearAll).await?;
        }
        _ => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use image::{DynamicImage, GenericImageView, ImageBuffer, Rgb};
    use mirajazz::types::{ImageMirroring, ImageMode, ImageRotation};

    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use crate::mappings::{KEY_COUNT, Kind};

    use super::{
        DEVICE_RENDERERS, DeviceRenderHandle, render_worker,
        shutdown_renderers,
        BatchedRenderOp, KeyImage, KeyUpdate, PAGE_SWITCH_QUIET, PAGE_SWITCH_TIMEOUT,
        RenderBatch, RenderCommand, build_render_assets, collect_page,
        converted_image_cache_key, image_reports, normalize_button_image, plan_key_update,
        wait_for_rest, DEFAULT_IMAGE_INTERVAL, Drawn, MAX_REST, MIN_REST,
        parse_image_interval,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_stops_render_workers() {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let handle = Arc::new(DeviceRenderHandle {
            command_tx,
            shutdown_token: CancellationToken::new(),
        });
        DEVICE_RENDERERS
            .lock()
            .await
            .insert("test-device".to_string(), handle.clone());
        let worker = tokio::spawn(render_worker(
            "test-device".to_string(),
            Kind::AMPGD6,
            handle,
            command_rx,
        ));

        shutdown_renderers().await;

        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .expect("render worker did not stop")
            .unwrap();
    }

    fn set_image(position: u8, image_hash: u64) -> RenderCommand {
        RenderCommand::SetImage {
            position,
            image_hash,
            payload: "a".into(),
        }
    }

    fn image_op(image_hash: u64) -> BatchedRenderOp {
        BatchedRenderOp::Image {
            image_hash,
            payload: "a".into(),
        }
    }

    #[test]
    fn only_changed_keys_are_sent() {
        let plan = |op: Option<BatchedRenderOp>, shown| {
            plan_key_update(op.as_ref(), shown, false, false)
        };

        assert_eq!(plan(Some(image_op(42)), Some(42)), KeyUpdate::Keep);
        assert_eq!(plan(Some(image_op(33)), Some(11)), KeyUpdate::Draw);
        assert_eq!(plan(Some(image_op(33)), None), KeyUpdate::Draw);
        assert_eq!(plan(Some(BatchedRenderOp::Clear), None), KeyUpdate::Keep);
        assert_eq!(plan(Some(BatchedRenderOp::Clear), Some(7)), KeyUpdate::Blank);
        assert_eq!(plan(None, Some(7)), KeyUpdate::Keep);
    }

    #[test]
    fn page_switch_blanks_only_leftover_keys() {
        let plan = |op: Option<BatchedRenderOp>, shown| {
            plan_key_update(op.as_ref(), shown, true, false)
        };

        assert_eq!(plan(Some(image_op(42)), Some(42)), KeyUpdate::Keep);
        assert_eq!(plan(None, Some(7)), KeyUpdate::Blank);
        assert_eq!(plan(None, None), KeyUpdate::Keep);
    }

    fn converted(hash: u64) -> KeyImage {
        KeyImage {
            hash,
            data: Arc::new(vec![]),
        }
    }

    #[test]
    fn animation_frames_are_sent_once() {
        let op = BatchedRenderOp::Converted(converted(5));

        assert_eq!(plan_key_update(Some(&op), Some(5), false, false), KeyUpdate::Keep);
        assert_eq!(plan_key_update(Some(&op), Some(4), false, false), KeyUpdate::Draw);
        assert_eq!(plan_key_update(Some(&op), Some(5), false, true), KeyUpdate::Resend);
    }

    #[test]
    fn animation_frames_wait_while_the_screen_is_dark() {
        let frame = |hash| RenderCommand::ShowImage {
            position: 0,
            image: converted(hash),
        };
        let mut batch = RenderBatch::default();
        batch.apply(RenderCommand::ClearAll);
        batch.apply(frame(5));
        batch.apply(set_image(1, 7));

        let ready = batch.take_without_frames();
        assert!(ready.clear_all);
        assert_eq!(ready.ops[0], None);
        assert_eq!(ready.ops[1], Some(image_op(7)));

        // Only the latest frame is left to draw
        batch.apply(frame(6));
        assert!(!batch.clear_all);
        assert_eq!(batch.ops[0], Some(BatchedRenderOp::Converted(converted(6))));
        assert_eq!(batch.ops[1], None);

        // Unless the key shows something else by then
        batch.apply(set_image(0, 8));
        assert_eq!(batch.take_without_frames().ops[0], Some(image_op(8)));
    }

    #[test]
    fn animated_keys_take_turns() {
        let now = Instant::now();
        let mut drawn_at = [None; KEY_COUNT];
        drawn_at[0] = Some(now - Duration::from_millis(100));
        drawn_at[1] = Some(now - Duration::from_millis(300));
        drawn_at[2] = Some(now - Duration::from_millis(200));
        let mut batch = RenderBatch::default();
        for position in [0, 1, 2, 7, 8] {
            batch.apply(set_image(position, 1));
        }
        let keys = |batch: &RenderBatch| -> Vec<usize> {
            (0..KEY_COUNT).filter(|key| batch.ops[*key].is_some()).collect()
        };

        // The other keys don't have to wait
        assert_eq!(keys(&batch.take_turn(&drawn_at)), [1, 7, 8]);
        assert_eq!(keys(&batch), [0, 2]);

        // Even if the first one has a new frame again
        drawn_at[1] = Some(now);
        batch.apply(set_image(1, 2));
        assert_eq!(keys(&batch.take_turn(&drawn_at)), [2]);
        drawn_at[2] = Some(now);
        assert_eq!(keys(&batch.take_turn(&drawn_at)), [0]);
        assert_eq!(keys(&batch.take_turn(&drawn_at)), [1]);
        assert!(keys(&batch).is_empty());
    }

    #[test]
    fn more_images_need_a_longer_rest() {
        let started = Instant::now();
        let interval = DEFAULT_IMAGE_INTERVAL;
        let rest = |images, upload| {
            let drawn = Drawn {
                images,
                started,
                finished: started + upload,
            };
            drawn.rested_at(interval) - started
        };
        let fast = Duration::from_millis(10);

        // The upload is part of the interval
        assert_eq!(rest(1, fast), interval);
        assert_eq!(rest(2, fast), interval * 2);
        assert_eq!(rest(KEY_COUNT, fast), MAX_REST);
        // But the device always gets some rest
        assert_eq!(rest(1, interval), interval + MIN_REST);
    }

    #[test]
    fn image_interval_can_be_overridden() {
        let parse = parse_image_interval;
        assert_eq!(parse(None), DEFAULT_IMAGE_INTERVAL);
        assert_eq!(parse(Some("fast")), DEFAULT_IMAGE_INTERVAL);
        assert_eq!(parse(Some(" 90 ")), Duration::from_millis(90));
        assert_eq!(parse(Some("0")), Duration::from_millis(60));
        assert_eq!(parse(Some("5000")), Duration::from_millis(400));
    }

    #[tokio::test]
    async fn images_are_merged_while_the_device_rests() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for hash in [1, 2, 3] {
            tx.send(set_image(0, hash)).unwrap();
        }
        tx.send(set_image(1, 4)).unwrap();
        let mut batch = RenderBatch::default();
        let rested_at = Instant::now() + Duration::from_millis(50);

        wait_for_rest(&mut rx, &mut batch, rested_at).await;

        assert!(Instant::now() >= rested_at);
        assert_eq!(batch.ops[0], Some(image_op(3)));
        assert_eq!(batch.ops[1], Some(image_op(4)));
    }

    #[tokio::test]
    async fn page_switches_do_not_wait_for_the_rest() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(set_image(0, 1)).unwrap();
        tx.send(RenderCommand::ClearAll).unwrap();
        let mut batch = RenderBatch::default();
        let rested_at = Instant::now() + Duration::from_secs(60);

        wait_for_rest(&mut rx, &mut batch, rested_at).await;

        assert!(Instant::now() < rested_at);
        assert!(batch.await_page);
    }

    #[test]
    fn latest_brightness_wins() {
        let mut batch = RenderBatch::default();
        batch.apply(RenderCommand::SetBrightness(0));
        batch.apply(RenderCommand::SetBrightness(70));

        assert_eq!(batch.brightness, Some(70));
    }

    #[tokio::test]
    async fn animation_frames_do_not_cut_the_page_short() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut batch = RenderBatch::default();
        batch.apply(RenderCommand::ClearAll);
        batch.apply(RenderCommand::ShowImage {
            position: 0,
            image: converted(5),
        });
        tokio::spawn(async move {
            tokio::time::sleep(PAGE_SWITCH_QUIET + Duration::from_millis(50)).await;
            tx.send(set_image(1, 7)).unwrap();
            // Keep the channel open
            tokio::time::sleep(PAGE_SWITCH_TIMEOUT).await;
        });

        collect_page(&mut rx, &mut batch).await;

        assert_eq!(batch.ops[1], Some(image_op(7)));
        assert!(!batch.await_page);
    }

    #[test]
    fn redraw_sends_every_key() {
        let plan = |op: Option<BatchedRenderOp>, shown, clear_all| {
            plan_key_update(op.as_ref(), shown, clear_all, true)
        };

        assert_eq!(plan(None, Some(7), false), KeyUpdate::Resend);
        assert_eq!(plan(None, None, false), KeyUpdate::Blank);
        assert_eq!(plan(Some(image_op(7)), Some(7), false), KeyUpdate::Resend);
        assert_eq!(plan(Some(image_op(8)), Some(7), false), KeyUpdate::Draw);
        assert_eq!(plan(None, Some(7), true), KeyUpdate::Blank);
    }

    #[test]
    fn latest_command_wins_for_same_button() {
        let mut batch = RenderBatch::default();
        batch.apply(set_image(2, 10));
        batch.apply(RenderCommand::ClearButton { position: 2 });

        assert!(!batch.clear_all);
        assert_eq!(batch.ops[2], Some(BatchedRenderOp::Clear));
    }

    #[test]
    fn clear_all_only_discards_earlier_updates() {
        let mut batch = RenderBatch::default();
        batch.apply(set_image(1, 10));
        batch.apply(RenderCommand::ClearAll);
        batch.apply(set_image(4, 99));

        assert!(batch.clear_all);
        assert_eq!(batch.ops[1], None);
        assert_eq!(batch.ops[4], Some(image_op(99)));
    }

    #[test]
    fn out_of_range_button_is_ignored() {
        let mut batch = RenderBatch::default();
        batch.apply(set_image(KEY_COUNT as u8, 10));

        assert!(batch.ops.iter().all(Option::is_none));
    }

    #[test]
    fn clear_only_batch_keeps_native_clear_path_available() {
        let mut batch = RenderBatch::default();
        batch.apply(RenderCommand::ClearAll);
        batch.apply(RenderCommand::ClearButton { position: 3 });
        assert!(!batch.has_images());

        batch.apply(set_image(3, 55));
        assert!(batch.has_images());
    }

    #[tokio::test]
    async fn page_is_ready_as_soon_as_all_keys_arrive() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for position in 0..KEY_COUNT as u8 {
            tx.send(set_image(position, 1)).unwrap();
        }
        let mut batch = RenderBatch::default();
        batch.apply(RenderCommand::ClearAll);

        let started = Instant::now();
        collect_page(&mut rx, &mut batch).await;

        assert!(started.elapsed() < PAGE_SWITCH_QUIET);
        assert!(batch.ops.iter().all(Option::is_some));
    }

    #[tokio::test]
    async fn page_waits_for_keys_rendered_after_the_clear() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            // OpenDeck sends each image at least 10ms after clearing the screen
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.send(set_image(0, 1)).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.send(set_image(1, 2)).unwrap();
            tx.closed().await;
        });
        let mut batch = RenderBatch::default();
        batch.apply(RenderCommand::ClearAll);

        collect_page(&mut rx, &mut batch).await;

        assert_eq!(batch.ops[0], Some(image_op(1)));
        assert_eq!(batch.ops[1], Some(image_op(2)));
    }

    #[tokio::test]
    async fn empty_page_stops_waiting_at_the_timeout() {
        let (_tx, mut rx) = mpsc::unbounded_channel();
        let mut batch = RenderBatch::default();
        batch.apply(RenderCommand::ClearAll);

        let started = Instant::now();
        collect_page(&mut rx, &mut batch).await;

        assert!(started.elapsed() >= PAGE_SWITCH_TIMEOUT);
        assert!(!batch.has_images());
    }

    #[test]
    fn led_report_matches_the_official_software() {
        let report = super::led_report(&[[1, 2, 3], [4, 5, 6]]);
        assert_eq!(report, b"\0CRT\x41\x64\x02\x01\x02\x03\x04\x05\x06");
    }

    #[test]
    fn image_upload_is_split_into_padded_reports() {
        for packet_size in [512, 1024] {
            let data = vec![7u8; packet_size + 1];
            let reports = image_reports(4, &data, packet_size);

            assert_eq!(reports.len(), 3);
            assert!(reports.iter().all(|report| report.len() == packet_size + 1));

            let [high, low] = (data.len() as u16).to_be_bytes();
            assert_eq!(&reports[0][..11], b"\0CRT\0\0BAT\0\0");
            assert_eq!(&reports[0][11..15], &[high, low, 5, 0]);
            assert_eq!(reports[1][0], 0);
            assert!(reports[1][1..].iter().all(|byte| *byte == 7));
            assert_eq!(&reports[2][..3], &[0, 7, 0]);
        }
    }

    #[test]
    fn converted_image_cache_key_includes_format() {
        let jpeg = mirajazz::types::ImageFormat {
            mode: ImageMode::JPEG,
            size: (100, 100),
            rotation: ImageRotation::Rot180,
            mirror: ImageMirroring::None,
        };
        let bmp = mirajazz::types::ImageFormat {
            mode: ImageMode::BMP,
            size: (100, 100),
            rotation: ImageRotation::Rot180,
            mirror: ImageMirroring::None,
        };

        assert_ne!(
            converted_image_cache_key(7, jpeg),
            converted_image_cache_key(7, bmp)
        );
    }

    #[test]
    fn normalized_image_keeps_requested_dimensions() {
        let source = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(100, 100, Rgb([255, 255, 255])));

        let normalized = normalize_button_image(source, 100, 100);

        assert_eq!(normalized.dimensions(), (100, 100));
    }

    #[test]
    fn normalized_image_preserves_center_content() {
        let source = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(100, 100, Rgb([255, 255, 255])));

        let normalized = normalize_button_image(source, 100, 100).to_rgb8();

        assert_eq!(normalized.get_pixel(50, 50), &Rgb([255, 255, 255]));
        assert_eq!(normalized.get_pixel(0, 0), &Rgb([255, 255, 255]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn build_render_assets_preconverts_black_frames() {
        let (formats, black_frames) = build_render_assets(&Kind::AMPGD6).await.unwrap();

        assert_eq!(formats.len(), KEY_COUNT);
        assert_eq!(black_frames.len(), KEY_COUNT);
        assert!(black_frames.iter().all(|payload| !payload.is_empty()));
    }
}
