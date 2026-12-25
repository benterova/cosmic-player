use iced_video_player::gst::prelude::*;
use iced_video_player::{Video, VideoOptions, gst, gst_app, gst_pbutils};

use cosmic::config::tablet_mode;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const SUSPICIOUS_AUDIO_GAP_DURATION: gst::ClockTime = gst::ClockTime::SECOND;

fn is_suspicious_audio_gap(duration: Option<gst::ClockTime>) -> bool {
    duration.is_some_and(|duration| duration >= SUSPICIOUS_AUDIO_GAP_DURATION)
}

fn suppress_suspicious_audio_gaps(audio_filter: &gst::Element) {
    let Some(src_pad) = audio_filter.static_pad("src") else {
        log::warn!("audio filter has no source pad; malformed audio gaps will not be suppressed");
        return;
    };

    let _ = src_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        let Some(event) = info.event() else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Gap(gap) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let (timestamp, duration) = gap.get();
        if !is_suspicious_audio_gap(duration) {
            return gst::PadProbeReturn::Ok;
        }

        // Some malformed MP4 edit lists cause streamsynchronizer to emit a
        // long GAP before almost every audio buffer. The next buffer's PTS is
        // still continuous, so forwarding those events makes audio sinks
        // repeatedly wait or resynchronise and produces choppy playback.
        log::debug!("suppressing audio GAP at {timestamp} with duration {duration:?}");
        drop(info.take_event());
        gst::PadProbeReturn::Handled
    });
}

/// Let decoders in hardware win over those in software, or keep them out. Software remains the fallback of `playbin`
/// if a decoder in hardware cannot open the stream.
pub fn prefer_hardware(on: bool) {
    if gst::init().is_err() {
        return;
    }
    let decoders = gst::ElementFactory::factories_with_type(
        gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_VIDEO,
        gst::Rank::NONE,
    );
    for factory in decoders.iter().filter(|x| x.klass().contains("Hardware")) {
        factory.set_rank(if on {
            gst::Rank::PRIMARY + 10
        } else {
            gst::Rank::NONE
        });
        log::info!("{}: {:?}", factory.name(), factory.rank());
    }
}

/// Name of the element that decodes the video, and whether it is hardware
pub fn video_decoder(pipeline: &gst::Pipeline) -> Option<(String, bool)> {
    pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter_map(|x| x.factory())
        .find(|x| {
            let klass = x.klass();
            klass.contains("Decoder") && klass.contains("Video")
        })
        .map(|x| (x.name().to_string(), x.klass().contains("Hardware")))
}

/// Frames in dmabufs first. Without them, frames in the memory of the system.
const SHARED_CAPS: &str = "\
    video/x-raw(memory:DMABuf,meta:GstVideoOverlayComposition),format=DMA_DRM,drm-format=NV12,pixel-aspect-ratio=1/1;\
    video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,pixel-aspect-ratio=1/1;\
    video/x-raw(meta:GstVideoOverlayComposition),format=NV12,pixel-aspect-ratio=1/1;\
    video/x-raw,format=NV12,pixel-aspect-ratio=1/1";

const TABLET_CAPS: &str = "\
    video/x-raw(meta:GstVideoOverlayComposition),format=NV12,pixel-aspect-ratio=1/1;\
    video/x-raw,format=NV12,pixel-aspect-ratio=1/1";

/// Ways to show a video on a tablet, best one first. If one fails, the next one is tried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Way {
    /// The decoder in hardware hands its frames to the sink. The compositor may turn them.
    Direct,
    /// The decoder in hardware, with converters behind it that can turn the picture
    Converted,
    Software,
}

/// The way into the sink of the video, which can lead past the converters
struct Entrance {
    ghost: gst::GhostPad,
    converters: gst::Pad,
    last_converter: gst::Pad,
    sink: gst::Pad,
}

impl Entrance {
    fn new(ghost: gst::GhostPad, sink: gst::Pad) -> Option<Self> {
        Some(Self {
            converters: ghost.target()?,
            last_converter: sink.peer()?,
            ghost,
            sink,
        })
    }

    /// A pad takes one link only, so the old one has to go first
    fn connect(&self, direct: bool) -> Result<(), Box<dyn std::error::Error>> {
        self.ghost.set_target(None::<&gst::Pad>)?;
        if direct {
            if self.last_converter.is_linked() {
                self.last_converter.unlink(&self.sink)?;
            }
            self.ghost.set_target(Some(&self.sink))?;
        } else {
            if !self.last_converter.is_linked() {
                self.last_converter.link(&self.sink)?;
            }
            self.ghost.set_target(Some(&self.converters))?;
        }
        Ok(())
    }
}

