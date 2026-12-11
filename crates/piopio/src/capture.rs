//! Taking a photo, recording a video or a voice message, to send.
//!
//! Cameras on Linux phones come in several kinds, and no one GStreamer
//! source works everywhere, so the first that starts is used:
//!   - `droidcamsrc`, where installed: Halium phones (the FLX1 and FLX1s
//!     among them) reach the Android camera through it.
//!   - The desktop's camera portal, through PipeWire (`pipewiresrc`): the
//!     sandboxed way, needing no device access.
//!   - `libcamerasrc`, then `v4l2src`, for the camera device directly.
//!
//! PIOPIO_CAMERA_SOURCE and PIOPIO_AUDIO_SOURCE (a GStreamer source
//! description) take their place, for hardware none of these suits.
//!
//! Pipelines start and stop on worker threads, as cameras can take
//! seconds to answer; GTK is only touched on the window's thread.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use crate::attach::{self, Outgoing};
use crate::client::run;
use crate::i18n::gettext;
use crate::window::Window;

/// Longest side of the preview.
const PREVIEW_WIDTH: u32 = 640;
/// Longest side and frames per second of a recorded video.
const VIDEO_SIDE: u32 = 1280;
/// How long a camera or microphone gets to start.
const START_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Photo,
    Video,
}

/// A frame of the preview, as RGBA.
struct Frame {
    width: u32,
    height: u32,
    stride: usize,
    data: Vec<u8>,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    gtk::gio::spawn_blocking(f).await.ok()
}

fn audio_source() -> String {
    std::env::var("PIOPIO_AUDIO_SOURCE").unwrap_or_else(|_| "autoaudiosrc".into())
}

/// Camera sources to try, best first. Each portal attempt gets its own
/// copy of the PipeWire connection, as `pipewiresrc` takes it over.
fn camera_sources(portal: Option<&std::os::fd::OwnedFd>) -> Vec<String> {
    if let Ok(s) = std::env::var("PIOPIO_CAMERA_SOURCE") {
        return vec![s];
    }
    let has = |name: &str| gst::ElementFactory::find(name).is_some();
    let mut sources = Vec::new();
    if has("droidcamsrc") {
        // It needs its output spelled out, or it fails to negotiate.
        for (w, h) in [(1280, 720), (640, 480)] {
            sources.push(format!(
                "droidcamsrc mode=2 ! video/x-raw,format=NV21,width={w},height={h},framerate=30/1"
            ));
        }
    }
    if has("pipewiresrc") {
        // The desktop's camera portal: how a Flatpak reaches the camera on
        // FuriOS (Sanctum's way), needing no device access.
        if let Some(fd) = portal {
            for size in [EXACT, MODEST, ""] {
                if let Ok(copy) = fd.try_clone() {
                    use std::os::fd::IntoRawFd;
                    sources.push(format!(
                        "pipewiresrc fd={} always-copy=true{size}",
                        copy.into_raw_fd()
                    ));
                }
            }
        }
        // PipeWire without the portal, where the sandbox reaches it.
        sources.push("pipewiresrc always-copy=true".into());
    }
    if has("libcamerasrc") {
        sources.push("libcamerasrc".into());
    }
    // Each device that captures, not only the first: on phones that's
    // often an encoder or decoder, the camera further on.
    if has("v4l2src") {
        for device in v4l2_cameras() {
            sources.push(format!("v4l2src device={}", device.display()));
        }
    }
    sources
}

/// Asked of the portal's camera first: whole sizes cameras commonly have.
/// GNOME 51's `pipewiresrc` passes a size on to PipeWire only when both
/// sides of it are given; offered no size, the FuriOS camera never answers.
const EXACT: &str = " ! capsfilter caps=\"video/x-raw,width=1280,height=720;\
     video/x-raw,width=1920,height=1080;video/x-raw,width=1280,height=960;\
     video/x-raw,width=1440,height=1080;video/x-raw,width=640,height=480\"";

/// Then any size in a modest range: some cameras offer only huge sizes by
/// default, some nothing in this range (then any size is taken).
const MODEST: &str = " ! video/x-raw,width=[320,1280],height=[240,1280]";

/// What's recorded or kept besides the preview.
fn tail(mode: Mode, file: &str, sound: bool) -> String {
    match mode {
        Mode::Photo => "t. ! queue leaky=downstream max-size-buffers=1 ! videoconvert \
             ! video/x-raw,format=RGB ! appsink name=still max-buffers=1 drop=true sync=false"
            .into(),
        // Valves hold the recording back until it's started. Without a
        // microphone, the picture alone.
        Mode::Video if !sound => format!(
            "t. ! queue ! valve name=video-valve drop=true ! videoscale ! videorate \
             ! video/x-raw,width=[1,{VIDEO_SIDE}],height=[1,{VIDEO_SIDE}],framerate=[1/1,30/1],pixel-aspect-ratio=1/1 \
             ! videoconvert ! vp8enc deadline=1 cpu-used=8 threads=4 target-bitrate=2000000 keyframe-max-dist=60 \
             ! queue ! webmmux ! filesink name=out async=false location=\"{file}\""
        ),
        Mode::Video => format!(
            "t. ! queue ! valve name=video-valve drop=true ! videoscale ! videorate \
             ! video/x-raw,width=[1,{VIDEO_SIDE}],height=[1,{VIDEO_SIDE}],framerate=[1/1,30/1],pixel-aspect-ratio=1/1 \
             ! videoconvert ! vp8enc deadline=1 cpu-used=8 threads=4 target-bitrate=2000000 keyframe-max-dist=60 \
             ! queue ! webmmux name=mux ! filesink name=out async=false location=\"{file}\" \
             {audio} ! queue ! valve name=audio-valve drop=true ! audioconvert ! audioresample \
             ! opusenc ! queue ! mux.",
            audio = audio_source()
        ),
    }
}

