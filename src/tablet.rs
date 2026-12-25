// SPDX-License-Identifier: GPL-3.0-only

//! The layout for touch screens: a small library, and a player with large controls and swipes. It is used while the
//! compositor is in tablet mode and shares the pipeline and all other state with the usual layout.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::{
    Apply, Element, action,
    app::Task,
    iced::{
        Alignment, Background, Border, Color, Length, Size,
        keyboard::{Key, Modifiers, key::Named},
        widget::stack,
        window,
    },
    theme, widget,
};
#[cfg(feature = "wayland")]
use iced_video_player::{Overlay, OverlaySlot};
use iced_video_player::{Video, VideoOptions, VideoPlayer};

use crate::{
    App, Message,
    config::RepeatState,
    fl,
    gestures::{Gesture, Side, gesture_area},
    levels::LevelControl,
    library::{self, Entry, Kind},
    video,
};

const TOUCH: f32 = 48.0;
const MARGIN: u16 = 24;
const GAP: u16 = 12;
/// How long the controls stay after the last touch
pub const CONTROLS_TIMEOUT: Duration = Duration::from_secs(4);
/// How long a message about a gesture stays
const HUD_TIME: Duration = Duration::from_millis(800);
/// Seconds that a swipe over the whole width moves
const SWIPE_SECONDS: f64 = 180.0;
/// While a finger moves the position, the video follows only this often
pub const SEEK_INTERVAL: Duration = Duration::from_millis(250);
/// The place in a file is saved this often, in case the battery runs empty
const SAVE_INTERVAL: Duration = Duration::from_secs(30);
const SPEEDS: [f64; 5] = [0.75, 1.0, 1.25, 1.5, 2.0];

