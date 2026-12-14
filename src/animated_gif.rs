//! Animated GIF action.
//!
//! Based on the action by Crisito87. Frames go through the renderer, which merges them
//! with the updates of the other keys and drops the ones the device has no time for.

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

use image::{AnimationDecoder, DynamicImage, ImageDecoder, codecs::gif::GifDecoder};
use lru::LruCache;
use openaction::{OUTBOUND_EVENT_MANAGER, SettingsValue};
use tokio::{
    process::Command,
    sync::{Mutex, OnceCell},
    task::spawn_blocking,
};
use tokio_util::sync::CancellationToken;

use crate::{
    TRACKER,
    device::{KeyImage, device_kind, encode_key_image, show_key_image},
    mappings::Kind,
};

pub const ACTION_UUID: &str = "st.lynx.plugins.opendeck-ampgd6.animatedgif";

const MAX_FILE_SIZE: u64 = 25 * 1024 * 1024;
const MAX_DIMENSION: u32 = 2048;
const MAX_SOURCE_FRAMES: usize = 5000;
const MAX_FRAMES: usize = 500;
/// A static image is only sent again if something else was drawn over it
const STILL_FRAME_DELAY: Duration = Duration::from_secs(1);
/// The firmware loses key presses while it draws, so leave it some time in between
const MIN_FRAME_DELAY: Duration = Duration::from_millis(100);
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

    let token = CancellationToken::new();
    ANIMATIONS.lock().await.insert(
        context.clone(),
        Animation {
            position,
            device_id: device_id.clone(),
            token: token.clone(),
            playing: false,
        },
    );

    TRACKER.spawn(async move {
        let result = tokio::select! {
            result = play(&context, &device_id, &path, &token) => result,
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
    token: &CancellationToken,
) -> Result<(), GifError> {
    let kind = wait_for_device(device_id).await?;
    let frames = load(path, kind, token).await?;
    log::info!("Playing {} ({} frames)", path.display(), frames.len());

    for frame in frames.iter().cycle() {
        {
            let mut animations = ANIMATIONS.lock().await;
            let Some(animation) = animations.get_mut(context) else {
                return Ok(());
            };
            if token.is_cancelled() {
                return Ok(());
            }
            if !show_key_image(device_id, animation.position, frame.image.clone()).await {
                // Disconnected. OpenDeck announces the key again when the device is back.
                animations.remove(context);
                return Ok(());
            }
            animation.playing = true;
        }

        tokio::time::sleep(frame.delay).await;
    }

    Ok(())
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
            let frames = spawn_blocking(move || decode(&path, &kind, &token)).await??;
            Ok::<_, GifError>(Arc::new(frames))
        })
        .await?;
    Ok(frames.clone())
}

/// Decodes and converts a GIF one frame at a time, as a decoded frame can take megabytes
fn decode(path: &Path, kind: &Kind, token: &CancellationToken) -> Result<Vec<Frame>, GifError> {
    let decoder = GifDecoder::new(BufReader::new(File::open(path)?))?;
    let (width, height) = decoder.dimensions();
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(format!("the GIF is larger than {MAX_DIMENSION}x{MAX_DIMENSION}").into());
    }

    let mut frames: Vec<Frame> = Vec::new();
    for (index, frame) in decoder.into_frames().enumerate() {
        if token.is_cancelled() {
            return Err("cancelled".into());
        }
        if index >= MAX_SOURCE_FRAMES || frames.len() > MAX_FRAMES {
            return Err("the GIF is too long".into());
        }
        let frame = frame?;
        let delay = frame_delay(frame.delay().numer_denom_ms());

        // Skip frames that would be too fast, keeping the speed of the animation
        match frames.last_mut() {
            Some(last) if last.delay < MIN_FRAME_DELAY => last.delay += delay,
            _ => {
                let mut buffer = frame.into_buffer();
                for pixel in buffer.pixels_mut() {
                    if pixel.0[3] == 0 {
                        pixel.0 = [0, 0, 0, 255];
                    }
                }
                frames.push(Frame {
                    image: encode_key_image(kind, DynamicImage::ImageRgba8(buffer))?,
                    delay,
                });
            }
        }
    }

    let min_delay = match frames.len() {
        1 => STILL_FRAME_DELAY,
        _ => MIN_FRAME_DELAY,
    };
    match frames.last_mut() {
        Some(last) => last.delay = last.delay.max(min_delay),
        None => return Err("the GIF has no frames".into()),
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
        let frames = decode(&path, &Kind::AMPGD6, &CancellationToken::new());
        std::fs::remove_file(path).unwrap();
        frames
    }

    fn delays(frames: &[Frame]) -> Vec<u128> {
        frames.iter().map(|frame| frame.delay.as_millis()).collect()
    }

    #[test]
    fn slow_gifs_keep_every_frame() {
        let frames = decode_gif("slow", &[100, 250, 500]).unwrap();
        assert_eq!(delays(&frames), [100, 250, 500]);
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
        let result = decode(&path, &Kind::AMPGD6, &token);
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
        let removed = load(&path, Kind::AMPGD6, &cancelled).await;
        let (first, second) = tokio::join!(
            load(&path, Kind::AMPGD6, &token),
            load(&path, Kind::AMPGD6, &token)
        );
        std::fs::remove_file(path).unwrap();

        assert!(removed.is_err());
        assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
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