/// A running pipeline, stopped (on a worker thread) when dropped.
struct Running {
    pipeline: gst::Pipeline,
    /// The camera portal's PipeWire connection, open while it runs.
    _portal: Option<std::os::fd::OwnedFd>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let pipeline = self.pipeline.clone();
        std::thread::spawn(move || {
            let _ = pipeline.set_state(gst::State::Null);
        });
    }
}

/// The desktop camera portal's PipeWire connection, once access is
/// granted (the portal remembers). Its IsCameraPresent isn't asked first:
/// on FuriOS it says no although the camera works through it.
async fn portal_camera() -> Option<std::os::fd::OwnedFd> {
    // Long enough to answer its question; not forever when none is asked.
    match tokio::time::timeout(PORTAL_TIMEOUT, ask_portal()).await {
        Ok(fd) => fd,
        Err(_) => {
            tracing_log("camera portal: no answer; going on without it");
            None
        }
    }
}

/// How long the camera portal gets, its question to the user included.
const PORTAL_TIMEOUT: Duration = Duration::from_secs(45);

async fn ask_portal() -> Option<std::os::fd::OwnedFd> {
    tracing_log("camera portal: asking for access");
    let camera = ashpd::desktop::camera::Camera::new().await.ok()?;
    let request = camera.request_access(Default::default()).await;
    match request.and_then(|r| r.response()) {
        Ok(()) => {}
        Err(e) => {
            tracing_log(&format!("camera portal: {e}"));
            return None;
        }
    }
    tracing_log("camera portal: access granted");
    match camera.open_pipe_wire_remote(Default::default()).await {
        Ok(fd) => Some(fd),
        Err(e) => {
            tracing_log(&format!("camera portal: {e}"));
            None
        }
    }
}

/// Whether this device has a camera Piopio could use, without asking for
/// it or starting it: the Android camera source (Halium phones), a camera
/// device that captures (not one that only encodes or decodes), or one
/// the desktop's camera portal knows.
pub async fn has_camera() -> bool {
    if std::env::var("PIOPIO_CAMERA_SOURCE").is_ok() {
        return true;
    }
    let local = blocking(|| {
        if gst::init().is_err() {
            return (false, false);
        }
        let has = |n: &str| gst::ElementFactory::find(n).is_some();
        let device = (has("v4l2src") || has("libcamerasrc")) && v4l2_camera_present();
        (has("droidcamsrc") || device, has("pipewiresrc"))
    })
    .await;
    match local {
        Some((true, _)) => true,
        Some((false, true)) => {
            run(async {
                match ashpd::desktop::camera::Camera::new().await {
                    Ok(c) => c.is_present().await.unwrap_or(false),
                    Err(_) => false,
                }
            })
            .await
        }
        _ => false,
    }
}

/// Whether this device has a microphone, without opening it: Some(false)
/// only when the sound system lists none (its "monitors", which record
/// what's playing, don't count); None when that can't be told.
pub async fn has_microphone() -> Option<bool> {
    if std::env::var("PIOPIO_AUDIO_SOURCE").is_ok() {
        return Some(true);
    }
    blocking(|| {
        gst::init().ok()?;
        let monitor = gst::DeviceMonitor::new();
        monitor.add_filter(Some("Audio/Source"), None);
        // No sound system to ask.
        monitor.start().ok()?;
        let devices = monitor.devices();
        monitor.stop();
        if monitor.providers().is_empty() {
            return None;
        }
        Some(devices.iter().any(|d| !is_monitor(d)))
    })
    .await
    .flatten()
}

fn is_monitor(device: &gst::Device) -> bool {
    let props = gst::prelude::DeviceExt::properties(device);
    let prop = |k: &str| {
        props
            .as_ref()
            .and_then(|p| p.get::<String>(k).ok())
            .unwrap_or_default()
    };
    prop("device.class") == "monitor"
        || prop("media.class").starts_with("Audio/Sink")
        || gst::prelude::DeviceExt::display_name(device).starts_with("Monitor of")
}

/// Whether a `/dev/video*` device captures pictures (VIDIOC_QUERYCAP), as
/// opposed to the encoders, decoders and scalers phones have too.
fn v4l2_camera_present() -> bool {
    !v4l2_cameras().is_empty()
}

