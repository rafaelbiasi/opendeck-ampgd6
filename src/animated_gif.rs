//! Animated GIF action, which also plays animated WebP and PNG files.
//!
//! Based on the action by Crisito87. Frames go through the renderer, which merges them
//! with the updates of the other keys and drops the ones the device has no time for.
//! An animation can loop, play once, or play when its key is pressed.

use std::{
    collections::HashMap,
    error::Error,
    fs::File,
    io::BufReader,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime},
};

use image::{
    AnimationDecoder, DynamicImage, Frames, ImageDecoder, ImageFormat, ImageReader,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
};
use lru::LruCache;
use openaction::{OUTBOUND_EVENT_MANAGER, SettingsValue};
use tokio::{
    process::Command,
    sync::{Mutex, OnceCell, watch},
    task::spawn_blocking,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    TRACKER,
    device::{IMAGE_INTERVAL, KeyImage, device_kind, encode_key_image, show_key_image},
    mappings::Kind,
};

pub const ACTION_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.animatedgif";

const MAX_FILE_SIZE: u64 = 25 * 1024 * 1024;
const MAX_DIMENSION: u32 = 2048;
const MAX_SOURCE_FRAMES: usize = 5000;
const MAX_FRAMES: usize = 500;
/// A static image is only sent again if something else was drawn over it
const STILL_FRAME_DELAY: Duration = Duration::from_secs(1);
const CACHED_GIFS: usize = 8;
/// OpenDeck can announce the keys just before the device is ready
const DEVICE_WAIT_ATTEMPTS: usize = 25;
const DEVICE_WAIT_INTERVAL: Duration = Duration::from_millis(200);

type GifError = Box<dyn Error + Send + Sync>;

struct Animation {
    device_id: String,
    position: u8,
    token: CancellationToken,
    /// Already drawing, so the static icon must stay out of the way
    playing: bool,
    input: watch::Sender<Input>,
}

/// The state of the key, for the animations that play when it is pressed
#[derive(Clone, Copy, Debug, Default)]
struct Input {
    pressed: bool,
    presses: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Playback {
    /// Over and over
    Loop,
    /// Once when the key shows up, then the last frame stays
    Once,
    /// Shows the first frame, and plays once each time the key is pressed
    Press,
    /// Shows the first frame, and plays over and over while the key is held
    Hold,
}

impl Playback {
    fn from_settings(settings: &SettingsValue) -> Self {
        match setting(settings, "play") {
            Some("once") => Self::Once,
            Some("press") => Self::Press,
            Some("hold") => Self::Hold,
            _ => Self::Loop,
        }
    }
}

/// How to play an animation with more frames per second than the device can take
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Pace {
    /// Keeps its speed, and skips the frames there is no time for
    Exact,
    /// Skips the same number of frames each time, which can make it up to 25% slower
    Even,
}

impl Pace {
    fn from_settings(settings: &SettingsValue) -> Self {
        match setting(settings, "pace") {
            Some("even") => Self::Even,
            _ => Self::Exact,
        }
    }
}

/// Picks the frames to play, at least `interval` apart
struct FramePicker {
    pace: Pace,
    interval: Duration,
    /// When each picked frame shows up
    starts: Vec<Duration>,
    /// Where the source frames end so far
    end: Duration,
    /// The source time since the last picked frame, for `Pace::Even`
    covered: Duration,
}

impl FramePicker {
    fn new(pace: Pace, interval: Duration) -> Self {
        Self {
            pace,
            interval,
            starts: Vec::new(),
            end: Duration::ZERO,
            covered: Duration::ZERO,
        }
    }

