// SPDX-License-Identifier: GPL-3.0-only

//! Passes on what the pipeline reports, like the end of a file.
//!
//! The video widget could do that too, but only while its window is drawn. The compositor does not let hidden windows
//! draw, and music has to go on with the next song there.

use std::{
    future::ready,
    hash::{Hash, Hasher},
};

use cosmic::iced::{
    Subscription,
    futures::{Stream, StreamExt},
};
use iced_video_player::{BUS_MESSAGES, Video, gst};

use crate::Message;

struct Source {
    id: u64,
    bus: gst::Bus,
}

/// The number is enough to know a video.
impl Hash for Source {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

fn messages(source: &Source) -> impl Stream<Item = Message> + use<> {
    let id = source.id;
    // This also hands over what came before
    source
        .bus
        .stream_filtered(BUS_MESSAGES)
        // Tags are read when a file is opened. Some files report a new bitrate all the time, and each message draws the
        // window.
        .filter(|x| ready(x.type_() != gst::MessageType::Tag))
        .map(move |x| Message::Bus(id, x))
}

pub fn subscription(video: &Video) -> Subscription<Message> {
    let source = Source {
        id: video.id(),
        bus: video.bus(),
    };
    Subscription::run_with(source, messages)
}