/// The `/dev/video*` devices that capture pictures, in order.
fn v4l2_cameras() -> Vec<std::path::PathBuf> {
    #[repr(C)]
    struct Capability {
        driver: [u8; 16],
        card: [u8; 32],
        bus_info: [u8; 32],
        version: u32,
        capabilities: u32,
        device_caps: u32,
        reserved: [u32; 3],
    }
    const QUERYCAP: libc::c_ulong = 0x8068_5600;
    const CAPTURE: u32 = 0x0000_0001;
    const CAPTURE_MPLANE: u32 = 0x0000_1000;
    const M2M: u32 = 0x0000_8000;
    const M2M_MPLANE: u32 = 0x0000_4000;
    const DEVICE_CAPS: u32 = 0x8000_0000;
    let Ok(dir) = std::fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut found: Vec<_> = dir
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("video"))
        .filter(|e| {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;
            let Ok(f) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(e.path())
            else {
                return false;
            };
            // SAFETY: a zeroed v4l2_capability is valid, and the ioctl
            // fills at most its size.
            let mut cap: Capability = unsafe { std::mem::zeroed() };
            let ok = unsafe { libc::ioctl(f.as_raw_fd(), QUERYCAP as _, &mut cap) } == 0;
            let caps = if cap.capabilities & DEVICE_CAPS != 0 {
                cap.device_caps
            } else {
                cap.capabilities
            };
            ok && caps & (CAPTURE | CAPTURE_MPLANE) != 0 && caps & (M2M | M2M_MPLANE) == 0
        })
        .map(|e| e.path())
        .collect();
    // video2 before video10.
    found.sort_by_key(|p| {
        p.file_name()
            .and_then(|n| {
                n.to_string_lossy()
                    .trim_start_matches("video")
                    .parse::<u32>()
                    .ok()
            })
            .unwrap_or(u32::MAX)
    });
    found
}

/// What went wrong, said plainly; GStreamer's own words ("Element failed
/// to change its state") mean nothing to most people.
fn plain(error: &str) -> String {
    let e = error.to_lowercase();
    if e.contains("busy") || e.contains("in use") {
        gettext("The camera is being used by another app.")
    } else if e.contains("permission") || e.contains("not allowed") || e.contains("denied") {
        gettext("Piopio isn't allowed to use the camera.")
    } else if e.contains("no such")
        || e.contains("cannot identify")
        || e.contains("not found")
        || e.contains("no camera")
    {
        gettext("No camera was found.")
    } else if e.contains("answer") || e.contains("timed out") {
        gettext("The camera didn't respond.")
    } else {
        gettext("The camera couldn't be started.")
    }
}

/// The first error a pipeline reported, which says more than the state
/// change that failed because of it.
fn bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let bus = pipeline.bus()?;
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_mseconds(200),
        &[gst::MessageType::Error],
    )?;
    match msg.view() {
        gst::MessageView::Error(e) => Some(match e.debug() {
            Some(d) => format!("{} ({d})", e.error()),
            None => e.error().to_string(),
        }),
        _ => None,
    }
}

/// Starts the first camera that works, sending preview frames to `frames`.
fn start_camera(
    mode: Mode,
    file: &str,
    portal: Option<std::os::fd::OwnedFd>,
    frames: async_channel::Sender<Frame>,
    sound: bool,
) -> Result<Running, String> {
    gst::init().map_err(|e| format!("GStreamer can't start: {e}"))?;
    let sources = camera_sources(portal.as_ref());
    tracing_log(&format!(
        "portal connection: {}; sources to try: {}",
        if portal.is_some() { "yes" } else { "no" },
        sources.len()
    ));
    if sources.is_empty() {
        return Err("no camera source is installed or allowed".into());
    }
    let mut last = String::new();
    for source in sources {
        let description = format!(
            "{source} ! videoconvert ! videoflip name=rotate method=none ! videoconvert ! tee name=t \
             t. ! queue leaky=downstream max-size-buffers=2 ! videoscale ! videoconvert \
             ! video/x-raw,format=RGBA,width=[1,{PREVIEW_WIDTH}],height=[1,{PREVIEW_WIDTH}],pixel-aspect-ratio=1/1 \
             ! appsink name=preview max-buffers=1 drop=true sync=false \
             {}",
            tail(mode, file, sound)
        );
        tracing_log(&format!("camera: trying {source}"));
        // On a thread of its own, with a deadline: a source can block in a
        // state change for good (PipeWire's can), which shouldn't keep the
        // others from being tried. One that answers too late is stopped.
        let (tx, rx) = std::sync::mpsc::channel();
        let frames2 = frames.clone();
        std::thread::spawn(move || {
            let result = try_start(&description, frames2);
            if let Err(std::sync::mpsc::SendError(Ok(late))) = tx.send(result) {
                let _ = late.set_state(gst::State::Null);
            }
        });
        let result = rx
            .recv_timeout(START_TIMEOUT + Duration::from_secs(5))
            .unwrap_or_else(|_| Err("it was stuck starting".into()));
        match result {
            Ok(pipeline) => {
                tracing_log(&format!("camera: {source}"));
                return Ok(Running {
                    pipeline,
                    _portal: portal,
                });
            }
            Err(e) => {
                tracing_log(&format!("camera {source} didn't start: {e}"));
                last = e;
            }
        }
    }
    Err(last)
}