#[derive(Clone, Debug)]
pub enum TabletMessage {
    /// There is a window, so there can be a place below it
    #[cfg(feature = "wayland")]
    AskOverlay,
    Back,
    /// The file played to its end
    Ended,
    Error(String),
    Folder(Option<PathBuf>),
    Gesture(Gesture),
    HardwareDecoding(bool),
    HudTimeout(u32),
    Listed(PathBuf, Result<Vec<Entry>, String>),
    /// A decoder that is not installed
    Missing(String),
    #[cfg(feature = "wayland")]
    Overlay(Option<Arc<Overlay>>),
    Play(PathBuf),
    Panel(bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hud {
    Brightness(f32),
    Volume(f32),
    Skip(f64),
    Seek(f64),
}

pub struct Tablet {
    /// The open folder and what is in it
    folder: Option<PathBuf>,
    entries: Option<Vec<Entry>>,
    places: Vec<Entry>,
    playlist: Vec<PathBuf>,
    error: Option<String>,
    missing: Option<String>,
    panel: bool,
    levels: Option<LevelControl>,
    hud: Option<Hud>,
    hud_count: u32,
    /// Where the swipe started: position in the video, brightness or volume
    swipe: Option<f64>,
    pub last_seek: Instant,
    last_save: Instant,
    /// The hardware failed with this file
    software: Option<url::Url>,
    /// The compositor should have turned this file, but could not show it
    not_turned: Option<url::Url>,
    decoder: Option<(String, bool)>,
    /// Shows videos below the window without copying their frames
    #[cfg(feature = "wayland")]
    overlay: OverlayState,
    /// Where each video finds the overlay, also one that is just being opened
    #[cfg(feature = "wayland")]
    overlay_slot: OverlaySlot,
    /// How the frames reached the screen, as last logged
    path: Option<String>,
}

#[cfg(feature = "wayland")]
#[derive(Default)]
enum OverlayState {
    /// Asked for so many times. The window may not be there yet.
    Asked(u8),
    Known,
    #[default]
    None,
}

impl Default for Tablet {
    fn default() -> Self {
        Self {
            folder: None,
            entries: None,
            places: Vec::new(),
            playlist: Vec::new(),
            error: None,
            missing: None,
            panel: false,
            levels: None,
            hud: None,
            hud_count: 0,
            swipe: None,
            last_seek: Instant::now(),
            last_save: Instant::now(),
            software: None,
            not_turned: None,
            decoder: None,
            #[cfg(feature = "wayland")]
            overlay: OverlayState::default(),
            #[cfg(feature = "wayland")]
            overlay_slot: OverlaySlot::default(),
            path: None,
        }
    }
}

/// The overlay must be gone before the window is. A file that is still being opened holds the slot, too.
#[cfg(feature = "wayland")]
impl Drop for Tablet {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.overlay_slot.lock() {
            slot.take();
        }
    }
}

impl Tablet {
    /// How the next video is shown
    #[cfg_attr(not(feature = "wayland"), allow(unused_variables))]
    pub fn options(&self, url: &url::Url) -> VideoOptions {
        VideoOptions {
            // Without an overlay there is no need to wait for one
            #[cfg(feature = "wayland")]
            turn: self.not_turned.as_ref() != Some(url)
                && (!matches!(self.overlay, OverlayState::Known)
                    || self.overlay_slot.lock().is_ok_and(|x| x.is_some())),
            #[cfg(feature = "wayland")]
            overlay: Arc::clone(&self.overlay_slot),
        }
    }
}

/// The gesture from the edge arrives as Alt+Left
pub fn is_back(key: &Key, modifiers: Modifiers) -> bool {
    match key {
        Key::Named(Named::ArrowLeft) => modifiers == Modifiers::ALT,
        Key::Named(Named::BrowserBack) => true,
        _ => false,
    }
}

/// `1:02:03`, or `2:03` below an hour
fn format_time(seconds: f64) -> String {
    let time = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (time / 3600, time / 60 % 60, time % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Space at both sides of the message about a gesture, and the length of its bar. Everything has to fit in half a screen.
fn hud_sizes(hud: Hud, width: f32) -> (f32, f32) {
    let side = match hud {
        // At the side that was tapped
        Hud::Skip(_) if width < 600.0 => 24.0,
        Hud::Skip(_) => 96.0,
        _ => ((width - 340.0) / 2.0).clamp(12.0, 96.0),
    };
    (side, (width - 190.0).clamp(100.0, 180.0))
}

/// The file `step` places after `current`
fn neighbor<'a>(playlist: &'a [PathBuf], current: &Path, step: isize) -> Option<&'a PathBuf> {
    let i = playlist.iter().position(|x| x == current)?;
    playlist.get(i.checked_add_signed(step)?)
}

fn file_name(path: &Path) -> String {
    path.file_stem()
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl App {
    fn current_path(&self) -> Option<PathBuf> {
        self.flags.url_opt.as_ref()?.to_file_path().ok()
    }

    /// Prepare the library, or leave it
    pub fn tablet_start(&mut self) {
        self.core.window.show_headerbar = false;
        // The library draws its own background, and videos are below the window
        self.core.window.content_container = false;
        // Frosted windows blur what is below them, and that is the video. All kinds have to go: with only some of them,
        // a change of the theme turns the effect on for the window again.
        self.core.set_auto_blur(Default::default());
        self.core.nav_bar_set_toggled(false);
        self.tablet.places = library::places();
    }

    /// Before a file is opened. Returns whether the decoder should be hardware.
    pub fn tablet_before_load(&mut self) -> bool {
        if self.tablet.levels.is_none() {
            self.tablet.levels = Some(LevelControl::new());
        }
        if let Some(levels) = &self.tablet.levels {
            levels.refresh();
        }
        self.tablet.error = None;
        self.tablet.missing = None;
        self.tablet.panel = false;
        if let Some(path) = self.current_path()
            && !self.tablet.playlist.contains(&path)
        {
            self.tablet.playlist = library::playlist(&path);
        }
        let software = self.tablet.software == self.flags.url_opt;
        self.flags.config.hardware_decoding && !software
    }

    /// After a file was opened: go on where it stopped, and use the whole screen
    pub fn tablet_loaded(&mut self) -> Task<Message> {
        let position = self
            .flags
            .url_opt
            .as_ref()
            .and_then(|x| library::resume_at(&self.flags.config_state.seen, x));
        self.tablet.last_save = Instant::now();
        self.tablet.decoder = self
            .video_opt
            .as_ref()
            .and_then(|x| video::video_decoder(&x.pipeline()));
        self.tablet.path = None;
        if let (Some(position), Some(video)) = (position, &mut self.video_opt) {
            self.position = position;
            if let Err(err) = video.seek(Duration::from_secs_f64(position), false) {
                log::warn!("failed to resume: {err}");
            }
            self.jumped();
        }
        self.update_controls(true);
        self.set_fullscreen(true)
    }

    pub fn tablet_load_failed(&mut self) -> Task<Message> {
        let name = self.current_path().map(|x| file_name(&x));
        self.tablet.error = Some(fl!("cannot-play", name = name.unwrap_or_default()));
        self.set_fullscreen(false)
    }

    fn set_fullscreen(&mut self, fullscreen: bool) -> Task<Message> {
        if self.fullscreen == fullscreen {
            return Task::none();
        }
        self.fullscreen = fullscreen;
        let Some(id) = self.core.main_window_id() else {
            return Task::none();
        };
        window::set_mode(
            id,
            if fullscreen {
                window::Mode::Fullscreen
            } else {
                window::Mode::Windowed
            },
        )
    }

    /// Keep the place in the current file
    pub fn remember_position(&mut self) {
        let Some(url) = self.flags.url_opt.clone() else {
            return;
        };
        if self.video_opt.is_none() {
            return;
        }
        self.tablet.last_save = Instant::now();
        let mut seen = std::mem::take(&mut self.flags.config_state.seen);
        let before = seen.front().cloned();
        library::remember(&mut seen, &url, self.position, self.duration);
        let changed = seen.front() != before.as_ref();
        self.flags.config_state.seen = seen;
        if changed {
            self.save_config_state();
        }
    }

    /// Called with each reported frame
    pub fn tablet_progress(&mut self) -> Task<Message> {
        if self.tablet.last_save.elapsed() > SAVE_INTERVAL {
            self.remember_position();
        }
        let Some(video) = self.video_opt.as_ref().filter(|x| x.has_video()) else {
            return Task::none();
        };
        if video.turn_failed() {
            log::warn!(
                "the compositor cannot turn this video: {:?}",
                video.copy_reason()
            );
            self.tablet.not_turned = self.flags.url_opt.clone();
            self.remember_position();
            return self.load();
        }
        let path = match video.copy_reason() {
            Some(reason) => format!("copy ({reason})"),
            None => "dmabuf".into(),
        };
        if self.tablet.path.as_ref() != Some(&path) {
            if let Some((name, hardware)) = &self.tablet.decoder {
                log::info!("decoding with {name}, hardware: {hardware}, path: {path}");
            }
            self.tablet.path = Some(path);
        }
        // Usually it is there since the window is
        #[cfg(feature = "wayland")]
        return self.ask_overlay();
        #[cfg(not(feature = "wayland"))]
        Task::none()
    }

    #[cfg(feature = "wayland")]
    fn ask_overlay(&mut self) -> Task<Message> {
        let asked = match self.tablet.overlay {
            OverlayState::Known => return Task::none(),
            OverlayState::Asked(times) => times,
            OverlayState::None => 0,
        };
        let Some(id) = self.core.main_window_id().filter(|_| asked < 5) else {
            return Task::none();
        };
        self.tablet.overlay = OverlayState::Asked(asked + 1);
        window::run(id, |x| {
            let copy = std::env::var("PLAYER_VIDEO_PATH").is_ok_and(|x| x == "copy");
            let overlay = if copy { None } else { Overlay::new(x) };
            action::app(Message::Tablet(TabletMessage::Overlay(
                overlay.map(Arc::new),
            )))
        })
    }

    /// Whether the video is below the window now
    fn overlaid(&self) -> bool {
        self.video_opt.as_ref().is_some_and(Video::overlaid)
    }

    pub fn tablet_style(&self) -> Option<cosmic::iced::theme::Style> {
        if !cosmic::config::tablet_mode() || !self.overlaid() {
            return None;
        }
        Some(cosmic::iced::theme::Style {
            background_color: Color::TRANSPARENT,
            text_color: Color::WHITE,
            icon_color: Color::WHITE,
        })
    }

    /// Play the next or the previous file of the folder. At the end the library comes back.
    pub fn tablet_step(&mut self, step: isize) -> Task<Message> {
        if step < 0 && self.position > 5.0 {
            return self.seek_to(0.0, true);
        }
        let next = self
            .current_path()
            .and_then(|x| neighbor(&self.tablet.playlist, &x, step).cloned());
        match next {
            Some(path) => self.update_tablet(TabletMessage::Play(path)),
            None if step < 0 => self.seek_to(0.0, true),
            None => self.tablet_close(),
        }
    }

    /// Play files that were opened together
    pub fn tablet_play_all(&mut self, files: Vec<PathBuf>) -> Task<Message> {
        let Some(first) = files.first().cloned() else {
            return Task::none();
        };
        self.tablet.playlist = files;
        self.update_tablet(TabletMessage::Play(first))
    }

    fn tablet_close(&mut self) -> Task<Message> {
        self.close();
        self.update_mpris_state();
        self.tablet.hud = None;
        self.tablet.playlist.clear();
        self.set_fullscreen(false)
    }

    fn seek_to(&mut self, position: f64, accurate: bool) -> Task<Message> {
        self.position = position.clamp(0.0, self.duration);
        self.tablet.last_seek = Instant::now();
        let target = Duration::try_from_secs_f64(self.position).unwrap_or_default();
        if let Some(video) = &mut self.video_opt
            && let Err(err) = video.seek(target, accurate)
        {
            log::warn!("failed to seek: {err}");
        }
        self.jumped();
        Task::none()
    }

    fn show_hud(&mut self, hud: Hud) -> Task<Message> {
        self.tablet.hud = Some(hud);
        self.tablet.hud_count = self.tablet.hud_count.wrapping_add(1);
        Task::none()
    }

    fn hide_hud_later(&self) -> Task<Message> {
        let count = self.tablet.hud_count;
        Task::future(async move {
            tokio::time::sleep(HUD_TIME).await;
            action::app(Message::Tablet(TabletMessage::HudTimeout(count)))
        })
    }

    pub fn update_tablet(&mut self, message: TabletMessage) -> Task<Message> {
        match message {
            TabletMessage::Back => {
                if self.tablet.panel {
                    self.tablet.panel = false;
                } else if self.video_opt.is_some() || self.jobs.is_open() {
                    return self.tablet_close();
                } else if let Some(folder) = &self.tablet.folder {
                    let is_place = self.tablet.places.iter().any(|x| x.path == *folder);
                    let parent = folder.parent().map(Path::to_path_buf);
                    return self.update_tablet(TabletMessage::Folder(
                        parent.filter(|x| !is_place && x.is_dir() && x.parent().is_some()),
                    ));
                }
            }
            TabletMessage::Ended => {
                self.position = self.duration;
                return self.update_message(Message::PlayNext);
            }
            TabletMessage::Missing(name) => {
                log::warn!("missing plugin: {name}");
                self.tablet.missing = Some(name);
            }
            TabletMessage::Error(err) => {
                let hardware = self.tablet.decoder.as_ref().is_some_and(|x| x.1);
                if hardware && self.tablet.software != self.flags.url_opt {
                    log::warn!("{err}: trying again without the hardware");
                    self.tablet.software = self.flags.url_opt.clone();
                    self.remember_position();
                    return self.load();
                }
                self.close();
                self.update_mpris_state();
                return self.tablet_load_failed();
            }
            TabletMessage::Folder(folder) => {
                self.tablet.folder = folder.clone();
                self.tablet.entries = None;
                self.tablet.error = None;
                let Some(folder) = folder else {
                    self.tablet.places = library::places();
                    return Task::none();
                };
                // Memory cards take their time
                return Task::future(async move {
                    let path = folder.clone();
                    let list = tokio::task::spawn_blocking(move || library::list(&path))
                        .await
                        .map_err(|x| x.to_string())
                        .and_then(|x| x.map_err(|x| x.to_string()));
                    action::app(Message::Tablet(TabletMessage::Listed(folder, list)))
                });
            }
            TabletMessage::Listed(folder, list) => {
                if self.tablet.folder.as_ref() == Some(&folder) {
                    match list {
                        Ok(entries) => self.tablet.entries = Some(entries),
                        Err(err) => {
                            self.tablet.entries = Some(Vec::new());
                            self.tablet.error = Some(err);
                        }
                    }
                }
            }
            TabletMessage::Play(path) => {
                if let Ok(url) = url::Url::from_file_path(&path) {
                    return self.update_message(Message::FileLoad(url));
                }
            }
            TabletMessage::Panel(open) => {
                self.tablet.panel = open;
                self.update_controls(true);
            }
            TabletMessage::HardwareDecoding(on) => {
                self.flags.config.hardware_decoding = on;
                self.tablet.software = None;
                self.save_config();
                self.remember_position();
                return self.load();
            }
            #[cfg(feature = "wayland")]
            TabletMessage::AskOverlay if cosmic::config::tablet_mode() => {
                return self.ask_overlay();
            }
            #[cfg(feature = "wayland")]
            TabletMessage::AskOverlay => {}
            #[cfg(feature = "wayland")]
            TabletMessage::Overlay(overlay) => {
                if let Ok(mut slot) = self.tablet.overlay_slot.lock() {
                    // An answer that comes twice must not replace one that is in use
                    if slot.is_none() {
                        *slot = overlay;
                    }
                }
                self.tablet.overlay = OverlayState::Known;
            }
            TabletMessage::HudTimeout(count) => {
                if count == self.tablet.hud_count {
                    self.tablet.hud = None;
                }
            }
            TabletMessage::Gesture(gesture) => return self.gesture(gesture),
        }
        Task::none()
    }

    fn gesture(&mut self, gesture: Gesture) -> Task<Message> {
        match gesture {
            Gesture::Down => {
                if let Some(levels) = &self.tablet.levels {
                    levels.refresh();
                }
            }
            Gesture::Tap => {
                if self.tablet.panel {
                    self.tablet.panel = false;
                } else if self.controls && self.video_opt.as_ref().is_some_and(Video::has_video) {
                    self.controls = false;
                } else {
                    self.update_controls(true);
                }
            }
            Gesture::Skip(side) => {
                let step = if side == Side::Left { -10.0 } else { 10.0 };
                // Taps in a row add up
                let sum = match self.tablet.hud {
                    Some(Hud::Skip(before)) if before * step > 0.0 => before + step,
                    _ => step,
                };
                let _ = self.seek_to(self.position + step, false);
                let _ = self.show_hud(Hud::Skip(sum));
                return self.hide_hud_later();
            }
            Gesture::Horizontal(part) => {
                let start = *self.tablet.swipe.get_or_insert(self.position);
                self.dragging = true;
                self.position = (start + f64::from(part) * SWIPE_SECONDS).clamp(0.0, self.duration);
                return self.show_hud(Hud::Seek(self.position - start));
            }
            Gesture::Vertical(side, part) => {
                let Some(control) = &self.tablet.levels else {
                    return Task::none();
                };
                let levels = control.get();
                let level = match side {
                    Side::Left => levels.brightness,
                    Side::Right => levels.volume,
                };
                let Some(level) = level else {
                    return Task::none();
                };
                let start = *self.tablet.swipe.get_or_insert(level.into()) as f32;
                // Most of the height is enough for the whole range
                let value = (start + part * 1.4).clamp(0.0, 1.0);
                let hud = match side {
                    Side::Left => {
                        control.set_brightness(value);
                        Hud::Brightness(value)
                    }
                    Side::Right => {
                        control.set_volume(value);
                        Hud::Volume(value)
                    }
                };
                return self.show_hud(hud);
            }
            Gesture::End | Gesture::Cancel => {
                let start = self.tablet.swipe.take();
                if let Some(Hud::Seek(_)) = self.tablet.hud {
                    self.dragging = false;
                    let target = match (gesture, start) {
                        (Gesture::Cancel, Some(start)) => start,
                        _ => self.position,
                    };
                    let _ = self.seek_to(target, true);
                }
                return self.hide_hud_later();
            }
        }
        Task::none()
    }

    pub fn tablet_view(&self) -> Element<'_, Message> {
        widget::responsive(move |size| match &self.video_opt {
            Some(video) => self.player(video, size),
            None if self.jobs.is_open() => self.opening(),
            None => widget::container(self.library(size))
                .width(Length::Fill)
                .height(Length::Fill)
                .class(theme::Container::custom(|theme| widget::container::Style {
                    background: Some(Background::Color(
                        theme.cosmic().background(theme.transparent).base.into(),
                    )),
                    ..Default::default()
                }))
                .into(),
        })
        .into()
    }

    /// While a file is opened
    fn opening(&self) -> Element<'_, Message> {
        widget::container(self.top_row(None))
            .padding([12, MARGIN])
            .width(Length::Fill)
            .height(Length::Fill)
            .class(theme::Container::custom(|_| widget::container::Style {
                background: Some(Background::Color(Color::BLACK)),
                text_color: Some(Color::WHITE),
                icon_color: Some(Color::WHITE),
                ..Default::default()
            }))
            .into()
    }

