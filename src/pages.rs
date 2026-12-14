//! Page buttons: next page, previous page and a page counter.
//!
//! Based on the page switcher by tboneishh. Pages are the profiles named with just a
//! number, in order. Without any of them, every profile is a page, `Default` first.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use openaction::{OUTBOUND_EVENT_MANAGER, OutboundEventManager};
use tokio::process::Command;

use crate::{TRACKER, parent_watchdog::parent_exe};

pub const NEXT_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.nextpage";
pub const PREVIOUS_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.prevpage";
pub const COUNTER_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.pagecounter";

const SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Switches the page in the background, returns false if the action is not a page button
pub fn key_down(action: &str, context: String, device_id: String) -> bool {
    if ![NEXT_UUID, PREVIOUS_UUID, COUNTER_UUID].contains(&action) {
        return false;
    }

    let pages = list_pages(&device_id);
    let Some(target) = target_page(action, &context, &pages) else {
        return true;
    };
    let profile = pages[target].clone();

    // OpenDeck may need to process other messages first, so don't block the handler
    TRACKER.spawn(async move {
        log::info!("Switching {} to page {}", device_id, profile);

        if let Err(err) = switch_profile(&device_id, &profile).await {
            log::error!("Failed to switch to page {}: {}", profile, err);
            if let Some(outbound) = OUTBOUND_EVENT_MANAGER.lock().await.as_mut() {
                outbound.show_alert(context).await.ok();
            }
        }
    });
    true
}

/// Draws the page number on the counter
pub async fn show_counter(context: String, device_id: &str, outbound: &mut OutboundEventManager) {
    let pages = list_pages(device_id);
    let current = match current_page(&context, &pages) {
        Some(index) => (index + 1).to_string(),
        None => "-".to_string(),
    };

    if let Err(err) = outbound
        .set_image(context, Some(counter_image(&current, pages.len())), None)
        .await
    {
        log::warn!("Failed to update the page counter: {}", err);
    }
}

fn counter_image(current: &str, total: usize) -> String {
    const FONT: &str = "text-anchor='middle' font-family='Inter, Cantarell, Segoe UI, Helvetica Neue, Arial, sans-serif'";

    // A URL can't have a plain `#`, so it uses rgb() colors
    format!(
        "data:image/svg+xml,\
        <svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 144 144' width='144' height='144'>\
        <rect width='144' height='144' fill='rgb(28,28,30)'/>\
        <text x='72' y='84' {FONT} font-weight='700' font-size='62' fill='white'>{current}</text>\
        <text x='72' y='114' {FONT} font-weight='500' font-size='20' fill='rgb(142,142,147)'>of {total}</text>\
        </svg>"
    )
}

fn target_page(action: &str, context: &str, pages: &[String]) -> Option<usize> {
    let last = pages.len().checked_sub(1)?;

    match (action, current_page(context, pages)) {
        (COUNTER_UUID, Some(0)) => None,
        (COUNTER_UUID, _) => Some(0),
        (PREVIOUS_UUID, Some(0) | None) => Some(last),
        (PREVIOUS_UUID, Some(current)) => Some(current - 1),
        (_, Some(current)) if current < last => Some(current + 1),
        _ => Some(0),
    }
    .filter(|target| Some(*target) != current_page(context, pages))
}

/// Contexts are `device.profile.controller.position.index`
fn current_page(context: &str, pages: &[String]) -> Option<usize> {
    let profile = context.split('.').nth(1)?;
    pages.iter().position(|page| page == profile)
}

fn list_pages(device_id: &str) -> Vec<String> {
    let Some(config_dir) = config_dir() else {
        log::warn!("The OpenDeck config directory was not found");
        return Vec::new();
    };
    order_pages(list_profiles(&config_dir.join("profiles").join(device_id)))
}

/// The plugin runs from `<config>/plugins/<plugin ID>/`
fn config_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().nth(3).map(Path::to_path_buf)
}

/// Profiles are `<name>.json` files, or `<folder>/<name>.json`
fn list_profiles(dir: &Path) -> Vec<String> {
    let names = |dir: &Path| -> Vec<(String, PathBuf)> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )
            })
            .collect()
    };

    let mut profiles = Vec::new();
    for (name, path) in names(dir) {
        if path.is_dir() {
            profiles.extend(names(&path).iter().filter_map(|(file, _)| {
                Some(format!("{name}/{}", file.strip_suffix(".json")?))
            }));
        } else if let Some(profile) = name.strip_suffix(".json") {
            profiles.push(profile.to_string());
        }
    }
    profiles
}