/// In the system log (journalctl), for telling which camera was used or
/// why none started.
fn tracing_log(text: &str) {
    glib::g_message!("piopio", "{text}");
    let since = STEPS_SINCE.get_or_init(Instant::now).elapsed();
    if let Ok(mut steps) = STEPS.lock() {
        steps.push(format!("{:>7.2}s {text}", since.as_secs_f64()));
    }
}

/// What the camera's last start did, step by step, for the failure
/// page's Copy Details: telling what went wrong on hardware that isn't
/// here to test.
static STEPS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static STEPS_SINCE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Starts a fresh record of steps.
fn begin_steps() {
    if let Ok(mut steps) = STEPS.lock() {
        steps.clear();
    }
    tracing_log(&format!(
        "starting the camera; Piopio {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("PIOPIO_COMMIT")
    ));
}

fn steps_text() -> String {
    STEPS.lock().map(|s| s.join("\n")).unwrap_or_default()
}

/// Builds and plays one pipeline, waiting for its first preview frame.
fn try_start(
    description: &str,
    frames: async_channel::Sender<Frame>,
) -> Result<gst::Pipeline, String> {
    let pipeline = gst::parse::launch(description)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    let started = Arc::new(AtomicBool::new(false));
    if let Some(sink) = pipeline
        .by_name("preview")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
    {
        let started = started.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    started.store(true, Ordering::SeqCst);
                    if let Some(frame) = frame_of(&sample) {
                        // Dropped if the window hasn't drawn the last one.
                        let _ = frames.try_send(frame);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    // Stopped in the background: stopping can block too.
    let fail = |pipeline: &gst::Pipeline, e: String| {
        let pipeline = pipeline.clone();
        std::thread::spawn(move || {
            let _ = pipeline.set_state(gst::State::Null);
        });
        Err(e)
    };
    if let Err(e) = pipeline.set_state(gst::State::Playing) {
        let why = bus_error(&pipeline).unwrap_or_else(|| e.to_string());
        return fail(&pipeline, why);
    }
    let bus = pipeline.bus().expect("a pipeline has a bus");
    let begun = Instant::now();
    while !started.load(Ordering::SeqCst) {
        if begun.elapsed() > START_TIMEOUT {
            return fail(&pipeline, "it didn't answer".into());
        }
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Error],
        ) && let gst::MessageView::Error(e) = msg.view()
        {
            return fail(&pipeline, e.error().to_string());
        }
    }
    Ok(pipeline)
}

fn frame_of(sample: &gst::Sample) -> Option<Frame> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
    Some(Frame {
        width: frame.width(),
        height: frame.height(),
        stride: frame.plane_stride()[0] as usize,
        data: frame.plane_data(0).ok()?.to_vec(),
    })
}

/// The latest full-size frame, saved as a JPEG.
fn save_still(pipeline: &gst::Pipeline, to: &std::path::Path) -> Result<(), String> {
    let sink = pipeline
        .by_name("still")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or("no still")?;
    let sample = sink
        .try_pull_sample(gst::ClockTime::from_seconds(2))
        .ok_or("the camera sent no picture")?;
    let info = gst_video::VideoInfo::from_caps(sample.caps().ok_or("no caps")?)
        .map_err(|e| e.to_string())?;
    let buffer = sample.buffer().ok_or("no buffer")?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|e| e.to_string())?;
    let (w, h) = (frame.width(), frame.height());
    let stride = frame.plane_stride()[0] as usize;
    let data = frame.plane_data(0).map_err(|e| e.to_string())?;
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for row in 0..h as usize {
        rgb.extend_from_slice(&data[row * stride..row * stride + w as usize * 3]);
    }
    let image = image::RgbImage::from_raw(w, h, rgb).ok_or("bad frame")?;
    let file = std::fs::File::create(to).map_err(|e| e.to_string())?;
    let mut out = std::io::BufWriter::new(file);
    image
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
            &mut out, 92,
        ))
        .map_err(|e| e.to_string())
}

/// Lets the recording through from now on, with its times counted from
/// now so the file starts at the start.
fn start_recording(pipeline: &gst::Pipeline) {
    let Some(start) = pipeline.current_running_time() else {
        return;
    };
    for name in ["video-valve", "audio-valve"] {
        let Some(valve) = pipeline.by_name(name) else {
            continue;
        };
        if let Some(pad) = valve.static_pad("src") {
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data {
                    let Some(pts) = buffer.pts() else {
                        return gst::PadProbeReturn::Ok;
                    };
                    if pts < start {
                        return gst::PadProbeReturn::Drop;
                    }
                    let b = buffer.make_mut();
                    b.set_pts(pts - start);
                    if let Some(dts) = b.dts() {
                        b.set_dts(dts.saturating_sub(start));
                    }
                }
                gst::PadProbeReturn::Ok
            });
        }
        valve.set_property("drop", false);
    }
}