    /// The way back, the name of the file, and what is given
    fn top_row<'a>(&'a self, end: Option<Element<'a, Message>>) -> Element<'a, Message> {
        let name = self.current_path().map(|x| file_name(&x));
        widget::row::with_capacity(3)
            .spacing(GAP)
            .align_y(Alignment::Center)
            .push(overlay_button(
                "go-previous-symbolic",
                24,
                TOUCH,
                Some(Message::Tablet(TabletMessage::Back)),
            ))
            .push(
                widget::text::title4(name.unwrap_or_default())
                    .width(Length::Fill)
                    .wrapping(cosmic::iced::core::text::Wrapping::None),
            )
            .push_maybe(end)
            .into()
    }

    fn player<'a>(&'a self, video: &'a Video, size: Size) -> Element<'a, Message> {
        let has_video = video.has_video();
        let overlaid = video.overlaid();
        let interval = if self.ab_repeat.is_some() {
            Duration::ZERO
        } else {
            Duration::from_millis(250)
        };
        let picture = VideoPlayer::new(video)
            .mouse_hidden(!self.controls)
            .alone(!self.controls && !self.tablet.panel && self.tablet.hud.is_none())
            .on_new_frame(Message::NewFrame)
            .new_frame_interval(interval)
            .width(Length::Fill)
            .height(Length::Fill);
        let mut layers: Vec<Element<'_, Message>> = vec![
            picture.into(),
            gesture_area(|x| Message::Tablet(TabletMessage::Gesture(x))).into(),
        ];
        if !has_video {
            layers.insert(1, self.cover(size));
        }
        if self.tablet.panel {
            layers.push(self.panel(size));
        } else if self.controls || !has_video {
            layers.push(self.controls_layer(video));
        }
        if let Some(hud) = self.tablet.hud {
            layers.push(self.hud(hud, size));
        }
        widget::container(stack(layers).width(Length::Fill).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .class(theme::Container::custom(move |_| {
                widget::container::Style {
                    background: (!overlaid).then_some(Background::Color(Color::BLACK)),
                    text_color: Some(Color::WHITE),
                    icon_color: Some(Color::WHITE),
                    ..Default::default()
                }
            }))
            .into()
    }