/// Phones store videos as the sensor sees them, with a tag that says how to turn them
fn is_turned(pipeline: &gst::Pipeline) -> bool {
    pipeline
        .emit_by_name::<Option<gst::TagList>>("get-video-tags", &[&0i32])
        .and_then(|x| {
            x.get::<gst::tags::ImageOrientation>()
                .map(|x| x.get() != "rotate-0")
        })
        .unwrap_or(false)
}

fn is_video_decoder(element: &gst::Element) -> bool {
    element.factory().is_some_and(|x| {
        let klass = x.klass();
        klass.contains("Decoder") && klass.contains("Video")
    })
}

/// Whether a stream has more than 8 bits for each color. The decoder of the tablet claims these, but gives no picture.
fn is_deep(caps: &gst::CapsRef) -> bool {
    caps.iter().any(|x| {
        x.get::<u32>("bit-depth-luma").is_ok_and(|x| x > 8)
            || x.get::<&str>("profile")
                .is_ok_and(|x| x.starts_with("main-10") || x.starts_with("high-10"))
    })
}

/// Make a decoder say that it cannot take streams with more than 8 bits, so that `playbin` takes the next one
fn refuse_deep_colors(decoder: &gst::Element) {
    let Some(pad) = decoder.static_pad("sink") else {
        return;
    };
    pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_, info| {
        if let Some(query) = info.query_mut()
            && let gst::QueryViewMut::AcceptCaps(query) = query.view_mut()
            && is_deep(query.caps())
        {
            log::info!("the hardware does not decode {}", query.caps());
            query.set_result(false);
            return gst::PadProbeReturn::Handled;
        }
        gst::PadProbeReturn::Ok
    });
}

/// Let a decoder in hardware share its frames. If it can do that, nothing may be between it and the sink.
fn connect_directly(decoder: &gst::Element) -> bool {
    let shares = decoder
        .factory()
        .is_some_and(|x| x.name().starts_with("v4l2"))
        && decoder.has_property("capture-io-mode");
    if shares {
        decoder.set_property_from_str("capture-io-mode", "dmabuf");
    }
    shares
}

#[derive(Debug, Default)]
pub struct VideoSettings {
    pub mute: bool,
    /// Whether decoders in hardware win, or are kept out. `None` leaves the choice to `playbin`.
    pub hardware: Option<bool>,
    /// Only the picture, for thumbnails
    pub only_video: bool,
    pub options: VideoOptions,
}

/// Open a file. This takes a moment, and seconds if a decoder does not work. The error lists missing plugins.
pub fn new_video(url: &url::Url, settings: VideoSettings) -> Result<Video, Vec<gst::Message>> {
    if let Some(hardware) = settings.hardware {
        prefer_hardware(hardware);
    }
    if !tablet_mode() {
        return open(url, &settings, None).map_err(|x| x.missing);
    }
    // For tests: "copy" keeps the converters, "direct" leaves them out with any decoder
    let wish = std::env::var("PLAYER_VIDEO_PATH").unwrap_or_default();
    let mut way = if wish == "copy" {
        Way::Converted
    } else {
        Way::Direct
    };
    loop {
        let next = match open(url, &settings, Some((way, wish == "direct"))) {
            Ok(video) if way == Way::Direct && is_turned(&video.pipeline()) && !video.turned() => {
                log::info!("the video has to be turned, so it needs the converters");
                Way::Converted
            }
            Ok(video) => return Ok(video),
            Err(failure) if failure.can_retry && way != Way::Software => {
                if way == Way::Direct && !failure.no_picture {
                    Way::Converted
                } else {
                    Way::Software
                }
            }
            Err(failure) => return Err(failure.missing),
        };
        way = next;
        log::info!("trying again: {way:?}");
        if way == Way::Software {
            // Until the next file, see `tablet_before_load`
            prefer_hardware(false);
        }
    }
}

struct Failure {
    missing: Vec<gst::Message>,
    /// A decoder in hardware was at work, so there are other ways
    can_retry: bool,
    /// The hardware took the stream without a word, so it will do that again
    no_picture: bool,
}

