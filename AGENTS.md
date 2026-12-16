# AGENTS.md

OpenDeck plugin, in Rust, for the FIFINE Ampligame D6: a 15-key (3x5) USB HID deck. It registers the device with OpenDeck, forwards its key presses, draws its keys, and adds a few actions (pages, sleep, animated GIF, LED strip). User-facing behavior is described in `README.md`.

## Commands

CI runs these on every pull request:

```sh
cargo test --locked
cargo clippy --locked --all-targets
```

- One test: `cargo test <name>`. Tests live in a `tests` module inside each source file and need no device.
- `just package` builds the Linux, macOS and Windows binaries in Docker and zips the plugin into `build/`. `just package-rpi` does the same for Linux ARM64, into `build-rpi/`.
- CI does not check formatting, and the existing code is not fully `rustfmt`-clean. Don't reformat code you aren't changing.
- `just release`, `bump` and `tag` are interactive, and commit and tag. Only run them when asked.

## Code map

| File | Role |
| --- | --- |
| `src/main.rs` | Event handlers of OpenDeck, the `DEVICES`, `TOKENS` and `TRACKER` globals, shutdown |
| `src/watcher.rs` | Finds devices (hotplug plus a periodic rescan) and starts their tasks |
| `src/device.rs` | Device lifecycle, input loop, HID writes, and the renderer |
| `src/inputs.rs` | Decodes button reports, maps device keys to OpenDeck positions |
| `src/mappings.rs` | Per-revision facts: USB IDs, protocol version, image size, packet size |
| `src/animated_gif.rs`, `pages.rs`, `sleep.rs`, `rgb.rs` | The actions |
| `src/input_watchdog.rs` | Linux only: resets the USB device when its key input breaks |
| `src/parent_watchdog.rs` | Exits when OpenDeck dies |
| `propertyInspector/` | Settings pages of the actions |

Images go through one render worker per device: OpenDeck and the animations queue a `RenderCommand`, the worker merges them into a `RenderBatch`, skips keys that already show the image, uploads the rest and commits.

## Rules that are easy to break

- **Never wait for the device or for `OUTBOUND_EVENT_MANAGER` in an event handler.** openaction holds that lock while a handler runs, so taking it again deadlocks the plugin. Use the `outbound` argument, queue a render command, or spawn on `TRACKER`. Report device errors with `report_error`, not `handle_error`.
- **Every write to a registered device holds its `device_io_lock`.** mirajazz only locks per report, so another command could land in the middle of an image upload and corrupt it. Wrap writes in `with_write_timeout`.
- **Don't raise the image rate without testing on a real D6.** The firmware stops reporting key presses when it gets too many images: about 17 per second broke it, 7 were fine. `DEFAULT_IMAGE_INTERVAL` (also the pace of the animations), `MIN_REST`, `MAX_REST` and `LARGE_BATCH_WRITE_DELAY` exist for this, and a regression shows up as dead keys, not as a failed test. To try another rate, set `OPENDECK_AMPGD6_IMAGE_INTERVAL` (milliseconds) instead of changing the default.
- **Draw through the renderer**, so frames share that budget and the sleep and brightness states are respected.
- **Background tasks must end on shutdown.** `TRACKER.wait()` waits for them, so give long-running ones a `CancellationToken` that `shutdown` cancels.
- **Keep the data URLs of images out of the logs.**

## Device facts

- The original D6 (`3142:0007`) uses protocol v1, 100x100 images and 512-byte packets. Rev. 2 (`3142:0060`) uses v2, 112x112 and 1024-byte packets. Check both when changing device code.
- Input is always read as protocol 3, whatever the write protocol.
- v1 devices share a serial number, so they get a fixed synthetic ID. Changing the ID or the `d6` namespace makes users lose their profiles.
- The namespace is in both `manifest.json` and `src/mappings.rs`. Action UUIDs are in both `manifest.json` and the module of the action. Keep them in sync.

## Platforms

Linux is the main target; macOS and Windows must still compile. Put platform code behind `cfg`, with a fallback for the others, as in `input_watchdog.rs`. A local `cargo test` only compiles the host platform.

## Keep the docs current

Before every commit, or while coding, check `AGENTS.md` and `README.md` against the change and update whatever it made wrong or incomplete, in the same commit:

- `README.md`: what users see, such as actions, settings, limits, requirements, supported devices, troubleshooting and build steps.
- `AGENTS.md`: what contributors need, such as commands, the code map, rules, device facts and conventions.

If neither is affected, leave them alone: don't make an edit just to have one.

## Conventions

- Code, comments, docs and commit messages are in plain English. Comments explain why, above all for firmware quirks.
- Commits follow Conventional Commits with a scope, such as `fix(device): ...`. git-cliff builds `CHANGELOG.md` from them, so write subjects for users and don't add entries by hand in a feature change.
- The version is in `Cargo.toml`, `Cargo.lock` and `manifest.json`. It only changes in a release.
- Work on a branch and open a pull request to `main`.
- `target/`, `build/` and `build-rpi/` are generated. Don't edit them.