    /// For music: cover, title and artist
    fn cover(&self, size: Size) -> Element<'_, Message> {
        let side = (size.width.min(size.height) * 0.42).min(420.0);
        let cover: Element<'_, Message> = match &self.album_art_opt {
            Some(art) => widget::image(widget::image::Handle::from_path(art.path()))
                .width(side)
                .height(side)
                .border_radius([16.0; 4])
                .into(),
            None => widget::icon::from_name("audio-x-generic-symbolic")
                .size((side * 0.6) as u16)
                .into(),
        };
        let title = if self.mpris_meta.title.is_empty() {
            self.current_path()
                .map(|x| file_name(&x))
                .unwrap_or_default()
        } else {
            self.mpris_meta.title.clone()
        };
        let mut column = widget::column::with_capacity(4)
            .spacing(8)
            .align_x(Alignment::Center)
            .push(cover)
            .push(widget::space::vertical().height(8))
            .push(widget::text::title3(title));
        if !self.mpris_meta.artists.is_empty() {
            column = column.push(widget::text::body(self.mpris_meta.artists.join(", ")));
        }
        // Above the controls, which are at the bottom for music
        widget::container(column)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .padding([0, MARGIN, 190, MARGIN])
            .into()
    }

    fn controls_layer(&self, video: &Video) -> Element<'_, Message> {
        let has_video = video.has_video();
        let path = self.current_path();
        let has_next = path
            .as_ref()
            .is_some_and(|x| neighbor(&self.tablet.playlist, x, 1).is_some());
        let top = self.top_row(Some(overlay_button(
            "view-more-symbolic",
            24,
            TOUCH,
            Some(Message::Tablet(TabletMessage::Panel(true))),
        )));
        let buttons = widget::row::with_capacity(3)
            .spacing(40)
            .align_y(Alignment::Center)
            .push(overlay_button(
                "media-skip-backward-symbolic",
                28,
                64.0,
                Some(Message::PlayPrev),
            ))
            .push(overlay_button(
                if video.paused() {
                    "media-playback-start-symbolic"
                } else {
                    "media-playback-pause-symbolic"
                },
                44,
                88.0,
                Some(Message::PlayPause),
            ))
            .push(overlay_button(
                "media-skip-forward-symbolic",
                28,
                64.0,
                has_next.then_some(Message::PlayNext),
            ));
        let bar = widget::row::with_capacity(3)
            .spacing(16)
            .align_y(Alignment::Center)
            .push(time(self.position))
            .push(
                widget::Slider::new(0.0..=self.duration.max(0.1), self.position, Message::Seek)
                    .step(0.1)
                    .height(TOUCH)
                    .class(seek_bar())
                    .on_release(Message::SeekRelease),
            )
            .push(time(self.duration));

        let mut column = widget::column::with_capacity(3).push(
            widget::container(top)
                .padding([12, MARGIN])
                .class(scrim(true)),
        );
        let bottom = if has_video {
            column = column.push(
                widget::container(buttons)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            );
            widget::container(bar)
        } else {
            column = column.push(widget::space::vertical());
            widget::container(
                widget::column::with_capacity(2)
                    .spacing(GAP)
                    .align_x(Alignment::Center)
                    .push(bar)
                    .push(buttons),
            )
        };
        // The compositor keeps the lowest edge for its own gestures
        column
            .push(
                bottom
                    .width(Length::Fill)
                    .padding([GAP, MARGIN + 8, 32, MARGIN + 8])
                    .class(scrim(false)),
            )
            .into()
    }

    fn hud(&self, hud: Hud, size: Size) -> Element<'_, Message> {
        let (side, bar) = hud_sizes(hud, size.width);
        let level = |name: &'static str, value: f32| {
            widget::row::with_capacity(3)
                .spacing(16)
                .align_y(Alignment::Center)
                .push(widget::icon::from_name(name).size(24))
                .push(
                    widget::progress_bar::determinate_linear(value)
                        .width(bar)
                        .bar_color(Color::WHITE)
                        .track_color(Color::from_rgb(0.4, 0.4, 0.4)),
                )
                .push(widget::text::heading(format!("{:.0} %", value * 100.0)))
        };
        let row = match hud {
            Hud::Brightness(value) => level("display-brightness-symbolic", value),
            Hud::Volume(value) if value <= 0.0 => level("audio-volume-muted-symbolic", value),
            Hud::Volume(value) => level("audio-volume-high-symbolic", value),
            Hud::Skip(seconds) => widget::row::with_capacity(1).push(widget::text::title4(fl!(
                "skip-seconds",
                seconds = format!("{seconds:+.0}")
            ))),
            Hud::Seek(by) => widget::row::with_capacity(2)
                .spacing(16)
                .align_y(Alignment::Center)
                .push(widget::text::title3(format_time(self.position)))
                .push(widget::text::body(format!(
                    "{}{}",
                    if by < 0.0 { "−" } else { "+" },
                    format_time(by.abs())
                ))),
        };
        // A skip shows on the side that was tapped
        let align = match hud {
            Hud::Skip(x) if x < 0.0 => Alignment::Start,
            Hud::Skip(_) => Alignment::End,
            _ => Alignment::Center,
        };
        let middle = matches!(hud, Hud::Skip(_));
        widget::container(row)
            .padding([14, 24])
            .class(theme::Container::custom(|_| widget::container::Style {
                background: Some(Background::Color(Color::from_rgba(0.12, 0.12, 0.12, 0.85))),
                text_color: Some(Color::WHITE),
                icon_color: Some(Color::WHITE),
                border: Border {
                    radius: 28.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }))
            .apply(widget::container)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(align)
            .align_y(if middle {
                Alignment::Center
            } else {
                Alignment::Start
            })
            .padding([88.0, side])
            .into()
    }

    /// Audio track, subtitles, speed and decoder
    fn panel(&self, size: Size) -> Element<'_, Message> {
        let mut column = widget::column::with_capacity(16).spacing(4);
        if let Some(name) = &self.tablet.missing {
            column = column.push(widget::text::body(fl!(
                "missing-decoder",
                name = name.as_str()
            )));
        }
        if self.audio_codes.len() > 1 {
            column = column.push(section(fl!("audio")));
            for (i, name) in self.audio_codes.iter().enumerate() {
                column = column.push(choice(
                    name,
                    usize::try_from(self.current_audio) == Ok(i),
                    Message::AudioCode(i),
                ));
            }
        }
        if self.text_codes.len() > 1 {
            column = column.push(section(fl!("subtitles")));
            for (i, code) in self.text_codes.iter().enumerate() {
                column = column.push(choice(
                    &code.name,
                    code.id == self.current_text,
                    Message::TextCode(i),
                ));
            }
        }
        column = column.push(section(fl!("speed"))).push(
            widget::row::with_children(
                SPEEDS
                    .iter()
                    .map(|&speed| {
                        let active = (self.playback_speed - speed).abs() < 0.01;
                        widget::text::body(format!("{speed}×"))
                            .apply(widget::container)
                            .center(Length::Fill)
                            .apply(widget::button::custom)
                            .width(Length::Fill)
                            .height(TOUCH)
                            .padding(0)
                            .class(if active {
                                theme::Button::Suggested
                            } else {
                                theme::Button::Standard
                            })
                            .on_press(Message::PlaybackSpeed(speed))
                            .into()
                    })
                    .collect::<Vec<_>>(),
            )
            .spacing(6),
        );
        let repeat = self.flags.config_state.player_state.repeat == RepeatState::Track;
        column = column
            .push(section(fl!("playback")))
            .push(switch(fl!("repeat-track"), None, repeat, |on| {
                Message::RepeatToggled(if on {
                    RepeatState::Track
                } else {
                    RepeatState::Disabled
                })
            }))
            .push(switch(
                fl!("hardware-decoding"),
                self.tablet.decoder.as_ref().map(|x| x.0.clone()),
                self.flags.config.hardware_decoding,
                |on| Message::Tablet(TabletMessage::HardwareDecoding(on)),
            ));
        let sheet = widget::container(
            column
                .padding([16, 20, 40, 20])
                .apply(widget::scrollable)
                .height(Length::Fill),
        )
        .width((size.width * 0.9).min(380.0))
        .height(Length::Fill)
        .class(theme::Container::custom(|theme| {
            let cosmic = theme.cosmic();
            widget::container::Style {
                background: Some(Background::Color(cosmic.bg_color().into())),
                text_color: Some(cosmic.on_bg_color().into()),
                icon_color: Some(cosmic.on_bg_color().into()),
                ..Default::default()
            }
        }));
        widget::row::with_capacity(2)
            .push(widget::space::horizontal())
            .push(sheet)
            .into()
    }

    fn library(&self, size: Size) -> Element<'_, Message> {
        let columns = if size.width >= 1000.0 { 2 } else { 1 };
        let mut header = widget::row::with_capacity(4)
            .spacing(GAP)
            .align_y(Alignment::Center);
        let title = match &self.tablet.folder {
            Some(folder) => {
                header = header.push(
                    widget::icon::from_name("go-previous-symbolic")
                        .size(24)
                        .apply(widget::container)
                        .center(TOUCH)
                        .apply(widget::button::custom)
                        .padding(0)
                        .class(theme::Button::Icon)
                        .on_press(Message::Tablet(TabletMessage::Back)),
                );
                folder
                    .file_name()
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or_default()
            }
            None => fl!("player"),
        };
        header = header.push(widget::text::title2(title).width(Length::Fill));
        if self.tablet.folder.is_none() {
            header = header.push(
                widget::text::heading(fl!("open-file"))
                    .apply(widget::container)
                    .center_y(Length::Fill)
                    .apply(widget::button::custom)
                    .height(TOUCH)
                    .padding([0, 24])
                    .class(theme::Button::Standard)
                    .on_press(Message::FileOpen),
            );
        }
        let mut column = widget::column::with_capacity(6).spacing(GAP);
        if let Some(err) = &self.tablet.error {
            column = column.push(
                widget::text::body(err)
                    .apply(widget::container)
                    .padding(16)
                    .width(Length::Fill)
                    .class(theme::Container::Card),
            );
        }
        if self.tablet.folder.is_some() {
            match &self.tablet.entries {
                None => {}
                Some(entries) if entries.is_empty() => {
                    column = column.push(widget::text::body(fl!("empty-folder")));
                }
                Some(entries) => column = column.push(self.entries(entries, columns)),
            }
        } else {
            let recent: Vec<Element<'_, Message>> = self
                .flags
                .config_state
                .seen
                .iter()
                .filter(|x| !x.is_finished())
                .filter_map(|x| x.url.to_file_path().ok())
                .filter_map(|path| Some((library::media_kind(&path)?, path)))
                .take(6)
                .map(|(kind, path)| self.entry(kind, file_name(&path), path))
                .collect();
            if !recent.is_empty() {
                column = column
                    .push(widget::text::title4(fl!("continue")))
                    .push(grid(recent, columns))
                    .push(widget::space::vertical().height(8));
            }
            column = column.push(widget::text::title4(fl!("folders")));
            column = if self.tablet.places.is_empty() {
                column.push(widget::text::body(fl!("no-folders")))
            } else {
                column.push(self.entries(&self.tablet.places, columns))
            };
        }
        widget::column::with_capacity(2)
            .push(
                widget::container(header.height(72))
                    .padding([4, MARGIN])
                    .width(Length::Fill),
            )
            .push(
                column
                    .padding([4, MARGIN, 40, MARGIN])
                    .width(Length::Fill)
                    .apply(widget::scrollable)
                    .height(Length::Fill),
            )
            .into()
    }

    fn entries<'a>(&'a self, entries: &'a [Entry], columns: usize) -> Element<'a, Message> {
        let rows = entries.iter().map(|x| {
            let name = match x.kind {
                Kind::Folder => x.name.clone(),
                _ => file_name(&x.path),
            };
            self.entry(x.kind, name, x.path.clone())
        });
        grid(rows.collect(), columns)
    }

    fn entry(&self, kind: Kind, name: String, path: PathBuf) -> Element<'_, Message> {
        let icon = match kind {
            Kind::Folder => "folder-symbolic",
            Kind::Video => "video-x-generic-symbolic",
            Kind::Audio => "audio-x-generic-symbolic",
        };
        let mut text = widget::column::with_capacity(2)
            .spacing(6)
            .width(Length::Fill)
            .push(
                widget::text::heading(name).ellipsize(cosmic::iced::core::text::Ellipsize::End(
                    cosmic::iced::core::text::EllipsizeHeightLimit::Lines(2),
                )),
            );
        let seen = url::Url::from_file_path(&path)
            .ok()
            .and_then(|url| self.flags.config_state.seen.iter().find(|x| x.url == url));
        if let Some(seen) = seen {
            let state = if seen.is_finished() {
                fl!("watched")
            } else {
                fl!(
                    "time-left",
                    time = format_time(f64::from(seen.duration - seen.position.min(seen.duration)))
                )
            };
            text = text.push(
                widget::row::with_capacity(2)
                    .spacing(GAP)
                    .align_y(Alignment::Center)
                    .push(progress(
                        if seen.is_finished() { 1.0 } else { seen.part() },
                        120.0,
                    ))
                    .push(widget::text::caption(state)),
            );
        }
        widget::row::with_capacity(2)
            .spacing(16)
            .align_y(Alignment::Center)
            .push(widget::icon::from_name(icon).size(28))
            .push(text)
            .apply(widget::container)
            .center_y(Length::Fill)
            .apply(widget::button::custom)
            .width(Length::Fill)
            .height(76)
            .padding([8, 20])
            .class(card())
            .on_press(Message::Tablet(if kind == Kind::Folder {
                TabletMessage::Folder(Some(path))
            } else {
                TabletMessage::Play(path)
            }))
            .into()
    }
}

