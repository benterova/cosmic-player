// SPDX-License-Identifier: GPL-3.0-only

//! Brightness of the screen and volume of the system, for swipes over the video. A thread talks to the settings daemon
//! and to the sound server, because both can take longer than a frame.

use std::{
    process::Command,
    sync::{Arc, Mutex, mpsc},
    thread,
};

const DAEMON: &str = "com.system76.CosmicSettingsDaemon";
const PATH: &str = "/com/system76/CosmicSettingsDaemon";
const SINK: &str = "@DEFAULT_AUDIO_SINK@";

/// From 0 to 1, `None` if there is no such thing
#[derive(Clone, Copy, Debug, Default)]
pub struct Levels {
    pub brightness: Option<f32>,
    pub volume: Option<f32>,
}

#[derive(Default)]
struct Request {
    refresh: bool,
    brightness: Option<f32>,
    volume: Option<f32>,
}

pub struct LevelControl {
    levels: Arc<Mutex<Levels>>,
    tx: mpsc::Sender<Request>,
}

impl LevelControl {
    pub fn new() -> Self {
        let levels = Arc::new(Mutex::new(Levels::default()));
        let (tx, rx) = mpsc::channel::<Request>();
        let shared = levels.clone();
        thread::spawn(move || {
            let brightness = Brightness::new()
                .inspect_err(|err| log::info!("no control of the brightness: {err}"))
                .ok();
            while let Ok(mut request) = rx.recv() {
                // Only the newest values count
                for next in rx.try_iter() {
                    request.refresh |= next.refresh;
                    request.brightness = next.brightness.or(request.brightness);
                    request.volume = next.volume.or(request.volume);
                }
                if let (Some(value), Some(control)) = (request.brightness, &brightness)
                    && let Err(err) = control.set(value)
                {
                    log::warn!("failed to set the brightness: {err}");
                }
                if let Some(value) = request.volume {
                    set_volume(value);
                }
                if request.refresh {
                    let new = Levels {
                        brightness: brightness.as_ref().and_then(|x| x.get().ok()),
                        volume: volume(),
                    };
                    if let Ok(mut levels) = shared.lock() {
                        *levels = new;
                    }
                }
            }
        });
        Self { levels, tx }
    }

    pub fn get(&self) -> Levels {
        self.levels.lock().map(|x| *x).unwrap_or_default()
    }

    /// Somebody else may have changed them
    pub fn refresh(&self) {
        let _ = self.tx.send(Request {
            refresh: true,
            ..Default::default()
        });
    }

    pub fn set_brightness(&self, value: f32) {
        let _ = self.tx.send(Request {
            brightness: Some(value),
            ..Default::default()
        });
    }

    pub fn set_volume(&self, value: f32) {
        let _ = self.tx.send(Request {
            volume: Some(value),
            ..Default::default()
        });
    }
}

struct Brightness {
    proxy: zbus::blocking::Proxy<'static>,
    max: i32,
}

impl Brightness {
    fn new() -> zbus::Result<Self> {
        let connection = zbus::blocking::Connection::session()?;
        let proxy = zbus::blocking::Proxy::new(&connection, DAEMON, PATH, DAEMON)?;
        let max: i32 = proxy.get_property("MaxDisplayBrightness")?;
        if max <= 0 {
            return Err(zbus::Error::Failure("no display with a backlight".into()));
        }
        Ok(Self { proxy, max })
    }

    fn get(&self) -> zbus::Result<f32> {
        let value: i32 = self.proxy.get_property("DisplayBrightness")?;
        Ok(value as f32 / self.max as f32)
    }

    fn set(&self, value: f32) -> zbus::Result<()> {
        // Never quite dark, or nobody finds the way back
        let value = (value * self.max as f32)
            .max(self.max as f32 * 0.01)
            .max(1.0);
        self.proxy
            .set_property("DisplayBrightness", value as i32)
            .map_err(Into::into)
    }
}

fn volume() -> Option<f32> {
    let output = Command::new("wpctl")
        .args(["get-volume", SINK])
        .output()
        .ok()?;
    parse_volume(&String::from_utf8_lossy(&output.stdout))
}

/// `Volume: 0.45 [MUTED]`
fn parse_volume(text: &str) -> Option<f32> {
    if text.contains("[MUTED]") {
        return Some(0.0);
    }
    text.split_whitespace().nth(1)?.parse().ok()
}

fn set_volume(value: f32) {
    let run = |args: &[&str]| {
        if let Err(err) = Command::new("wpctl").args(args).status() {
            log::warn!("failed to run wpctl: {err}");
        }
    };
    run(&["set-volume", SINK, &format!("{value:.2}")]);
    if value > 0.0 {
        run(&["set-mute", SINK, "0"]);
    }
}

#[cfg(test)]
mod tests {
    use super::parse_volume;

    #[test]
    fn volumes() {
        assert_eq!(parse_volume("Volume: 0.45\n"), Some(0.45));
        assert_eq!(parse_volume("Volume: 0.45 [MUTED]\n"), Some(0.0));
        assert_eq!(parse_volume(""), None);
    }
}