/// Ends a recording: the end goes through, so the file is complete.
///
/// The end is put into the recording itself, after its valves, rather than
/// sent to the sources: a camera source may never pass it on (PipeWire's,
/// waiting for its next frame, can hold it for good), and the preview never
/// ends anyway. Done once the file has it.
fn finish(pipeline: &gst::Pipeline) -> Result<(), String> {
    let out = pipeline
        .by_name("out")
        .and_then(|o| o.static_pad("sink"))
        .ok_or("no recording")?;
    let (tx, rx) = std::sync::mpsc::channel();
    out.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(e)) = &info.data
            && e.type_() == gst::EventType::Eos
        {
            let _ = tx.send(());
            return gst::PadProbeReturn::Remove;
        }
        gst::PadProbeReturn::Ok
    });
    for name in ["video-valve", "audio-valve"] {
        let Some(valve) = pipeline.by_name(name) else {
            continue;
        };
        // Nothing more after the end.
        valve.set_property("drop", true);
        if let Some(next) = valve.static_pad("src").and_then(|p| p.peer()) {
            next.send_event(gst::event::Eos::new());
        }
    }
    let bus = pipeline.bus().expect("a pipeline has a bus");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if rx.recv_timeout(Duration::from_millis(100)).is_ok() {
            return Ok(());
        }
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(e) = msg.view()
        {
            return Err(e.error().to_string());
        }
    }
    Err("the recording didn't finish".into())
}

/// How far to turn the picture, from the iio-sensor-proxy orientation, so
/// it stays upright as the device turns.
fn turn_for(orientation: &str) -> &'static str {
    match orientation {
        "left-up" => "clockwise",
        "right-up" => "counterclockwise",
        "bottom-up" => "rotate-180",
        _ => "none",
    }
}

/// Follows the device's orientation (where it has a sensor) while
/// `alive`, turning the picture with it until `locked`.
fn follow_orientation(
    rotate: gst::Element,
    alive: glib::WeakRef<adw::Dialog>,
    locked: Rc<std::cell::Cell<bool>>,
) {
    let proxy = gtk::gio::DBusProxy::for_bus_sync(
        gtk::gio::BusType::System,
        gtk::gio::DBusProxyFlags::DO_NOT_AUTO_START,
        None,
        "net.hadess.SensorProxy",
        "/net/hadess/SensorProxy",
        "net.hadess.SensorProxy",
        gtk::gio::Cancellable::NONE,
    );
    let Ok(proxy) = proxy else { return };
    if proxy
        .cached_property("HasAccelerometer")
        .and_then(|v| v.get::<bool>())
        != Some(true)
    {
        return;
    }
    let claimed = proxy.call_sync(
        "ClaimAccelerometer",
        None,
        gtk::gio::DBusCallFlags::NONE,
        1000,
        gtk::gio::Cancellable::NONE,
    );
    if claimed.is_err() {
        return;
    }
    let apply = {
        let rotate = rotate.clone();
        move |proxy: &gtk::gio::DBusProxy| {
            if let Some(o) = proxy
                .cached_property("AccelerometerOrientation")
                .and_then(|v| v.str().map(str::to_owned))
            {
                rotate.set_property_from_str("method", turn_for(&o));
            }
        }
    };
    apply(&proxy);
    let locked2 = locked.clone();
    let handler = proxy.connect_local("g-properties-changed", false, {
        let apply = apply.clone();
        move |args| {
            if !locked2.get()
                && let Some(proxy) = args[0].get::<gtk::gio::DBusProxy>().ok()
            {
                apply(&proxy);
            }
            None
        }
    });
    // Released when the dialog goes.
    let mut handler = Some(handler);
    glib::timeout_add_local(Duration::from_millis(500), move || {
        if alive.upgrade().is_some() {
            return glib::ControlFlow::Continue;
        }
        if let Some(h) = handler.take() {
            proxy.disconnect(h);
        }
        let _ = proxy.call_sync(
            "ReleaseAccelerometer",
            None,
            gtk::gio::DBusCallFlags::NONE,
            1000,
            gtk::gio::Cancellable::NONE,
        );
        glib::ControlFlow::Break
    });
}