/// Elements in rows of `columns`, all with the same width
fn grid(elements: Vec<Element<'_, Message>>, columns: usize) -> Element<'_, Message> {
    let mut column = widget::column::with_capacity(elements.len() / columns + 1).spacing(GAP);
    let mut elements = elements.into_iter().peekable();
    while elements.peek().is_some() {
        let mut row = widget::row::with_capacity(columns).spacing(GAP);
        for _ in 0..columns {
            row = row.push(
                elements
                    .next()
                    .unwrap_or_else(|| widget::space::horizontal().into()),
            );
        }
        column = column.push(row);
    }
    column.into()
}

fn card() -> theme::Button {
    let style = |theme: &cosmic::Theme, pressed: bool, hovered: bool| {
        let cosmic = theme.cosmic();
        let component = &cosmic.background(false).component;
        let mut style = widget::button::Style::new();
        style.border_radius = cosmic.radius_m().into();
        style.background = Some(Background::Color(
            if pressed {
                component.pressed
            } else if hovered {
                component.hover
            } else {
                component.base
            }
            .into(),
        ));
        style.text_color = Some(component.on.into());
        style.icon_color = Some(component.on.into());
        style
    };
    theme::Button::Custom {
        active: Box::new(move |_, theme| style(theme, false, false)),
        disabled: Box::new(move |theme| style(theme, false, false)),
        hovered: Box::new(move |_, theme| style(theme, false, true)),
        pressed: Box::new(move |_, theme| style(theme, true, true)),
    }
}

/// A white symbol on the video
fn overlay_button<'a>(
    name: &'static str,
    icon: u16,
    size: f32,
    message: Option<Message>,
) -> Element<'a, Message> {
    let style = |alpha: f32, symbol: f32| {
        let mut style = widget::button::Style::new();
        let white = Color::from_rgba(1.0, 1.0, 1.0, symbol);
        style.background = Some(Background::Color(Color::from_rgba(0.2, 0.2, 0.2, alpha)));
        style.border_radius = 100.0.into();
        style.icon_color = Some(white);
        style.text_color = Some(white);
        style
    };
    widget::icon::from_name(name)
        .size(icon)
        .apply(widget::container)
        .center(size)
        .apply(widget::button::custom)
        .padding(0)
        .class(theme::Button::Custom {
            active: Box::new(move |_, _| style(0.65, 1.0)),
            disabled: Box::new(move |_| style(0.4, 0.4)),
            hovered: Box::new(move |_, _| style(0.75, 1.0)),
            pressed: Box::new(move |_, _| {
                let mut style = style(1.0, 1.0);
                style.background = Some(Background::Color(Color::from_rgb(0.5, 0.5, 0.5)));
                style
            }),
        })
        .on_press_maybe(message)
        .into()
}

