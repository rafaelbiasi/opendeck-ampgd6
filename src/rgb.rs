//! LED strip of the D6: a color, or off.
//!
//! Each device keeps its color until the plugin exits, and gets it back when it
//! reconnects.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
};

use openaction::SettingsValue;
use tokio_util::sync::CancellationToken;

use crate::{TRACKER, device::write_led_colors};

pub const COLOR_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.ledcolor";
pub const OFF_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.ledoff";

const LED_COUNT: usize = 18;
/// The default color of the official plugin
const DEFAULT_COLOR: [u8; 3] = [67, 23, 105];
const OFF: [u8; 3] = [0, 0, 0];

struct DeviceLighting {
    color: [u8; 3],
    /// Cancels the write of this color if a newer one comes before it is sent
    token: CancellationToken,
}

static LIGHTING: LazyLock<Mutex<HashMap<String, DeviceLighting>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lighting() -> MutexGuard<'static, HashMap<String, DeviceLighting>> {
    LIGHTING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Handles a key press of one of the LED actions
pub fn key_down(action: &str, device_id: &str, settings: &SettingsValue) {
    match action {
        COLOR_UUID => apply(device_id, color_setting(settings)),
        OFF_UUID => apply(device_id, OFF),
        _ => {}
    }
}

/// Shows a new color of a color key right away
pub fn settings_changed(action: &str, device_id: &str, settings: &SettingsValue) {
    if action == COLOR_UUID {
        apply(device_id, color_setting(settings));
    }
}

/// Sends the color again, after the device reconnects
pub async fn restore(device_id: &str) {
    let color = lighting().get(device_id).map(|state| state.color);
    if let Some(color) = color {
        apply(device_id, color);
    }
}

/// Drops the writes that are still waiting
pub fn stop_all() {
    for (_, state) in lighting().drain() {
        state.token.cancel();
    }
}

/// Sends a color without holding back the caller, an openaction handler
fn apply(device_id: &str, color: [u8; 3]) {
    log::info!("LED color of {}: {:?}", device_id, color);
    let token = CancellationToken::new();
    let previous = lighting().insert(
        device_id.to_string(),
        DeviceLighting {
            color,
            token: token.clone(),
        },
    );
    if let Some(previous) = previous {
        previous.token.cancel();
    }

    let device_id = device_id.to_string();
    TRACKER.spawn(async move {
        let colors = [color; LED_COUNT];
        tokio::select! {
            result = write_led_colors(&device_id, &colors) => {
                // Not fatal: if the device is really gone, the reader reports it.
                // A device that is not connected gets its color when it reconnects.
                if let Err(err) = result {
                    log::warn!("Failed to set the LEDs of {}: {}", device_id, err);
                }
            }
            _ = token.cancelled() => {}
        }
    });
}

/// The `#rrggbb` color of a color key
fn color_setting(settings: &SettingsValue) -> [u8; 3] {
    settings
        .get("color")
        .and_then(|color| color.as_str())
        .and_then(parse_color)
        .unwrap_or(DEFAULT_COLOR)
}

fn parse_color(color: &str) -> Option<[u8; 3]> {
    let hex = color.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let channel = |index: usize| u8::from_str_radix(&hex[index..index + 2], 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_come_from_the_settings() {
        assert_eq!(parse_color("#ff8000"), Some([255, 128, 0]));
        assert_eq!(parse_color(" #00FF7f "), Some([0, 255, 127]));
        assert_eq!(parse_color("ff8000"), None);
        assert_eq!(parse_color("#ff80"), None);
        assert_eq!(parse_color("#gg0000"), None);
        assert_eq!(parse_color("#ééé"), None);

        let settings = serde_json::json!({});
        assert_eq!(color_setting(&settings), DEFAULT_COLOR);
        let settings = serde_json::json!({ "color": "#102030" });
        assert_eq!(color_setting(&settings), [16, 32, 48]);
    }
}
