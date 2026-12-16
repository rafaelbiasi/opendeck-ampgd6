# Changelog

## [0.8.0] - 2026-12-15

### 🚀 Features

- *(gif)* Smoother animations: more frames per second for some of them, and no delay when they are played by a key press
- *(gif)* Choose whether a fast animation keeps its speed or moves evenly, with the new Fast animations setting
- *(device)* Change the time between images with `OPENDECK_AMPGD6_IMAGE_INTERVAL`, to find out how much a device can take

### ⚡ Performance

- *(device)* Show a new page up to 50 ms sooner

## [0.7.0] - 2026-12-14

### 🚀 Features

- *(gif)* Play an animation over and over, once, once each time its key is pressed, or while its key is held, with the new Play setting
- *(gif)* Play animated WebP and APNG files, and still images

## [0.6.0] - 2026-12-14

### 🚀 Features

- *(rgb)* Set the color of the LED strip of the D6, with the LED Color and LED Off actions. The D6 takes the colors after its LED button is pressed twice in a row

### 📚 Documentation

- *(rgb)* Explain how to let the D6 take colors from the computer

## [0.5.1] - 2026-12-14

### 🐛 Bug Fixes

- *(device)* Limit the images per second, so the keys keep working with a GIF and other animations on the same page. Animated keys take turns
- *(device)* Send brightness changes through the renderer, with a timeout
- *(device)* Store the device before registering it, so its first events aren't lost
- *(watcher)* Keep detecting devices after a hotplug failure
- *(watchdog)* Keep following the system log if `journalctl` stops. Linux only
- *(log)* Leave the image data out of the debug log

### ⚡ Performance

- *(gif)* Pause GIFs while the brightness is zero
- *(gif)* Decode a GIF once for all of its keys
- *(device)* Convert the black image only once

### 💼 Other

- *(build)* Run the builds as the current user, so root doesn't own `target/`

### ⚙️ Miscellaneous Tasks

- Run the tests and clippy on every pull request

## [0.5.0] - 2026-12-14

### 🚀 Features

- *(sleep)* Add a button that turns the screen off until a key is pressed (based on tboneishh/opendeck-ampgd6)
- *(pages)* Add next page, previous page and page counter buttons (based on tboneishh/opendeck-ampgd6)
- *(gif)* Add an animated GIF action, with an optional command on key release (based on Crisito87/opendeck-ampgd6)

## [0.4.0] - 2026-12-14

### 🚀 Features

- *(device)* Reset the USB device when its key input breaks, instead of requiring a replug. Linux only (based on tboneishh/opendeck-ampgd6)

## [0.3.0] - 2026-12-14

### 🚀 Features

- *(main)* Configurable log level through `OPENDECK_AMPGD6_LOG` (ported from ciscosweater/opendeck-ampgd6)
- *(build)* Add the `package-rpi` recipe for Linux ARM64 (ported from shugotekitten/opendeck-ampgd6)

### 🐛 Bug Fixes

- *(device)* Send the keepalive on the 0060 revision too (tested by ElvenBless in ciscosweater/opendeck-ampgd6#1)
- *(build)* Let the release builds run without a terminal

### 📚 Documentation

- Fix the Rev. 2 protocol version and remove the nonexistent `just prepare` step

## [0.2.6] - 2026-12-14

### 🐛 Bug Fixes

- *(device)* Commit the screen clear on the 0007 revision, which could keep old icons after switching to an empty profile (reported by tinyplayerss)
- *(device)* Redraw every key and restore the brightness when the system wakes up (based on 4ndv/opendeck-akp153)
- *(device)* Really pause between image uploads, so the firmware doesn't drop button presses while drawing (based on tboneishh/opendeck-ampgd6)
- *(renderer)* Wait for the whole page on a profile switch instead of blanking the screen first (based on tboneishh/opendeck-ampgd6 and 4ndv/opendeck-akp153#55)

## [0.2.5] - 2026-12-14

### 🐛 Bug Fixes

- *(main)* Keep tokio threads alive so HID reads are not aborted, which dropped the device at random on Windows
- *(main)* Stop render workers on shutdown, so the process no longer keeps the HID device open
- *(device)* Recover after host crashes and failed connections: retry initialization with backoff, rescan the HID bus every 10s and, on Windows, exit when OpenDeck dies (adapted from shugotekitten/opendeck-ampgd6#9 by ElvenBless)
- *(device)* Serialize HID writes so keepalive and brightness commands can't corrupt an image upload (ported from ciscosweater/opendeck-ampgd6)
- *(device)* Send a keepalive every 8s on the 0007 revision, so the first press after idling is not lost
- *(device)* Never drop render updates, and raise the stuck button timeout from 8s to 60s for intentional holds
- *(mappings)* Use 112x112 images on the 0060 revision

### 🎨 Styling

- *(renderer)* Reduce button corner radius to 1

## [0.2.4] - 2026-06-07

### 🐛 Bug Fixes

- *(mappings)* Fix a cut-off on the left side of the button image by reducing it from 105x105 to 100x100

## [0.2.3] - 2026-06-06

Merges the work from the ciscosweater and dieseld23 forks.

### 🚀 Features

- *(device)* Add support for the FIFINE Ampligame D6 Rev. 2 (3142:0060), including udev rules
- *(renderer)* Add rounded corners to button images
- *(ci)* Add a Raspberry Pi (aarch64 Linux) build workflow

### 🐛 Bug Fixes

- *(device)* Prevent duplicate device entries on reconnect
- *(device)* Remove runtime panics on device event paths
- *(inputs)* Recover from stuck buttons and ignore duplicate release events
- *(renderer)* Stabilize key rendering and profile switching
- *(main)* Handle Ctrl+C and connection errors on Windows

### 🚜 Refactor

- *(device)* Split the input and render pipelines

### 📚 Documentation

- Document known issues and the D6 Rev. 2 in the README

### ⚡ Performance

- *(renderer)* Cache converted images and skip redundant redraws and clears
- *(device)* Reduce lock contention in input dispatch and yield between image writes to improve button responsiveness

## [0.2.2] - 2026-04-19

### 🐛 Bug Fixes

- Fix ghost click on profile switch by forcing the event reader to protocol v3 and reading the actual key state byte instead of emitting a synthetic down+up pair (thanks @theGENreel, #3)
- Sync manifest.json version with Cargo.toml

## [0.2.1] - 2026-02-23

### 🚀 Features

- Add build to release

### 🐛 Bug Fixes

- correct cargo edition to 2024
- remove ref of template plugin name

## [0.2.0] - 2026-01-23

### 🚀 Features

- Adapt size of logo for Ampligame D6 - #1
- Change namespace from 99 to d6 to avoid duplication with the akp153 plugin

## [0.1.0] - 2025-11-28

### 🚀 Features

- First version, fork for akp153 Plugin with modification to work with Fifine Ampligame D6