/// Darkens the video below the controls, from the edge inwards
fn scrim(top: bool) -> theme::Container<'static> {
    use cosmic::iced::{Degrees, gradient::Linear};
    theme::Container::custom(move |_| {
        let dark = Color::from_rgba(0.0, 0.0, 0.0, 0.9);
        let (start, end) = if top {
            (dark, Color::TRANSPARENT)
        } else {
            (Color::TRANSPARENT, dark)
        };
        widget::container::Style {
            background: Some(Background::Gradient(
                Linear::new(Degrees(180.0))
                    .add_stop(0.0, start)
                    .add_stop(1.0, end)
                    .into(),
            )),
            text_color: Some(Color::WHITE),
            icon_color: Some(Color::WHITE),
            ..Default::default()
        }
    })
}

/// White, because the accent of a light theme is dark, and the player is always black
fn seek_bar() -> theme::iced::Slider {
    use cosmic::iced::widget::slider::{Catalog, Handle, HandleShape, Status, Style};
    use std::rc::Rc;
    let style = |radius: f32| {
        move |theme: &cosmic::Theme| {
            let mut style: Style = theme.style(&theme::iced::Slider::Standard, Status::Active);
            style.rail.backgrounds = (
                Background::Color(Color::WHITE),
                Background::Color(Color::from_rgb(0.45, 0.45, 0.45)),
            );
            style.handle = Handle {
                shape: HandleShape::Circle { radius },
                border_width: 0.0,
                border_color: Color::TRANSPARENT,
                background: Background::Color(Color::WHITE),
            };
            style
        }
    };
    theme::iced::Slider::Custom {
        active: Rc::new(style(10.0)),
        hovered: Rc::new(style(10.0)),
        dragging: Rc::new(style(14.0)),
    }
}