/// Open a video, on tablets in the given way, and directly with every decoder if the flag is set
fn open(
    url: &url::Url,
    settings: &VideoSettings,
    way: Option<(Way, bool)>,
) -> Result<Video, Failure> {
    //TODO: this code came from iced_video_player::Video::new and has been modified to stop the pipeline on error
    //TODO: remove unwraps and enable playback of files with only audio.
    gst::init().unwrap();

    // On tablets a decoder in hardware can write to the sink without anything in between, see `Entrance`. The
    // converters that playbin adds would copy its frames, so all of them are in the sink. Subtitles may stay apart from
    // the frames.
    let tablet = way.is_some();
    let (way, every_decoder) = way.unwrap_or((Way::Converted, false));
    let (mut flags, convert, caps) = if tablet {
        (
            " flags=video+audio+text+soft-volume+native-video",
            "deinterlace ! videoscale",
            if way == Way::Direct {
                SHARED_CAPS
            } else {
                TABLET_CAPS
            },
        )
    } else {
        (
            "",
            "videoscale",
            "video/x-raw,format=NV12,pixel-aspect-ratio=1/1",
        )
    };
    if settings.only_video {
        flags = " flags=video";
    }
    let pipeline = format!(
        "playbin uri=\"{}\"{}{flags} video-sink=\"{convert} ! videoconvert ! videoflip method=automatic ! appsink name=iced_video drop=true max-buffers=2 caps={caps}\"",
        url.as_str(),
        if settings.mute { " mute=true" } else { "" }
    );
    let pipeline = gst::parse::launch(pipeline.as_ref())
        .unwrap()
        .downcast::<gst::Pipeline>()
        .map_err(|_| iced_video_player::Error::Cast)
        .unwrap();
    let audio_filter = gst::ElementFactory::make("scaletempo")
        .build()
        .unwrap_or_else(|_| {
            log::warn!("scaletempo element not available; speed changes will affect pitch");
            gst::ElementFactory::make("identity").build().unwrap()
        });
    suppress_suspicious_audio_gaps(&audio_filter);
    pipeline.set_property("audio-filter", &audio_filter);
    let video_sink: gst::Element = pipeline.property("video-sink");
    let pad = video_sink.pads().first().cloned().unwrap();
    let ghost = pad.dynamic_cast::<gst::GhostPad>().unwrap();
    let bin = ghost
        .parent_element()
        .unwrap()
        .downcast::<gst::Bin>()
        .unwrap();
    let video_sink = bin.by_name("iced_video").unwrap();
    let video_sink = video_sink.downcast::<gst_app::AppSink>().unwrap();

    let entrance = video_sink
        .static_pad("sink")
        .and_then(|x| Entrance::new(ghost, x));
    let hardware = Arc::new(AtomicBool::new(false));
    let hardware_ref = Arc::clone(&hardware);
    pipeline.connect("element-setup", false, move |vals| {
        let Ok(elem) = vals[1].get::<gst::Element>() else {
            return None;
        };
        if tablet && is_video_decoder(&elem) {
            if elem.factory().is_some_and(|x| x.name().starts_with("v4l2")) {
                refuse_deep_colors(&elem);
            }
            // Another decoder may follow if the first one cannot open the stream
            let direct = way == Way::Direct && (connect_directly(&elem) || every_decoder);
            if direct
                || elem
                    .factory()
                    .is_some_and(|x| x.klass().contains("Hardware"))
            {
                hardware_ref.store(true, Ordering::SeqCst);
            }
            if let Some(entrance) = &entrance
                && let Err(err) = entrance.connect(direct)
            {
                log::warn!("failed to connect the video sink: {err}");
            }
        }
        if let Some(factory) = elem.factory()
            && factory.name() == "souphttpsrc"
        {
            elem.set_property(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64; rv:142.0) Gecko/20100101 Firefox/142.0",
            );
        }
        None
    });
    match Video::with_options(pipeline.clone(), video_sink, None, settings.options.clone()) {
        // The decoder took the stream, but there is still no picture. It may have named the size of one. From the network
        // that only means that the file comes slowly.
        Ok(video)
            if hardware.load(Ordering::SeqCst)
                && (!video.has_video() || url.scheme() == "file")
                && pipeline.state(gst::ClockTime::ZERO).0 == Ok(gst::StateChangeSuccess::Async) =>
        {
            log::warn!("the hardware gives no picture for {url}");
            Err(Failure {
                missing: Vec::new(),
                can_retry: true,
                no_picture: true,
            })
        }
        Ok(ok) => Ok(ok),
        Err(err) => {
            log::warn!("failed to open {}: {err}", url);
            // Handle codecs required before the file can play
            let mut missing = Vec::new();
            let mut can_retry = hardware.load(Ordering::SeqCst);
            while let Some(msg) = pipeline
                .bus()
                .unwrap()
                .pop_filtered(&[gst::MessageType::Element])
            {
                if let gst::MessageView::Element(element) = msg.view()
                    && gst_pbutils::MissingPluginMessage::is(element)
                {
                    can_retry = false;
                    missing.push(msg);
                    // Do one codec install at a time
                    break;
                }
            }
            pipeline.set_state(gst::State::Null).unwrap();
            Err(Failure {
                missing,
                can_retry,
                no_picture: false,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Entrance, is_deep, is_suspicious_audio_gap, refuse_deep_colors};
    use iced_video_player::{gst, gst::prelude::*};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    /// Whether a buffer passes the converters on its way to the sink. Only needs elements of the core of GStreamer.
    fn passes_converters(change: impl Fn(&Entrance)) -> bool {
        gst::init().unwrap();
        let bin = gst::parse::bin_from_description(
            "identity name=scale ! identity name=flip ! fakesink name=sink",
            true,
        )
        .unwrap();
        let seen = Arc::new(AtomicBool::new(false));
        let seen_ref = Arc::clone(&seen);
        let scale = bin.by_name("scale").unwrap().static_pad("sink").unwrap();
        scale.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            seen_ref.store(true, Ordering::SeqCst);
            gst::PadProbeReturn::Ok
        });
        let sink = bin.by_name("sink").unwrap().static_pad("sink").unwrap();
        let ghost = bin.static_pad("sink").unwrap().downcast().unwrap();
        change(&Entrance::new(ghost, sink).unwrap());

        let pipeline = gst::Pipeline::new();
        let source = gst::ElementFactory::make("fakesrc").build().unwrap();
        pipeline.add(&source).unwrap();
        pipeline.add(&bin).unwrap();
        source.link(&bin).unwrap();
        pipeline.set_state(gst::State::Paused).unwrap();
        // Ends when the first buffer is in the sink
        let arrived = pipeline.state(gst::ClockTime::from_seconds(5)).0;
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(arrived, Ok(gst::StateChangeSuccess::Success));
        seen.load(Ordering::SeqCst)
    }

    #[test]
    fn decoder_reaches_the_sink_directly() {
        assert!(!passes_converters(|x| x.connect(true).unwrap()));
    }

    #[test]
    fn another_decoder_gets_the_converters_back() {
        assert!(passes_converters(|x| x.connect(false).unwrap()));
        assert!(passes_converters(|x| {
            x.connect(true).unwrap();
            x.connect(true).unwrap();
            x.connect(false).unwrap();
        }));
    }

    #[test]
    fn streams_with_ten_bits_are_refused() {
        gst::init().unwrap();
        let caps = |x: &str| x.parse::<gst::Caps>().unwrap();
        let deep = [
            caps("video/x-h265,profile=main-10"),
            caps("video/x-h265,profile=main,bit-depth-luma=(uint)10"),
            caps("video/x-vp9,profile=(string)2,bit-depth-luma=(uint)10"),
        ];
        let usual = [
            caps("video/x-h265,profile=main,bit-depth-luma=(uint)8"),
            caps("video/x-h264,profile=high"),
        ];
        assert!(deep.iter().all(|x| is_deep(x)));
        assert!(!usual.iter().any(|x| is_deep(x)));

        let element = gst::ElementFactory::make("identity").build().unwrap();
        refuse_deep_colors(&element);
        let pad = element.static_pad("sink").unwrap();
        assert!(deep.iter().all(|x| !pad.query_accept_caps(x)));
        assert!(usual.iter().all(|x| pad.query_accept_caps(x)));
    }

    #[test]
    fn long_audio_gap_is_suspicious() {
        assert!(is_suspicious_audio_gap(Some(gst::ClockTime::SECOND)));
        assert!(is_suspicious_audio_gap(Some(gst::ClockTime::from_seconds(
            3
        ))));
    }

    #[test]
    fn short_or_unknown_audio_gap_is_preserved() {
        assert!(!is_suspicious_audio_gap(Some(
            gst::ClockTime::from_mseconds(999)
        )));
        assert!(!is_suspicious_audio_gap(None));
    }
}
