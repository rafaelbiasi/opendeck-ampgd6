//! Sleep button: turns the screen off until a key is pressed.
//!
//! Based on the sleep button by tboneishh. The press that wakes the device up still does
//! its thing, unless it is the sleep button itself. While the device sleeps the renderer
//! only keeps track of the images, and draws all of them on wake up.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
};

pub const ACTION_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.sleep";

#[derive(Default)]
struct SleepState {
    asleep: bool,
    /// The key that woke the device up, if its press may still reach the sleep button
    woken_by: Option<u8>,
}

impl SleepState {
    /// Handles a press of the sleep button, returns true if the device should sleep
    fn sleep_pressed(&mut self, key: u8) -> bool {
        if self.woken_by.take() == Some(key) {
            return false;
        }
        self.asleep = true;
        true
    }

    /// Handles a press of any key, returns true if it wakes the device up
    fn key_pressed(&mut self, key: u8) -> bool {
        self.woken_by = self.asleep.then_some(key);
        std::mem::take(&mut self.asleep)
    }
}

static STATES: LazyLock<Mutex<HashMap<String, SleepState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn states() -> MutexGuard<'static, HashMap<String, SleepState>> {
    STATES.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn is_asleep(device_id: &str) -> bool {
    states().get(device_id).is_some_and(|state| state.asleep)
}

pub fn sleep_pressed(device_id: &str, key: u8) -> bool {
    states()
        .entry(device_id.to_string())
        .or_default()
        .sleep_pressed(key)
}

pub fn key_pressed(device_id: &str, key: u8) -> bool {
    states()
        .get_mut(device_id)
        .is_some_and(|state| state.key_pressed(key))
}

/// A device that has just connected is awake
pub fn forget(device_id: &str) {
    states().remove(device_id);
}

#[cfg(test)]
mod tests {
    use super::SleepState;

    #[test]
    fn any_key_wakes_the_device() {
        let mut state = SleepState::default();
        assert!(!state.key_pressed(3));
        assert!(state.sleep_pressed(3));
        assert!(state.asleep);

        assert!(state.key_pressed(7));
        assert!(!state.asleep);
        assert!(!state.key_pressed(7));
    }

    #[test]
    fn waking_with_the_sleep_button_does_not_sleep_again() {
        let mut state = SleepState::default();
        state.sleep_pressed(3);

        assert!(state.key_pressed(3));
        assert!(!state.sleep_pressed(3));
        assert!(!state.asleep);

        // The next press is a regular one
        assert!(!state.key_pressed(3));
        assert!(state.sleep_pressed(3));
    }
}