fn time<'a>(seconds: f64) -> Element<'a, Message> {
    widget::text::body(format_time(seconds))
        .font(cosmic::font::mono())
        .into()
}

fn progress<'a>(value: f32, width: f32) -> Element<'a, Message> {
    widget::progress_bar::determinate_linear(value)
        .width(width)
        .into()
}

fn section<'a>(title: String) -> Element<'a, Message> {
    widget::text::heading(title)
        .apply(widget::container)
        .padding([16, 0, 6, 0])
        .into()
}

fn choice(name: &str, active: bool, message: Message) -> Element<'_, Message> {
    let mark: Element<'_, Message> = if active {
        widget::icon::from_name("object-select-symbolic")
            .size(20)
            .into()
    } else {
        widget::space::horizontal().width(20).into()
    };
    widget::row::with_capacity(2)
        .spacing(16)
        .align_y(Alignment::Center)
        .push(mark)
        .push(widget::text::body(name))
        .apply(widget::container)
        .center_y(Length::Fill)
        .apply(widget::button::custom)
        .width(Length::Fill)
        .height(TOUCH)
        .padding([0, 12])
        .class(theme::Button::MenuItem)
        .on_press(message)
        .into()
}

fn switch<'a>(
    name: String,
    detail: Option<String>,
    on: bool,
    message: impl Fn(bool) -> Message + 'a,
) -> Element<'a, Message> {
    let mut text = widget::column::with_capacity(2)
        .width(Length::Fill)
        .push(widget::text::body(name));
    if let Some(detail) = detail {
        text = text.push(widget::text::caption(detail));
    }
    // The whole row is the target, not only the switch
    let press = message(!on);
    widget::row::with_capacity(2)
        .align_y(Alignment::Center)
        .push(text)
        .push(widget::toggler(on).on_toggle(message))
        .apply(widget::container)
        .center_y(Length::Fill)
        .apply(widget::button::custom)
        .width(Length::Fill)
        .height(56)
        .padding([0, 12])
        .class(theme::Button::MenuItem)
        .on_press(press)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(125.9), "2:05");
        assert_eq!(format_time(3723.0), "1:02:03");
        assert_eq!(format_time(-1.0), "0:00");
    }

    #[test]
    fn hud_fits() {
        for width in [360.0, 400.0, 640.0, 800.0, 1280.0] {
            let (side, bar) = hud_sizes(Hud::Volume(1.0), width);
            // Icon, two gaps, "100 %" and the padding of the message itself
            let needed = 24.0 + 2.0 * 16.0 + 50.0 + 2.0 * 24.0 + bar;
            assert!(needed <= width - 2.0 * side, "{width}: {side}, {bar}");
        }
        assert_eq!(hud_sizes(Hud::Volume(1.0), 1280.0), (96.0, 180.0));
        assert_eq!(hud_sizes(Hud::Skip(10.0), 400.0).0, 24.0);
    }

    #[test]
    fn neighbors() {
        let list: Vec<PathBuf> = ["/a/1.mkv", "/a/2.mkv"].map(PathBuf::from).to_vec();
        let at = |x: &str, step| neighbor(&list, Path::new(x), step).cloned();
        assert_eq!(at("/a/1.mkv", 1), Some("/a/2.mkv".into()));
        assert_eq!(at("/a/2.mkv", 1), None);
        assert_eq!(at("/a/1.mkv", -1), None);
        assert_eq!(at("/a/3.mkv", 1), None);
    }

    #[test]
    fn back_gesture() {
        assert!(is_back(&Key::Named(Named::ArrowLeft), Modifiers::ALT));
        // This one skips
        assert!(!is_back(&Key::Named(Named::ArrowLeft), Modifiers::empty()));
    }
}
