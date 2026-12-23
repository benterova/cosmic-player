// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

//! Keeps the screen on while media is played.

use ashpd::desktop::inhibit::{InhibitFlags, InhibitProxy};
use ashpd::enumflags2::{BitFlags, make_bitflags};
use log::{debug, warn};
use tokio::sync::watch::Receiver;

// Actions to inhibit. Currently, COSMIC defaults to the GTK portal for Inhibit. That
// implementation only supports inhibiting idling and trying to inhibit anything else causes the
// D-Bus call to silently fail. We will only inhibit idling until COSMIC gets a bespoke Inhibit.
const INHIBIT_FLAGS: BitFlags<InhibitFlags> = make_bitflags!(InhibitFlags::{Idle});

/// Inhibit idle and user switching while media is played.
///
/// # Usage
/// Enable the inhibitor by setting the watcher to `true`. Disable the inhibitor by sending a
/// `false`. Sending multiple consecutive trues/falses is safe and guarded internally.
///
/// Portal:
/// https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Inhibit.html
pub async fn inhibit(mut signal: Receiver<bool>) -> ashpd::Result<()> {
    let screen_saver = ScreenSaver::new()
        .await
        .inspect_err(|e| debug!("No screen saver service: {e}"))
        .ok();
    let proxy = InhibitProxy::new().await?;
    // Mark the watcher's value as unseen so a temporary or mutable bool isn't needed in the loop.
    signal.mark_changed();

    loop {
        if signal.wait_for(|&status| status).await.is_err() {
            // The watcher will likely only be closed when the app is closed.
            debug!("Inhibit task's watcher is closed");
            break;
        }
        // Copying the bool is important or else we would needlessly hold the lock below.
        let should_inhibit = *signal.borrow_and_update();

        if !should_inhibit {
            continue;
        }

        // cosmic-idle offers this itself. The portal needs a backend that supports it, which is not always there.
        if let Some(screen_saver) = &screen_saver
            && let Ok(cookie) = screen_saver
                .inhibit()
                .await
                .inspect_err(|e| debug!("Failed to inhibit the screen saver: {e}"))
        {
            let _ = signal.wait_for(|&status| !status).await;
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
            // We don't have to check the bool because it's already checked to be false in the
            // closure. We also don't have to break on error because the next iteration of the loop
            // would break anyway.
            let _ = signal.wait_for(|&status| !status).await;
            if let Err(e) = inhibit_handle.close().await {
                // This should only happen if the inhibit portal silently fails which GTK (and
                // others!) apparently do.
                warn!("Removing the inhibitor failed: {e}");
                break;
            }
        } else {
            // Without this the loop would ask again at once, forever
            let _ = signal.wait_for(|&status| !status).await;
        }
    }

    Ok(())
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