    /// Takes the next source frame, returns whether to play it
    fn pick(&mut self, delay: Duration) -> bool {
        let start = self.end;
        let earliest = self.starts.last().map(|last| *last + self.interval);

        match self.pace {
            Pace::Exact => {
                self.end += delay;
                // It may show up late, as long as the next one hasn't taken its place
                let shown_at = earliest.map_or(start, |earliest| earliest.max(start));
                if shown_at >= self.end {
                    return false;
                }
                self.starts.push(shown_at);
            }
            Pace::Even => {
                // Frames that fill 80% of the interval are stretched to fill it
                if earliest.is_some() && self.covered < self.interval * 4 / 5 {
                    self.covered += delay;
                    self.end += delay;
                    return false;
                }
                let start = earliest.map_or(start, |earliest| earliest.max(start));
                self.starts.push(start);
                self.covered = delay;
                self.end = start + delay;
            }
        }
        true
    }

    /// How long each picked frame stays
    fn delays(&self) -> Vec<Duration> {
        let ends = self.starts.iter().skip(1).copied().chain([self.end]);
        self.starts
            .iter()
            .zip(ends)
            .map(|(start, end)| end.saturating_sub(*start).max(self.interval))
            .collect()
    }
}

/// How a run of frames ended
#[derive(Debug, PartialEq, Eq)]
enum Played {
    Completed,
    Interrupted,
    /// The animation was removed or its device is gone
    Stopped,
}

struct Frame {
    image: KeyImage,
    delay: Duration,
}

#[derive(PartialEq, Eq, Hash)]
struct GifKey {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    revision: &'static str,
    pace: Pace,
}

/// Animations by action context. Frames are only sent with this locked, so none can show
/// up after its animation was stopped.
static ANIMATIONS: LazyLock<Mutex<HashMap<String, Animation>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Frames of a GIF, once it is decoded
type GifCell = Arc<OnceCell<Arc<Vec<Frame>>>>;

/// Converted GIFs, so going back to a page doesn't decode them again. Keys that show the
/// same GIF wait for a single decoding.
static GIFS: LazyLock<Mutex<LruCache<GifKey, GifCell>>> = LazyLock::new(|| {
    Mutex::new(LruCache::new(
        NonZeroUsize::new(CACHED_GIFS).expect("cache limit must be non-zero"),
    ))
});

/// Starts the animation of a key, replacing the current one
pub async fn start(
    context: String,
    device_id: String,
    position: u8,
    settings: &SettingsValue,
) {
    let was_playing = stop(&context).await;

    let Some(path) = setting(settings, "path").map(parse_path) else {
        if was_playing {
            restore_icon(device_id);
        }
        return;
    };

    let playback = Playback::from_settings(settings);
    let pace = Pace::from_settings(settings);
    let token = CancellationToken::new();
    let (input, input_rx) = watch::channel(Input::default());
    ANIMATIONS.lock().await.insert(
        context.clone(),
        Animation {
            position,
            device_id: device_id.clone(),
            token: token.clone(),
            playing: false,
            input,
        },
    );

    TRACKER.spawn(async move {
        let result = tokio::select! {
            result = play(&context, &device_id, &path, playback, pace, input_rx, &token) => result,
            _ = token.cancelled() => return,
        };

        if let Err(err) = result {
            log::error!("Failed to play {}: {}", path.display(), err);
            if was_playing {
                restore_icon(device_id);
            }
            if let Some(outbound) = OUTBOUND_EVENT_MANAGER.lock().await.as_mut() {
                outbound.show_alert(context).await.ok();
            }
        }
    });
}

/// Stops an animation, returns true if it was being drawn
pub async fn stop(context: &str) -> bool {
    match ANIMATIONS.lock().await.remove(context) {
        Some(animation) => {
            animation.token.cancel();
            animation.playing
        }
        None => false,
    }
}

pub async fn stop_all() {
    for (_, animation) in ANIMATIONS.lock().await.drain() {
        animation.token.cancel();
    }
}

/// Handles a press of an animated key
pub async fn key_down(context: &str) {
    if let Some(animation) = ANIMATIONS.lock().await.get(context) {
        animation.input.send_modify(|input| {
            input.pressed = true;
            input.presses += 1;
        });
    }
}

/// Handles a release of an animated key
pub async fn key_up(context: &str) {
    if let Some(animation) = ANIMATIONS.lock().await.get(context) {
        animation.input.send_modify(|input| input.pressed = false);
    }
}

/// Whether a key is showing an animation instead of its icon
pub async fn is_playing(device_id: &str, position: u8) -> bool {
    ANIMATIONS.lock().await.values().any(|animation| {
        animation.playing && animation.position == position && animation.device_id == device_id
    })
}

/// Asks OpenDeck for the icon that was held back during the animation
fn restore_icon(device_id: String) {
    TRACKER.spawn(async move {
        if let Some(outbound) = OUTBOUND_EVENT_MANAGER.lock().await.as_mut() {
            outbound.rerender_images(device_id).await.ok();
        }
    });
}

async fn play(
    context: &str,
    device_id: &str,
    path: &Path,
    playback: Playback,
    pace: Pace,
    input: watch::Receiver<Input>,
    token: &CancellationToken,
) -> Result<(), GifError> {
    let kind = wait_for_device(device_id).await?;
    let frames = load(path, kind, pace, token).await?;
    log::info!(
        "Playing {} ({} frames, {:?})",
        path.display(),
        frames.len(),
        playback
    );

    let screen = KeyScreen {
        context,
        device_id,
        token,
    };
    Player { screen, input }.run(&frames, playback).await;
    Ok(())
}

/// Where the frames go
trait Screen {
    /// Returns false if the animation is stopped
    async fn show(&self, frame: &Frame) -> bool;
}

/// The key of an animation
struct KeyScreen<'a> {
    context: &'a str,
    device_id: &'a str,
    token: &'a CancellationToken,
}

