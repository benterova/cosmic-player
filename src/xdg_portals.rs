// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

//! Keeps the screen on while a video is played, and the device awake while music is played.

use ashpd::desktop::inhibit::{InhibitFlags, InhibitProxy};
use ashpd::enumflags2::{BitFlags, make_bitflags};
use log::{debug, warn};
use std::time::Duration;
use tokio::sync::watch::Receiver;
use zbus::zvariant::OwnedFd;

/// What has to stay on
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Awake {
    #[default]
    No,
    Screen,
    /// The screen may go off, but the device must not sleep, because that stops the sound
    Sound,
}

/// The next song begins a moment after the last one. The device must not fall asleep in between.
const BETWEEN_SONGS: Duration = Duration::from_secs(5);

// Actions to inhibit. Currently, COSMIC defaults to the GTK portal for Inhibit. That
// implementation only supports inhibiting idling and trying to inhibit anything else causes the
// D-Bus call to silently fail. We will only inhibit idling until COSMIC gets a bespoke Inhibit.
const INHIBIT_FLAGS: BitFlags<InhibitFlags> = make_bitflags!(InhibitFlags::{Idle});

/// Inhibit idle or sleep while media is played.
///
/// # Usage
/// Enable an inhibitor by setting the watcher to [`Awake::Screen`] or [`Awake::Sound`]. Disable it by sending
/// [`Awake::No`]. Sending the same value again is safe and guarded internally.
///
/// Portal:
/// https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Inhibit.html
pub async fn inhibit(mut signal: Receiver<Awake>) -> ashpd::Result<()> {
    let screen_saver = ScreenSaver::new()
        .await
        .inspect_err(|e| debug!("No screen saver service: {e}"))
        .ok();
    let proxy = InhibitProxy::new().await?;
    // Mark the watcher's value as unseen so a temporary or mutable bool isn't needed in the loop.
    signal.mark_changed();

    loop {
        if signal.wait_for(|&x| x != Awake::No).await.is_err() {
            // The watcher will likely only be closed when the app is closed.
            debug!("Inhibit task's watcher is closed");
            break;
        }
        // Copying the value is important or else we would needlessly hold the lock below.
        let awake = *signal.borrow_and_update();

        if awake == Awake::No {
            continue;
        }

        if awake == Awake::Sound {
            match stay_awake().await {
                Ok(inhibitor) => {
                    let _ = signal.wait_for(|&x| x != Awake::Sound).await;
                    let again = signal.wait_for(|&x| x != Awake::No);
                    let _ = tokio::time::timeout(BETWEEN_SONGS, again).await;
                    drop(inhibitor);
                    continue;
                }
                // Then keep the screen on. That keeps the device awake as well.
                Err(e) => warn!("Failed to keep the device awake, so the screen stays on: {e}"),
            }
        }

        // cosmic-idle offers this itself. The portal needs a backend that supports it, which is not always there.
        if let Some(screen_saver) = &screen_saver
            && let Ok(cookie) = screen_saver
                .inhibit()
                .await
                .inspect_err(|e| debug!("Failed to inhibit the screen saver: {e}"))
        {
            let _ = signal.wait_for(|&x| x != awake).await;
            if let Err(e) = screen_saver.release(cookie).await {
                warn!("Removing the inhibitor failed: {e}");
            }
            continue;
        }

        if let Some(inhibit_handle) = proxy
            .inhibit(None, INHIBIT_FLAGS, "")
            .await
            .inspect_err(|e| warn!("Failed to call inhibit portal endpoint: {e}"))
            .ok()
        {
            // We don't have to check the value because it's already checked in the closure. We also don't have to break on error because the next iteration of the loop
            // would break anyway.
            let _ = signal.wait_for(|&x| x != awake).await;
            if let Err(e) = inhibit_handle.close().await {
                // This should only happen if the inhibit portal silently fails which GTK (and
                // others!) apparently do.
                warn!("Removing the inhibitor failed: {e}");
                break;
            }
        } else {
            // Without this the loop would ask again at once, forever
            let _ = signal.wait_for(|&x| x != awake).await;
        }
    }

    Ok(())
}

/// Asks logind not to sleep. It ends when the descriptor is closed, also after a crash.
async fn stay_awake() -> zbus::Result<OwnedFd> {
    const NAME: &str = "org.freedesktop.login1";
    let connection = zbus::Connection::system().await?;
    zbus::Proxy::new(
        &connection,
        NAME,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?
    .call(
        "Inhibit",
        &("sleep", "Media Player", "Music is playing", "block"),
    )
    .await
}

struct ScreenSaver(zbus::Proxy<'static>);

impl ScreenSaver {
    async fn new() -> zbus::Result<Self> {
        const NAME: &str = "org.freedesktop.ScreenSaver";
        // The service forgets the inhibitor when this connection closes, so a crash cannot leave the screen on
        let connection = zbus::Connection::session().await?;
        zbus::Proxy::new_owned(connection, NAME, "/org/freedesktop/ScreenSaver", NAME)
            .await
            .map(Self)
    }

    async fn inhibit(&self) -> zbus::Result<u32> {
        self.0
            .call("Inhibit", &("COSMIC Media Player", "Media is playing"))
            .await
    }

    async fn release(&self, cookie: u32) -> zbus::Result<()> {
        self.0.call("UnInhibit", &(cookie,)).await
    }
}
