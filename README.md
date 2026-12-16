![Plugin Icon](assets/icon.png)

# OpenDeck FIFINE Ampligame D6 Plugin

An unofficial plugin for FIFINE Ampligame D6 device

## OpenDeck version

Requires OpenDeck 2.5.0 or newer

## Supported devices

- FIFINE Ampligame D6 (3142:0007)
- FIFINE Ampligame D6 Rev. 2 (3142:0060)

## Known issues

- The D6 currently behaves like a protocol v1 device for identity purposes, so using two identical D6 units at the same time is not supported.
- If you used a pre-`0.2.0` build of this plugin, OpenDeck may not reuse old page bindings automatically because the device namespace changed from `99` to `d6`.

## Platform support

- Linux: Guaranteed, if stuff breaks - I'll probably catch it before public release
- Mac: Best effort, no tests before release, things may break, but I probably have means to fix them
- Windows: Zero effort, no tests before release, if stuff breaks - too bad, it's up to you to contribute fixes

## Installation

1. Download an archive from [releases](https://github.com/rafaelbiasi/opendeck-ampgd6/releases)
2. In OpenDeck: Plugins -> Install from file
3. Linux: Download [udev rules](./40-opendeck-ampgd6.rules) and install them by copying into `/etc/udev/rules.d/` and running `sudo udevadm control --reload-rules`
4. Unplug and plug again the device, restart OpenDeck

## Actions

The plugin adds these actions to the "Hardware" category:

- **Previous Page** / **Next Page**: switch between pages, wrapping around at the ends
- **Page Counter**: shows the current page, press it to go to the first one
- **Sleep**: turns the screen off. Any key turns it back on and still does its thing, except for the sleep button itself
- **Animated GIF**: plays a GIF, WebP or PNG animation from your computer on the key, and can run a command when the key is released

- **LED Color**: sets the color of the LED strip. Pick it in the key settings, where a new color shows up right away
- **LED Off**: turns the LED strip off

The LED actions need the D6 in the right lighting mode, see [LED strip](#led-strip).

### Pages

Pages are the profiles named with just a number: `1`, `2`, `3` and so on. Other profiles stay out of the way. Without any numbered profile, every profile is a page, starting with `Default`. Place the buttons on each page, preferably on the same keys.

Page switching needs OpenDeck 2.6.0 or newer. On Linux it is faster with `gdbus` installed (part of GLib).

### Animated GIFs

- GIF, WebP and APNG animations are played, and so are still images. A file is recognized by its content, whatever its extension
- **Play** sets when it plays: over and over, once when the key shows up (then the last frame stays), once each time the key is pressed, or while the key is held. The last two show the first frame in between
- Files up to 25 MB, 2048x2048 and 500 frames. A key shows about 8 frames per second at most, faster animations skip some of them
- **Fast animations** sets how they skip them: keeping the speed of the animation, or moving evenly, which can make it up to 25% slower. Try the second one if an animation stutters
- The firmware stops reporting key presses when it gets too many images. Every animated key counts, from this plugin or any other, so all of them take turns, at about 8 images per second in total: the more animations on a page, the slower each one gets
- The key always shows the animation: no title, and no effect when pressed besides what **Play** asks for
- GIFs pause while the brightness is zero, like when OpenDeck puts an idle device to sleep
- The command runs in the system shell with your user's permissions. Check it before using a profile made by someone else

### LED strip

The D6 only takes colors from the computer in one of its lighting modes. Press the LED button of the D6 twice in a row to get there, then use **LED Color** or **LED Off**. In the other modes the D6 ignores them, and so it does with the official software.

- The color is kept until OpenDeck closes, and set again when the device reconnects. Until a key sets it, the D6 shows the lighting of its firmware
- The plugin can't pick the effects of the D6 itself: the official software has no command for them either
- Tested with the original D6 (3142:0007). The Rev. 2 may need another command

## Troubleshooting

Set `OPENDECK_AMPGD6_LOG=debug` (or `trace`) in the environment OpenDeck runs in to get verbose plugin logs, including every raw button report.

### Trying a faster image rate

`OPENDECK_AMPGD6_IMAGE_INTERVAL` sets the time between images in milliseconds, from 60 to 400. The default is 120, about 8 images per second. Shorter ones make animations smoother, above all with several of them on a page, but **keys can stop working until a replug**: around 17 images per second is known to break them. With the debug log, the plugin also writes how long each upload takes.

### Keys stop working until a replug (Linux)

Pressing keys while the screen is being drawn can break the key input of the D6. The plugin notices it in the kernel log and resets the USB device by itself. This needs:

- `journalctl`, with permission to read the kernel log. If the plugin log says that it is not readable, run `sudo usermod -aG systemd-journal $USER` and log in again
- The [udev rules](./40-opendeck-ampgd6.rules)

## Device specifications

- Layout: 3 rows × 5 columns (15 buttons)
- Protocol version: 1
- Protocol version: 2 (D6 Rev. 2)

## Building

### Prerequisites

You'll need:

- A Linux OS of some sort
- Docker (release builds run in a pinned `cargo-zigbuild` image)
- Rust 1.87 and up, only for local development (`cargo test`, `cargo clippy`)
- [just](https://just.systems)

### Building a release package

```sh
$ just package
```

### Building for Linux ARM64 (Raspberry Pi)

```sh
$ just package-rpi
```

This creates a separate archive, `build-rpi/opendeck-ampgd6-rpi.plugin.zip`.

## Acknowledgments

This plugin is heavily based on work by contributors of [elgato-streamdeck](https://github.com/streamduck-org/elgato-streamdeck) crate

The sleep and page buttons are based on [tboneishh/opendeck-ampgd6](https://github.com/tboneishh/opendeck-ampgd6), and the animated GIF on [Crisito87/opendeck-ampgd6](https://github.com/Crisito87/opendeck-ampgd6)