impl Screen for KeyScreen<'_> {
    async fn show(&self, frame: &Frame) -> bool {
        let mut animations = ANIMATIONS.lock().await;
        let Some(animation) = animations.get_mut(self.context) else {
            return false;
        };
        if self.token.is_cancelled() {
            return false;
        }
        if !show_key_image(self.device_id, animation.position, frame.image.clone()).await {
            // Disconnected. OpenDeck announces the key again when the device is back.
            animations.remove(self.context);
            return false;
        }
        animation.playing = true;
        true
    }
}

/// Shows the frames of one animation
struct Player<S> {
    screen: S,
    input: watch::Receiver<Input>,
}

impl<S: Screen> Player<S> {
    /// Plays until the animation is removed or its device is gone
    async fn run(&mut self, frames: &[Frame], playback: Playback) {
        let (Some(first), Some(last)) = (frames.first(), frames.last()) else {
            return;
        };
        let never = |_: &Input| false;
        // The key already shows the first frame when it is pressed. Going straight to the
        // next one makes the press visible right away.
        let after_first = &frames[1..];

        match playback {
            Playback::Loop => while self.play_through(frames, never).await != Played::Stopped {},
            Playback::Once => {
                if self.play_through(frames, never).await == Played::Completed {
                    self.hold(last, never).await;
                }
            }
            Playback::Press => loop {
                let seen = self.input.borrow_and_update().presses;
                if !self.hold(first, |input| input.presses != seen).await
                    || self.play_through(after_first, never).await == Played::Stopped
                {
                    return;
                }
            },
            Playback::Hold => loop {
                if !self.hold(first, |input| input.pressed).await {
                    return;
                }
                let mut next_frames = after_first;
                loop {
                    match self.play_through(next_frames, |input| !input.pressed).await {
                        Played::Stopped => return,
                        Played::Interrupted => break,
                        Played::Completed if !self.input.borrow().pressed => break,
                        Played::Completed => next_frames = frames,
                    }
                }
            },
        }
    }

