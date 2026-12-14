# Changelog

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
