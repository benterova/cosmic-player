use iced_video_player::gst::prelude::*;
use iced_video_player::{Video, gst, gst_app, gst_pbutils};

use cosmic::action;
use cosmic::app::Task;
use cosmic::config::tablet_mode;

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
const TABLET_CAPS: &str = "\
    video/x-raw(memory:DMABuf,meta:GstVideoOverlayComposition),format=DMA_DRM,drm-format=NV12,pixel-aspect-ratio=1/1;\
    video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,pixel-aspect-ratio=1/1;\
    video/x-raw(meta:GstVideoOverlayComposition),format=NV12,pixel-aspect-ratio=1/1;\
    video/x-raw,format=NV12,pixel-aspect-ratio=1/1";

fn is_video_decoder(element: &gst::Element) -> bool {
    element.factory().is_some_and(|x| {
        let klass = x.klass();
        klass.contains("Decoder") && klass.contains("Video")
    })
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
}

pub fn new_video(
    url: &url::Url,
    settings: VideoSettings,
) -> Result<Video, cosmic::Task<cosmic::Action<super::Message>>> {
    //TODO: this code came from iced_video_player::Video::new and has been modified to stop the pipeline on error
    //TODO: remove unwraps and enable playback of files with only audio.
    gst::init().unwrap();

    // On tablets a decoder in hardware can write to the sink without anything in between, see `connect_directly`. The
    // converters that playbin adds would copy its frames, so all of them are in the sink. Subtitles may stay apart from
    // the frames.
    let tablet = tablet_mode();
    let (flags, convert, caps) = if tablet {
        (
            " flags=video+audio+text+soft-volume+native-video",
            "deinterlace ! videoscale",
            TABLET_CAPS,
        )
    } else {
        (
            "",
            "videoscale",
            "video/x-raw,format=NV12,pixel-aspect-ratio=1/1",
        )
    };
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
    let entrance = pad.dynamic_cast::<gst::GhostPad>().unwrap();
    let bin = entrance
        .parent_element()
        .unwrap()
        .downcast::<gst::Bin>()
        .unwrap();
    let video_sink = bin.by_name("iced_video").unwrap();
    let video_sink = video_sink.downcast::<gst_app::AppSink>().unwrap();

    let converters = entrance.target();
    let direct = video_sink.static_pad("sink");
    pipeline.connect("element-setup", false, move |vals| {
        let Ok(elem) = vals[1].get::<gst::Element>() else {
            return None;
        };
        if tablet && is_video_decoder(&elem) {
            // Another decoder may follow if the first one cannot open the stream
            let hardware = connect_directly(&elem);
            let target = if hardware { &direct } else { &converters };
            if let Err(err) = entrance.set_target(target.as_ref()) {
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
    match Video::from_gst_pipeline(pipeline.clone(), video_sink, None) {
        Ok(ok) => Ok(ok),
        Err(err) => {
            log::warn!("failed to open {}: {err}", url);
            // Handle codecs required before the file can play
            let mut commands = Vec::new();
            while let Some(msg) = pipeline
                .bus()
                .unwrap()
                .pop_filtered(&[gst::MessageType::Element])
            {
                if let gst::MessageView::Element(element) = msg.view()
                    && gst_pbutils::MissingPluginMessage::is(element)
                {
                    commands.push(Task::perform(
                        async { action::app(super::Message::MissingPlugin(msg)) },
                        |x| x,
                    ));
                    // Do one codec install at a time
                    break;
                }
            }
            pipeline.set_state(gst::State::Null).unwrap();
            Err(Task::batch(commands))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_suspicious_audio_gap;
    use iced_video_player::gst;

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