    /// Plays every frame once, unless `interrupt` says to stop
    async fn play_through(
        &mut self,
        frames: &[Frame],
        interrupt: impl Fn(&Input) -> bool,
    ) -> Played {
        // Adding up the delays keeps the pace, however long it takes to show a frame
        let mut next_at = Instant::now();
        for frame in frames {
            if !self.screen.show(frame).await {
                return Played::Stopped;
            }
            next_at += frame.delay;
            if self.wait_until(next_at, &interrupt).await {
                return Played::Interrupted;
            }
        }
        Played::Completed
    }

    /// Keeps a frame on the key until `until` says to go on. Returns false if the
    /// animation is stopped.
    async fn hold(&mut self, frame: &Frame, until: impl Fn(&Input) -> bool) -> bool {
        loop {
            if !self.screen.show(frame).await {
                return false;
            }
            // The renderer skips an image the key already shows, but this draws it again
            // after something else was drawn over it
            if self
                .wait_until(Instant::now() + STILL_FRAME_DELAY, &until)
                .await
            {
                return true;
            }
        }
    }

    /// Waits for a deadline, returns true as soon as `interrupt` says to stop waiting
    async fn wait_until(&mut self, deadline: Instant, interrupt: &impl Fn(&Input) -> bool) -> bool {
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return false,
                changed = self.input.changed() => {
                    if changed.is_err() {
                        // The animation was removed, which the next frame finds out
                        tokio::time::sleep_until(deadline).await;
                        return false;
                    }
                    if interrupt(&self.input.borrow_and_update()) {
                        return true;
                    }
                }
            }
        }
    }
}

async fn wait_for_device(device_id: &str) -> Result<Kind, GifError> {
    for _ in 0..DEVICE_WAIT_ATTEMPTS {
        if let Some(kind) = device_kind(device_id).await {
            return Ok(kind);
        }
        tokio::time::sleep(DEVICE_WAIT_INTERVAL).await;
    }
    Err("the device is not a connected D6".into())
}

async fn load(
    path: &Path,
    kind: Kind,
    pace: Pace,
    token: &CancellationToken,
) -> Result<Arc<Vec<Frame>>, GifError> {
    let metadata = tokio::fs::metadata(path).await?;
    if !metadata.is_file() {
        return Err("not a file".into());
    }
    if metadata.len() > MAX_FILE_SIZE {
        return Err("the file is larger than 25 MB".into());
    }

    let key = GifKey {
        path: path.to_path_buf(),
        modified: metadata.modified().ok(),
        size: metadata.len(),
        revision: kind.id_suffix(),
        pace,
    };
    let cell = GIFS
        .lock()
        .await
        .get_or_insert(key, GifCell::default)
        .clone();

    // If this key is gone before the end, the next one that waits decodes it again
    let frames = cell
        .get_or_try_init(|| async {
            let path = path.to_path_buf();
            let token = token.clone();
            let frames = spawn_blocking(move || decode(&path, &kind, pace, &token)).await??;
            Ok::<_, GifError>(Arc::new(frames))
        })
        .await?;
    Ok(frames.clone())
}

/// Opens the frames of a GIF, WebP or PNG, animated or not, or of another still image
fn open_frames(path: &Path) -> Result<Frames<'static>, GifError> {
    let format = ImageReader::open(path)?.with_guessed_format()?.format();
    let file = || -> Result<_, GifError> { Ok(BufReader::new(File::open(path)?)) };

    Ok(match format {
        Some(ImageFormat::Gif) => {
            let decoder = GifDecoder::new(file()?)?;
            check_dimensions(decoder.dimensions())?;
            decoder.into_frames()
        }
        Some(ImageFormat::WebP) => {
            let decoder = WebPDecoder::new(file()?)?;
            check_dimensions(decoder.dimensions())?;
            if decoder.has_animation() {
                decoder.into_frames()
            } else {
                still(DynamicImage::from_decoder(decoder)?)
            }
        }
        Some(ImageFormat::Png) => {
            let decoder = PngDecoder::new(file()?)?;
            check_dimensions(decoder.dimensions())?;
            if decoder.is_apng()? {
                decoder.apng()?.into_frames()
            } else {
                still(DynamicImage::from_decoder(decoder)?)
            }
        }
        _ => {
            let reader =
                || -> Result<_, GifError> { Ok(ImageReader::new(file()?).with_guessed_format()?) };
            check_dimensions(reader()?.into_dimensions()?)?;
            still(reader()?.decode()?)
        }
    })
}