fn order_pages(mut profiles: Vec<String>) -> Vec<String> {
    let is_number = |name: &String| name.bytes().all(|byte| byte.is_ascii_digit());
    if profiles.iter().any(is_number) {
        profiles.retain(is_number);
    }

    profiles.sort_by_cached_key(|name| (name != "Default", natural_key(name), name.clone()));
    profiles
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum NamePart {
    Number(u128),
    Text(String),
}

/// Sort key that places `p2` before `p10`
fn natural_key(name: &str) -> Vec<NamePart> {
    let mut parts = Vec::new();
    let mut rest = name;

    while let Some(first) = rest.chars().next() {
        let is_digit = first.is_ascii_digit();
        let end = rest
            .find(|c: char| c.is_ascii_digit() != is_digit)
            .unwrap_or(rest.len());
        let (part, tail) = rest.split_at(end);

        parts.push(match part.parse() {
            Ok(number) if is_digit => NamePart::Number(number),
            _ => NamePart::Text(part.to_lowercase()),
        });
        rest = tail;
    }
    parts
}

/// OpenDeck doesn't take profile switches from plugins, only from its own command line,
/// which hands the message over to the running instance.
async fn switch_profile(device_id: &str, profile: &str) -> Result<(), String> {
    let message = serde_json::json!({
        "event": "switchProfile",
        "device": device_id,
        "profile": profile,
    })
    .to_string();

    // Same thing without starting a process of OpenDeck, which takes a while
    #[cfg(target_os = "linux")]
    match run(&mut dbus_command(&message)).await {
        Ok(()) => return Ok(()),
        Err(err) => log::debug!("D-Bus call failed, using the command line: {}", err),
    }

    let opendeck = parent_exe().ok_or("the OpenDeck executable was not found")?;
    run(Command::new(opendeck).args(["--process-message", &message])).await
}

async fn run(command: &mut Command) -> Result<(), String> {
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();

    match tokio::time::timeout(SWITCH_TIMEOUT, status).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(status.to_string()),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_elapsed) => Err("timed out".to_string()),
    }
}

#[cfg(target_os = "linux")]
fn dbus_command(message: &str) -> Command {
    let message = message.replace('\\', "\\\\").replace('\'', "\\'");

    let mut command = Command::new("gdbus");
    command.args([
        "call",
        "--session",
        "--dest=me.amankhanna.opendeck.SingleInstance",
        "--object-path=/me/amankhanna/opendeck/SingleInstance",
        "--method=org.SingleInstance.DBus.ExecuteCallback",
        &format!("['opendeck', '--process-message', '{message}']"),
        "'/'",
    ]);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn numbered_profiles_are_the_pages() {
        assert_eq!(
            order_pages(names(&["test", "2", "Default", "10", "1", "p2"])),
            names(&["1", "2", "10"])
        );
    }

    #[test]
    fn every_profile_is_a_page_without_numbered_ones() {
        assert_eq!(
            order_pages(names(&["p10", "games/b", "p2", "Default", "Abc"])),
            names(&["Default", "Abc", "games/b", "p2", "p10"])
        );
    }

    #[test]
    fn pages_wrap_around() {
        let pages = names(&["1", "2", "3"]);
        let target = |action, profile: &str| {
            target_page(action, &format!("d6-1.{profile}.Keypad.4.0"), &pages)
        };

        assert_eq!(target(NEXT_UUID, "1"), Some(1));
        assert_eq!(target(NEXT_UUID, "3"), Some(0));
        assert_eq!(target(PREVIOUS_UUID, "2"), Some(0));
        assert_eq!(target(PREVIOUS_UUID, "1"), Some(2));
        assert_eq!(target(COUNTER_UUID, "3"), Some(0));
        assert_eq!(target(COUNTER_UUID, "1"), None);
        // From a profile that is not a page
        assert_eq!(target(NEXT_UUID, "Default"), Some(0));
        assert_eq!(target(PREVIOUS_UUID, "Default"), Some(2));
    }

    #[test]
    fn there_is_nowhere_to_go_without_other_pages() {
        let context = "d6-1.1.Keypad.4.0";
        for action in [NEXT_UUID, PREVIOUS_UUID, COUNTER_UUID] {
            assert_eq!(target_page(action, context, &[]), None);
            assert_eq!(target_page(action, context, &names(&["1"])), None);
        }
    }

    #[test]
    fn profiles_are_read_from_files_and_folders() {
        let dir = std::env::temp_dir().join(format!("ampgd6-pages-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("games")).unwrap();
        for file in ["1.json", "1.json.bak", "notes.txt", "games/2.json"] {
            std::fs::write(dir.join(file), "").unwrap();
        }

        let mut profiles = list_profiles(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        profiles.sort();

        assert_eq!(profiles, names(&["1", "games/2"]));
        assert!(list_profiles(&dir).is_empty());
    }
}
