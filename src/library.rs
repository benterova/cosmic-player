// SPDX-License-Identifier: GPL-3.0-only

//! Folders with media, what plays after a file, and where playback stopped.

use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
};

use iced_video_player::gst::glib;
use serde::{Deserialize, Serialize};

const VIDEO: &[&str] = &[
    "3gp", "avi", "divx", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "mts", "ogm",
    "ogv", "ts", "webm", "wmv",
];
const AUDIO: &[&str] = &[
    "aac", "aiff", "flac", "m4a", "m4b", "mka", "mp3", "oga", "ogg", "opus", "wav", "wma",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Folder,
    Video,
    Audio,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub kind: Kind,
    pub name: String,
    pub path: PathBuf,
}

/// Whether a file is a video or music, by its name
pub fn media_kind(path: &Path) -> Option<Kind> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let is_in = |list: &[&str]| list.contains(&extension.as_str());
    if is_in(VIDEO) {
        Some(Kind::Video)
    } else if is_in(AUDIO) {
        Some(Kind::Audio)
    } else {
        None
    }
}

/// Folders first, then media files, in the order that a person expects: 2 before 10
pub fn list(folder: &Path) -> io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = fs::read_dir(folder)?
        .flatten()
        .filter_map(|x| {
            let path = x.path();
            let name = x.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "lost+found" {
                return None;
            }
            let kind = if path.is_dir() {
                Kind::Folder
            } else {
                media_kind(&path)?
            };
            Some(Entry { kind, name, path })
        })
        .collect();
    entries.sort_by(|a, b| {
        (a.kind != Kind::Folder)
            .cmp(&(b.kind != Kind::Folder))
            .then_with(|| crate::localize::LANGUAGE_SORTER.compare(&a.name, &b.name))
    });
    Ok(entries)
}

/// The files that play one after the other when `path` is opened: those of its kind in its folder
pub fn playlist(path: &Path) -> Vec<PathBuf> {
    let kind = media_kind(path);
    let mut files: Vec<PathBuf> = path
        .parent()
        .and_then(|x| list(x).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|x| kind == Some(x.kind))
        .map(|x| x.path)
        .collect();
    if !files.iter().any(|x| x == path) {
        files = vec![path.to_path_buf()];
    }
    files
}

/// Folders to start from: those of the user, then memory cards and disks
pub fn places() -> Vec<Entry> {
    let folder = |path: PathBuf| {
        Some(Entry {
            kind: Kind::Folder,
            name: path.file_name()?.to_string_lossy().into_owned(),
            path,
        })
    };
    let mut places: Vec<Entry> = [
        glib::UserDirectory::Videos,
        glib::UserDirectory::Music,
        glib::UserDirectory::Downloads,
    ]
    .into_iter()
    .filter_map(glib::user_special_dir)
    .filter(|x| x.is_dir() && *x != glib::home_dir())
    .filter_map(folder)
    .collect();
    let user = glib::user_name();
    for root in ["/media", "/run/media"] {
        let Ok(mounts) = fs::read_dir(Path::new(root).join(&user)) else {
            continue;
        };
        let mut mounts: Vec<_> = mounts.flatten().map(|x| x.path()).collect();
        mounts.sort();
        places.extend(mounts.into_iter().filter(|x| x.is_dir()).filter_map(folder));
    }
    places
}

/// Where the playback of a file stopped, in seconds
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Seen {
    pub url: url::Url,
    pub position: u32,
    pub duration: u32,
}

impl Seen {
    pub fn part(&self) -> f32 {
        if self.duration == 0 {
            return 0.0;
        }
        (self.position as f32 / self.duration as f32).clamp(0.0, 1.0)
    }

    /// The rest is only the credits
    pub fn is_finished(&self) -> bool {
        let rest = self.duration.saturating_sub(self.position);
        self.duration > 0 && (rest <= 10 || self.part() > 0.95)
    }
}

const MAX_SEEN: usize = 200;
/// Shorter files start at the beginning
const MIN_DURATION: u32 = 180;

pub fn remember(seen: &mut VecDeque<Seen>, url: &url::Url, position: f64, duration: f64) {
    let (position, duration) = (position.max(0.0) as u32, duration.max(0.0) as u32);
    // Opening a file by mistake does not forget the place in it
    if duration < MIN_DURATION || position < 10 {
        return;
    }
    seen.retain(|x| x.url != *url);
    seen.push_front(Seen {
        url: url.clone(),
        position,
        duration,
    });
    seen.truncate(MAX_SEEN);
}

/// Where to go on with a file, a little before the place where it stopped
pub fn resume_at(seen: &VecDeque<Seen>, url: &url::Url) -> Option<f64> {
    let seen = seen.iter().find(|x| x.url == *url)?;
    (!seen.is_finished()).then(|| f64::from(seen.position.saturating_sub(3)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(name: &str) -> url::Url {
        url::Url::from_file_path(format!("/media/{name}")).unwrap()
    }

    #[test]
    fn remembers_positions() {
        let mut seen = VecDeque::new();
        remember(&mut seen, &url("a.mkv"), 600.0, 3000.0);
        assert_eq!(resume_at(&seen, &url("a.mkv")), Some(597.0));
        assert_eq!(resume_at(&seen, &url("b.mkv")), None);
        // Too early, or too short
        remember(&mut seen, &url("a.mkv"), 2.0, 3000.0);
        remember(&mut seen, &url("song.mp3"), 60.0, 170.0);
        assert_eq!(seen.len(), 1);
        assert_eq!(resume_at(&seen, &url("a.mkv")), Some(597.0));
        // The credits
        remember(&mut seen, &url("a.mkv"), 2900.0, 3000.0);
        assert_eq!(seen.len(), 1);
        assert_eq!(resume_at(&seen, &url("a.mkv")), None);
    }

    #[test]
    fn forgets_the_oldest() {
        let mut seen = VecDeque::new();
        for i in 0..MAX_SEEN + 5 {
            remember(&mut seen, &url(&format!("{i}.mkv")), 600.0, 3000.0);
        }
        assert_eq!(seen.len(), MAX_SEEN);
        assert_eq!(resume_at(&seen, &url("0.mkv")), None);
    }

    #[test]
    fn plays_the_folder_in_order() {
        let folder = tempfile::tempdir().unwrap();
        for name in [
            "E10.mkv",
            "E2.mkv",
            "E1.MKV",
            ".hidden.mkv",
            "cover.jpg",
            "song.mp3",
        ] {
            fs::write(folder.path().join(name), "").unwrap();
        }
        fs::create_dir(folder.path().join("Extras")).unwrap();
        let names = |list: Vec<PathBuf>| {
            list.iter()
                .map(|x| x.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let list = list(folder.path()).unwrap();
        assert_eq!(list[0].name, "Extras");
        assert_eq!(list.len(), 5);
        assert_eq!(
            names(playlist(&folder.path().join("E2.mkv"))),
            ["E1.MKV", "E2.mkv", "E10.mkv"]
        );
        // A file without a known name plays alone
        assert_eq!(
            names(playlist(&folder.path().join("cover.jpg"))),
            ["cover.jpg"]
        );
    }
}