fn still(image: DynamicImage) -> Frames<'static> {
    let frame = image::Frame::new(image.into_rgba8());
    Frames::new(Box::new(std::iter::once(Ok(frame))))
}

fn check_dimensions((width, height): (u32, u32)) -> Result<(), GifError> {
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(format!("the image is larger than {MAX_DIMENSION}x{MAX_DIMENSION}").into());
    }
    Ok(())
}

/// Decodes and converts an animation one frame at a time, as a decoded frame can take
/// megabytes
fn decode(
    path: &Path,
    kind: &Kind,
    pace: Pace,
    token: &CancellationToken,
) -> Result<Vec<Frame>, GifError> {
    let mut images: Vec<KeyImage> = Vec::new();
    let mut picker = FramePicker::new(pace, *IMAGE_INTERVAL);
    for (index, frame) in open_frames(path)?.enumerate() {
        if token.is_cancelled() {
            return Err("cancelled".into());
        }
        if index >= MAX_SOURCE_FRAMES || images.len() > MAX_FRAMES {
            return Err("the animation is too long".into());
        }
        let frame = frame?;
        if !picker.pick(frame_delay(frame.delay().numer_denom_ms())) {
            continue;
        }

        let mut buffer = frame.into_buffer();
        for pixel in buffer.pixels_mut() {
            if pixel.0[3] == 0 {
                pixel.0 = [0, 0, 0, 255];
            }
        }
        images.push(encode_key_image(kind, DynamicImage::ImageRgba8(buffer))?);
    }

    let mut frames: Vec<Frame> = images
        .into_iter()
        .zip(picker.delays())
        .map(|(image, delay)| Frame { image, delay })
        .collect();
    match frames.as_mut_slice() {
        [] => return Err("the image has no frames".into()),
        [still] => still.delay = still.delay.max(STILL_FRAME_DELAY),
        _ => {}
    }
    Ok(frames)
}

/// Like browsers do, plays frames with (almost) no delay at 10 FPS
fn frame_delay((numerator, denominator): (u32, u32)) -> Duration {
    match numerator / denominator.max(1) {
        0..20 => Duration::from_millis(100),
        delay => Duration::from_millis(delay.into()),
    }
}

/// Runs the command of a key, if it has one
pub fn run_command(settings: &SettingsValue) {
    let Some(command) = setting(settings, "command") else {
        return;
    };

    if let Err(err) = shell(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        log::error!("Failed to run the command of an animated GIF: {}", err);
    }
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    let mut shell = if std::env::var_os("FLATPAK_ID").is_some() {
        let mut host = Command::new("flatpak-spawn");
        host.args(["--host", "sh"]);
        host
    } else {
        Command::new("sh")
    };
    shell.args(["-c", command]);
    shell
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut shell = Command::new("cmd");
    // cmd doesn't understand the quoting of a regular argument
    shell
        .arg("/C")
        .raw_arg(command)
        .creation_flags(CREATE_NO_WINDOW);
    shell
}

fn setting<'a>(settings: &'a SettingsValue, name: &str) -> Option<&'a str> {
    let value = settings.get(name)?.as_str()?.trim();
    (!value.is_empty()).then_some(value)
}