fn elapsed_text(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// Opens the camera to take a photo or record a video, then offers what
/// was made for sending.
pub fn camera(window: &Rc<Window>, mode: Mode, send: impl Fn(Outgoing) + 'static) {
    let title = match mode {
        Mode::Photo => gettext("Take Photo"),
        Mode::Video => gettext("Record Video"),
    };
    let starting = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .valign(gtk::Align::Center)
        .build();
    starting.append(
        &gtk::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .build(),
    );
    starting.append(
        &gtk::Label::builder()
            .label(gettext("Starting the camera…"))
            .css_classes(["dim-label"])
            .build(),
    );
    // What was tried, to copy for whoever looks into it.
    let details = gtk::Button::builder()
        .label(gettext("_Copy Details"))
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    details.connect_clicked(|b| {
        b.clipboard().set_text(&steps_text());
        b.set_label(&gettext("Copied"));
    });
    let failed = adw::StatusPage::builder()
        .icon_name("camera-disabled-symbolic")
        .title(gettext("Camera Unavailable"))
        .child(&details)
        .build();
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Contain)
        .can_shrink(true)
        .vexpand(true)
        .build();
    let shutter = gtk::Button::builder()
        .icon_name(match mode {
            Mode::Photo => "camera-photo-symbolic",
            Mode::Video => "media-record-symbolic",
        })
        .tooltip_text(match mode {
            Mode::Photo => gettext("Take Photo"),
            Mode::Video => gettext("Start Recording"),
        })
        .halign(gtk::Align::Center)
        .valign(gtk::Align::End)
        .margin_bottom(18)
        .css_classes(["circular", "shutter"])
        .build();
    if mode == Mode::Video {
        shutter.add_css_class("recording");
    }
    let clock = gtk::Label::builder()
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Start)
        .margin_top(12)
        .visible(false)
        .css_classes(["osd", "capture-clock", "numeric"])
        .build();
    let live = gtk::Overlay::builder()
        .child(&picture)
        .css_classes(["camera-view"])
        .build();
    live.add_overlay(&shutter);
    live.add_overlay(&clock);
    let stack = gtk::Stack::new();
    stack.add_named(&starting, Some("starting"));
    stack.add_named(&live, Some("live"));
    stack.add_named(&failed, Some("failed"));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&stack));
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(480)
        .content_height(600)
        .child(&view)
        .build();
    dialog.present(Some(&window.window));

    let file = match mode {
        Mode::Photo => attach::new_temporary("Photo", "jpg"),
        Mode::Video => attach::new_temporary("Video", "webm"),
    };
    let running: Rc<std::cell::RefCell<Option<Running>>> = Rc::default();
    let locked = Rc::new(std::cell::Cell::new(false));
    let send = Rc::new(send);
    let (frames_tx, frames_rx) = async_channel::bounded::<Frame>(1);

    // Closed by hand or once done: the camera stops, and a file not sent
    // goes.
    let kept = Rc::new(std::cell::Cell::new(false));
    {
        let (running, file, kept) = (running.clone(), file.clone(), kept.clone());
        dialog.connect_closed(move |_| {
            running.borrow_mut().take();
            if !kept.get() {
                let file = file.clone();
                std::thread::spawn(move || {
                    // After the pipeline lets go of it.
                    std::thread::sleep(Duration::from_secs(1));
                    let _ = std::fs::remove_file(&file.path);
                });
            }
        });
    }

    // Draws the preview.
    {
        let picture = picture.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(f) = frames_rx.recv().await {
                let Some(picture) = picture.upgrade() else {
                    break;
                };
                let texture = gdk::MemoryTexture::new(
                    f.width as i32,
                    f.height as i32,
                    gdk::MemoryFormat::R8g8b8a8,
                    &glib::Bytes::from_owned(f.data),
                    f.stride,
                );
                picture.set_paintable(Some(&texture));
            }
        });
    }

    // Starts the camera.
    {
        let weak = dialog.downgrade();
        let (running, stack, failed, locked) = (
            running.clone(),
            stack.clone(),
            failed.clone(),
            locked.clone(),
        );
        let path = file.path.to_string_lossy().replace('"', "\\\"");
        glib::spawn_future_local(async move {
            begin_steps();
            let has = |n: &str| gst::init().is_ok() && gst::ElementFactory::find(n).is_some();
            // The portal asks the user; not needed where the phone's own
            // camera source is there.
            let portal = if std::env::var("PIOPIO_CAMERA_SOURCE").is_err()
                && !has("droidcamsrc")
                && has("pipewiresrc")
            {
                run(async { portal_camera().await }).await
            } else {
                None
            };
            // Only a video records sound.
            let sound = mode == Mode::Video && has_microphone().await != Some(false);
            let started = blocking(move || start_camera(mode, &path, portal, frames_tx, sound))
                .await
                .unwrap_or_else(|| Err("stopped".into()));
            let Some(dialog) = weak.upgrade() else {
                // Closed meanwhile: `started` stops as it's dropped.
                return;
            };
            match started {
                Ok(r) => {
                    if let Some(rotate) = r.pipeline.by_name("rotate") {
                        follow_orientation(rotate, dialog.downgrade(), locked);
                    }
                    *running.borrow_mut() = Some(r);
                    stack.set_visible_child_name("live");
                }
                Err(e) => {
                    // The details are for the log, not the page.
                    glib::g_warning!("piopio", "no camera: {e}");
                    failed.set_description(Some(&glib::markup_escape_text(&plain(&e))));
                    stack.set_visible_child_name("failed");
                }
            }
        });
    }

    // Takes the photo, or starts and stops recording.
    let since: Rc<std::cell::Cell<Option<Instant>>> = Rc::default();
    let weak = dialog.downgrade();
    let window_weak = Rc::downgrade(window);
    shutter.connect_clicked(move |shutter| {
        let win = window_weak.clone();
        let Some(pipeline) = running.borrow().as_ref().map(|r| r.pipeline.clone()) else {
            return;
        };
        let (file, send, kept, weak) = (file.clone(), send.clone(), kept.clone(), weak.clone());
        match (mode, since.get()) {
            (Mode::Photo, _) => {
                shutter.set_sensitive(false);
                let path = file.path.clone();
                let shutter = shutter.downgrade();
                glib::spawn_future_local(async move {
                    let saved = blocking(move || save_still(&pipeline, &path))
                        .await
                        .unwrap_or_else(|| Err("stopped".into()));
                    done(saved, &weak, &kept, file, &send, &win);
                    if let Some(s) = shutter.upgrade() {
                        s.set_sensitive(true);
                    }
                });
            }
            (Mode::Video, None) => {
                locked.set(true);
                start_recording(&pipeline);
                since.set(Some(Instant::now()));
                shutter.set_icon_name("media-playback-stop-symbolic");
                shutter.set_tooltip_text(Some(&gettext("Stop Recording")));
                clock.set_label("0:00");
                clock.set_visible(true);
                let (clock, since) = (clock.downgrade(), since.clone());
                glib::timeout_add_local(Duration::from_millis(250), move || {
                    match (clock.upgrade(), since.get()) {
                        (Some(clock), Some(at)) => {
                            clock.set_label(&elapsed_text(at));
                            glib::ControlFlow::Continue
                        }
                        _ => glib::ControlFlow::Break,
                    }
                });
            }
            (Mode::Video, Some(_)) => {
                since.set(None);
                shutter.set_sensitive(false);
                clock.set_label(&gettext("Saving…"));
                glib::spawn_future_local(async move {
                    let finished = blocking(move || finish(&pipeline))
                        .await
                        .unwrap_or_else(|| Err("stopped".into()));
                    done(finished, &weak, &kept, file, &send, &win);
                });
            }
        }
    });
}