/// Accepts what file managers copy: quoted paths and file URLs, besides `~`
fn parse_path(path: &str) -> PathBuf {
    let path = path.trim_matches('"');
    if let Some(url_path) = path.strip_prefix("file://") {
        let path = percent_decode(url_path);
        // `file:///C:/image.gif`
        #[cfg(windows)]
        let path = path.trim_start_matches('/').to_string();
        return PathBuf::from(path);
    }

    match (path.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

fn percent_decode(text: &str) -> String {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();

    while let [first, tail @ ..] = rest {
        let escaped = match (first, tail) {
            (b'%', [high, low, ..]) => std::str::from_utf8(&[*high, *low])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok()),
            _ => None,
        };
        decoded.push(escaped.unwrap_or(*first));
        rest = if escaped.is_some() { &tail[2..] } else { tail };
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use image::{Delay, Rgba, RgbaImage, codecs::gif::GifEncoder};

    use super::*;

    fn decode_gif(name: &str, delays: &[u32]) -> Result<Vec<Frame>, GifError> {
        let path = std::env::temp_dir().join(format!("ampgd6-{name}-{}.gif", std::process::id()));
        {
            let mut encoder = GifEncoder::new(File::create(&path).unwrap());
            for (index, delay) in delays.iter().enumerate() {
                let color = Rgba([index as u8 * 40, 200, 0, 255]);
                encoder
                    .encode_frame(image::Frame::from_parts(
                        RgbaImage::from_pixel(20, 10, color),
                        0,
                        0,
                        Delay::from_numer_denom_ms(*delay, 1),
                    ))
                    .unwrap();
            }
        }
        let frames = decode(&path, &Kind::AMPGD6, Pace::Exact, &CancellationToken::new());
        std::fs::remove_file(path).unwrap();
        frames
    }

    fn delays(frames: &[Frame]) -> Vec<u128> {
        frames.iter().map(|frame| frame.delay.as_millis()).collect()
    }

    #[test]
    fn slow_gifs_keep_every_frame() {
        let frames = decode_gif("slow", &[150, 250, 500]).unwrap();
        assert_eq!(delays(&frames), [150, 250, 500]);
    }

    /// The source frames that are played, and for how long, of `count` equal ones
    fn picked(pace: Pace, delay: u64, count: usize) -> (Vec<usize>, Vec<u128>) {
        let mut picker = FramePicker::new(pace, Duration::from_millis(120));
        let frames = (0..count)
            .filter(|_| picker.pick(Duration::from_millis(delay)))
            .collect();
        let delays = picker.delays().iter().map(Duration::as_millis).collect();
        (frames, delays)
    }

    #[test]
    fn exact_pace_uses_every_chance_to_draw() {
        assert_eq!(
            picked(Pace::Exact, 80, 6),
            (vec![0, 1, 3, 4], vec![120, 120, 120, 120])
        );
        assert_eq!(
            picked(Pace::Exact, 100, 6),
            (vec![0, 1, 2, 3, 4], vec![120, 120, 120, 120, 120])
        );
        assert_eq!(picked(Pace::Exact, 200, 3), (vec![0, 1, 2], vec![200; 3]));
    }

    #[test]
    fn even_pace_skips_the_same_number_of_frames() {
        assert_eq!(picked(Pace::Even, 100, 4), (vec![0, 1, 2, 3], vec![120; 4]));
        assert_eq!(picked(Pace::Even, 50, 6), (vec![0, 2, 4], vec![120; 3]));
        assert_eq!(picked(Pace::Even, 80, 6), (vec![0, 2, 4], vec![160; 3]));
        assert_eq!(picked(Pace::Even, 200, 3), (vec![0, 1, 2], vec![200; 3]));
    }

    #[test]
    fn pace_comes_from_the_settings() {
        let pace = |pace: &str| Pace::from_settings(&serde_json::json!({ "pace": pace }));
        assert_eq!(pace("even"), Pace::Even);
        assert_eq!(pace("exact"), Pace::Exact);
        assert_eq!(Pace::from_settings(&serde_json::json!({})), Pace::Exact);
    }

    #[test]
    fn fast_gifs_skip_frames_but_keep_their_speed() {
        let frames = decode_gif("fast", &[40, 40, 40, 40, 40, 40]).unwrap();
        assert_eq!(delays(&frames), [120, 120]);
    }

    #[test]
    fn still_images_are_not_resent_all_the_time() {
        let frames = decode_gif("still", &[100]).unwrap();
        assert_eq!(delays(&frames), [1000]);
    }

    #[test]
    fn frames_without_delay_play_at_10_fps() {
        assert_eq!(frame_delay((0, 1)), Duration::from_millis(100));
        assert_eq!(frame_delay((10, 1)), Duration::from_millis(100));
        assert_eq!(frame_delay((20, 1)), Duration::from_millis(20));
        assert_eq!(frame_delay((5, 0)), Duration::from_millis(100));
    }

    #[test]
    fn decoding_stops_when_cancelled() {
        let token = CancellationToken::new();
        token.cancel();
        let path = std::env::temp_dir().join(format!("ampgd6-cancel-{}.gif", std::process::id()));
        GifEncoder::new(File::create(&path).unwrap())
            .encode_frame(image::Frame::new(RgbaImage::new(2, 2)))
            .unwrap();
        let result = decode(&path, &Kind::AMPGD6, Pace::Exact, &token);
        std::fs::remove_file(path).unwrap();
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keys_with_the_same_gif_share_its_frames() {
        let path = std::env::temp_dir().join(format!("ampgd6-shared-{}.gif", std::process::id()));
        GifEncoder::new(File::create(&path).unwrap())
            .encode_frame(image::Frame::new(RgbaImage::new(2, 2)))
            .unwrap();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let token = CancellationToken::new();

        // A key that was removed must not break the others
        let removed = load(&path, Kind::AMPGD6, Pace::Exact, &cancelled).await;
        let (first, second) = tokio::join!(
            load(&path, Kind::AMPGD6, Pace::Exact, &token),
            load(&path, Kind::AMPGD6, Pace::Exact, &token)
        );
        std::fs::remove_file(path).unwrap();

        assert!(removed.is_err());
        assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ampgd6-{name}-{}", std::process::id()))
    }

    #[test]
    fn webp_and_png_files_are_read() {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(8, 4, Rgba([9, 8, 7, 255])));
        for (name, format) in [
            ("still.webp", ImageFormat::WebP),
            ("still.png", ImageFormat::Png),
        ] {
            let path = temp_path(name);
            image.save_with_format(&path, format).unwrap();
            let frames = decode(&path, &Kind::AMPGD6, Pace::Exact, &CancellationToken::new());
            std::fs::remove_file(path).unwrap();
            assert_eq!(frames.unwrap().len(), 1, "{name}");
        }
    }

    #[test]
    fn animated_png_files_are_read() {
        let path = temp_path("animated.png");
        {
            let mut encoder = png::Encoder::new(File::create(&path).unwrap(), 4, 4);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_animated(3, 0).unwrap();
            encoder.set_frame_delay(200, 1000).unwrap();
            let mut writer = encoder.write_header().unwrap();
            for index in 0..3u8 {
                writer.write_image_data(&[index * 50; 4 * 4 * 4]).unwrap();
            }
        }
        let frames = decode(&path, &Kind::AMPGD6, Pace::Exact, &CancellationToken::new());
        std::fs::remove_file(path).unwrap();
        assert_eq!(delays(&frames.unwrap()), [200, 200, 200]);
    }

    #[test]
    fn files_that_are_not_images_fail() {
        let path = temp_path("text.gif");
        std::fs::write(&path, "not an image").unwrap();
        let result = decode(&path, &Kind::AMPGD6, Pace::Exact, &CancellationToken::new());
        std::fs::remove_file(path).unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn playback_comes_from_the_settings() {
        let playback = |play: &str| Playback::from_settings(&serde_json::json!({ "play": play }));
        assert_eq!(playback("once"), Playback::Once);
        assert_eq!(playback("press"), Playback::Press);
        assert_eq!(playback("hold"), Playback::Hold);
        assert_eq!(playback("loop"), Playback::Loop);
        assert_eq!(playback("?"), Playback::Loop);
        assert_eq!(
            Playback::from_settings(&serde_json::json!({})),
            Playback::Loop
        );
    }

    /// Milliseconds since the start, and the frame
    type Shown = Arc<std::sync::Mutex<Vec<(u64, usize)>>>;

    /// Records which frame is shown when
    struct FakeScreen {
        frames: Arc<Vec<Frame>>,
        start: Instant,
        shown: Shown,
    }

    impl Screen for FakeScreen {
        async fn show(&self, frame: &Frame) -> bool {
            let index = self
                .frames
                .iter()
                .position(|candidate| std::ptr::eq(candidate, frame))
                .unwrap();
            let elapsed = self.start.elapsed().as_millis() as u64;
            self.shown.lock().unwrap().push((elapsed, index));
            true
        }
    }

    /// A change of the input, at some milliseconds since the start
    type Change = (u64, fn(&mut Input));

    /// Plays three frames of 100 ms, changes the input at the given times, and returns
    /// the frames shown until `until` milliseconds
    async fn record(playback: Playback, changes: &[Change], until: u64) -> Vec<(u64, usize)> {
        let image = KeyImage::for_tests();
        let frames: Arc<Vec<Frame>> = Arc::new(
            (0..3)
                .map(|_| Frame {
                    image: image.clone(),
                    delay: Duration::from_millis(100),
                })
                .collect(),
        );
        let start = Instant::now();
        let shown = Shown::default();
        let (input, input_rx) = watch::channel(Input::default());

        let player = tokio::spawn({
            let screen = FakeScreen {
                frames: frames.clone(),
                start,
                shown: shown.clone(),
            };
            let frames = frames.clone();
            async move {
                Player {
                    screen,
                    input: input_rx,
                }
                .run(&frames, playback)
                .await
            }
        });

        for (at, change) in changes {
            tokio::time::sleep_until(start + Duration::from_millis(*at)).await;
            input.send_modify(change);
        }
        tokio::time::sleep_until(start + Duration::from_millis(until)).await;
        player.abort();
        shown.lock().unwrap().clone()
    }

    fn press(input: &mut Input) {
        input.pressed = true;
        input.presses += 1;
    }

    fn release(input: &mut Input) {
        input.pressed = false;
    }

    #[tokio::test(start_paused = true)]
    async fn looping_animations_start_over() {
        let shown = record(Playback::Loop, &[], 450).await;
        assert_eq!(shown, [(0, 0), (100, 1), (200, 2), (300, 0), (400, 1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn animations_played_once_keep_the_last_frame() {
        let shown = record(Playback::Once, &[], 1350).await;
        assert_eq!(shown, [(0, 0), (100, 1), (200, 2), (300, 2), (1300, 2)]);
    }

    #[tokio::test(start_paused = true)]
    async fn each_press_plays_the_animation_once() {
        let shown = record(Playback::Press, &[(1500, press), (1550, release)], 1850).await;
        assert_eq!(shown, [(0, 0), (1000, 0), (1500, 1), (1600, 2), (1700, 0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn held_keys_play_until_released() {
        let shown = record(Playback::Hold, &[(500, press), (850, release)], 900).await;
        assert_eq!(
            shown,
            [(0, 0), (500, 1), (600, 2), (700, 0), (800, 1), (850, 0)]
        );
    }

    #[test]
    fn paths_can_be_quoted_or_urls() {
        assert_eq!(parse_path("\"/a b.gif\""), Path::new("/a b.gif"));
        #[cfg(not(windows))]
        assert_eq!(parse_path("file:///a%20%C3%A7.gif"), Path::new("/a ç.gif"));
        assert_eq!(percent_decode("100%/%zz%4"), "100%/%zz%4");
        assert_eq!(parse_path("/a.gif"), Path::new("/a.gif"));
    }
}