/// Hands over what was made, closing the dialog; or says what went wrong.
fn done(
    result: Result<(), String>,
    dialog: &glib::WeakRef<adw::Dialog>,
    kept: &std::cell::Cell<bool>,
    file: Outgoing,
    send: &Rc<impl Fn(Outgoing) + 'static>,
    window: &std::rc::Weak<Window>,
) {
    let Some(d) = dialog.upgrade() else { return };
    if result.is_ok() {
        kept.set(true);
    }
    d.close();
    match result {
        Ok(()) => send(file),
        Err(e) => {
            glib::g_warning!("piopio", "not saved: {e}");
            if let Some(w) = window.upgrade() {
                w.toast(&gettext("Couldn't save the recording"));
            }
        }
    }
}

/// Records a voice message, then offers it for sending.
pub fn voice(window: &Rc<Window>, send: impl Fn(Outgoing) + 'static) {
    let icon = gtk::Image::builder()
        .icon_name("audio-input-microphone-symbolic")
        .pixel_size(64)
        .css_classes(["dim-label"])
        .build();
    let clock = gtk::Label::builder()
        .label(gettext("Starting…"))
        .css_classes(["title-1", "numeric"])
        .build();
    let level = gtk::LevelBar::builder()
        .min_value(0.0)
        .max_value(1.0)
        .width_request(200)
        .halign(gtk::Align::Center)
        .build();
    let cancel = gtk::Button::builder()
        .label(gettext("_Cancel"))
        .use_underline(true)
        .css_classes(["pill"])
        .build();
    let stop = gtk::Button::builder()
        .label(gettext("_Done"))
        .use_underline(true)
        .sensitive(false)
        .css_classes(["pill", "suggested-action"])
        .build();
    let buttons = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::Center)
        .homogeneous(true)
        .build();
    buttons.append(&cancel);
    buttons.append(&stop);
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build();
    content.append(&icon);
    content.append(&clock);
    content.append(&level);
    content.append(&buttons);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&content));
    let dialog = adw::Dialog::builder()
        .title(gettext("Record Audio"))
        .content_width(360)
        .child(&view)
        .build();
    dialog.present(Some(&window.window));

    let file = attach::new_temporary("Recording", "oga");
    let running: Rc<std::cell::RefCell<Option<Running>>> = Rc::default();
    let kept = Rc::new(std::cell::Cell::new(false));
    {
        let (running, file, kept) = (running.clone(), file.clone(), kept.clone());
        dialog.connect_closed(move |_| {
            running.borrow_mut().take();
            if !kept.get() {
                let file = file.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    let _ = std::fs::remove_file(&file.path);
                });
            }
        });
    }
    {
        let weak = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.close();
            }
        });
    }

    let path = file.path.to_string_lossy().replace('"', "\\\"");
    let description = format!(
        "{} ! queue ! audioconvert ! audioresample ! level name=level interval=100000000 post-messages=true \
         ! opusenc bitrate=32000 ! oggmux ! filesink location=\"{path}\"",
        audio_source()
    );
    let weak = dialog.downgrade();
    let window_weak = Rc::downgrade(window);
    let (running2, stop2) = (running.clone(), stop.clone());
    glib::spawn_future_local(async move {
        let started = blocking(move || -> Result<gst::Pipeline, String> {
            gst::init().map_err(|e| e.to_string())?;
            let pipeline = gst::parse::launch(&description)
                .map_err(|e| e.to_string())?
                .downcast::<gst::Pipeline>()
                .map_err(|_| "not a pipeline".to_string())?;
            pipeline
                .set_state(gst::State::Playing)
                .map_err(|e| e.to_string())?;
            Ok(pipeline)
        })
        .await
        .unwrap_or_else(|| Err("stopped".into()));
        let Some(dialog) = weak.upgrade() else {
            if let Ok(p) = started {
                drop(Running {
                    pipeline: p,
                    _portal: None,
                });
            }
            return;
        };
        let pipeline = match started {
            Ok(p) => p,
            Err(e) => {
                glib::g_warning!("piopio", "no microphone: {e}");
                clock.set_label(&gettext("No Microphone"));
                clock.remove_css_class("title-1");
                clock.add_css_class("title-2");
                level.set_visible(false);
                return;
            }
        };
        let since = Instant::now();
        clock.set_label("0:00");
        stop2.set_sensitive(true);
        // The level, and errors, as they come.
        let bus = pipeline.bus().expect("a pipeline has a bus");
        let (level_w, clock_w) = (level.downgrade(), clock.downgrade());
        let watch = bus.add_watch_local(move |_, msg| {
            match msg.view() {
                gst::MessageView::Element(e) => {
                    if let Some(s) = e.structure()
                        && s.name() == "level"
                        && let Some(level) = level_w.upgrade()
                        && let Ok(rms) = s.get::<glib::ValueArray>("rms")
                    {
                        let db = rms
                            .iter()
                            .filter_map(|v| v.get::<f64>().ok())
                            .fold(f64::MIN, f64::max);
                        // -60 dB and below shows as nothing.
                        level.set_value(((db + 60.0) / 60.0).clamp(0.0, 1.0));
                    }
                }
                gst::MessageView::Error(e) => {
                    glib::g_warning!("piopio", "recording stopped: {}", e.error());
                    if let Some(c) = clock_w.upgrade() {
                        c.set_label(&gettext("Recording Stopped"));
                    }
                }
                _ => {}
            }
            glib::ControlFlow::Continue
        });
        let watch = Rc::new(std::cell::RefCell::new(watch.ok()));
        {
            let clock = clock.downgrade();
            glib::timeout_add_local(Duration::from_millis(250), move || match clock.upgrade() {
                Some(c) if c.label().contains(':') => {
                    c.set_label(&elapsed_text(since));
                    glib::ControlFlow::Continue
                }
                _ => glib::ControlFlow::Break,
            });
        }
        *running2.borrow_mut() = Some(Running {
            pipeline: pipeline.clone(),
            _portal: None,
        });
        let send = Rc::new(send);
        let dialog_w = dialog.downgrade();
        let window_weak = window_weak.clone();
        stop2.connect_clicked(move |stop| {
            let win = window_weak.clone();
            stop.set_sensitive(false);
            watch.borrow_mut().take();
            let (pipeline, file, kept, send, dialog_w) = (
                pipeline.clone(),
                file.clone(),
                kept.clone(),
                send.clone(),
                dialog_w.clone(),
            );
            glib::spawn_future_local(async move {
                let finished = blocking(move || finish(&pipeline))
                    .await
                    .unwrap_or_else(|| Err("stopped".into()));
                done(finished, &dialog_w, &kept, file, &send, &win);
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recording ends and its file is complete without the sources
    /// ending: the preview and a camera keep going.
    #[test]
    fn recording_finishes_without_the_sources() {
        if gst::init().is_err()
            || [
                "vp8enc",
                "webmmux",
                "opusenc",
                "videotestsrc",
                "audiotestsrc",
            ]
            .iter()
            .any(|e| gst::ElementFactory::find(e).is_none())
        {
            eprintln!("GStreamer plugins missing; skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("piopio-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.webm");
        // SAFETY: tests in this module don't read the environment otherwise.
        unsafe { std::env::set_var("PIOPIO_AUDIO_SOURCE", "audiotestsrc is-live=true") };
        let description = format!(
            "videotestsrc is-live=true ! video/x-raw,width=640,height=480,framerate=30/1 \
             ! videoconvert ! tee name=t \
             t. ! queue leaky=downstream max-size-buffers=2 ! fakesink sync=false {}",
            tail(Mode::Video, &file.display().to_string(), true)
        );
        let pipeline = gst::parse::launch(&description)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        start_recording(&pipeline);
        std::thread::sleep(Duration::from_secs(2));
        let started = Instant::now();
        finish(&pipeline).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        pipeline.set_state(gst::State::Null).unwrap();
        let size = std::fs::metadata(&file).unwrap().len();
        assert!(size > 10_000, "only {size} bytes");
        if std::env::var_os("PIOPIO_KEEP_CLIP").is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn turning_with_the_device() {
        assert_eq!(turn_for("normal"), "none");
        assert_eq!(turn_for("left-up"), "clockwise");
        assert_eq!(turn_for("right-up"), "counterclockwise");
        assert_eq!(turn_for("bottom-up"), "rotate-180");
        assert_eq!(turn_for("undefined"), "none");
    }

    #[test]
    fn plain_errors() {
        assert_eq!(
            plain("Element failed to change its state"),
            "The camera couldn't be started."
        );
        assert_eq!(
            plain("Could not open device '/dev/video0': Device or resource busy"),
            "The camera is being used by another app."
        );
        assert_eq!(
            plain("Cannot identify device '/dev/video9'. (No such file or directory)"),
            "No camera was found."
        );
        assert_eq!(
            plain("no camera source is installed"),
            "No camera was found."
        );
        assert_eq!(
            plain("Permission denied"),
            "Piopio isn't allowed to use the camera."
        );
    }

    #[test]
    fn clock() {
        let at = Instant::now() - Duration::from_secs(75);
        assert_eq!(elapsed_text(at), "1:15");
    }
}
