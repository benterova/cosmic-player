use iced_video_player::Position;
use image::{DynamicImage, ImageFormat, RgbaImage};
use std::error::Error;
use std::num::NonZero;
use std::path::Path;
use std::time::Duration;
use url::Url;

use super::video;

/// The whole number by which a picture can shrink and still be at least as large as asked. The rest is done with a better
/// filter.
fn downscale(size: (i32, i32), asked: Option<(u32, u32)>) -> NonZero<u8> {
    let Some((width, height)) = asked else {
        return NonZero::<u8>::MIN;
    };
    let factor = (size.0.max(0) as u32 / width.max(1)).min(size.1.max(0) as u32 / height.max(1));
    NonZero::new(factor.min(255) as u8).unwrap_or(NonZero::<u8>::MIN)
}

pub fn main(
    input: &Url,
    output: &Path,
    size_opt: Option<(u32, u32)>,
) -> Result<(), Box<dyn Error>> {
    let mut image = {
        let thumbnails = {
            // One frame is not worth starting the chip, which may be busy with a film
            let settings = video::VideoSettings {
                mute: true,
                hardware: Some(false),
                only_video: true,
                ..Default::default()
            };
            let mut video = match video::new_video(input, settings) {
                Ok(ok) => ok,
                Err(_err) => return Err(Into::into("missing required plugin".to_string())),
            };

            let duration = video.duration();
            //TODO: how best to decide time?
            let position = if duration.as_secs_f64() < 20.0 {
                // If less than 20 seconds, divide duration by 2
                Position::Time(duration / 2)
            } else {
                // If more than 20 seconds, thumbnail at 10 seconds
                Position::Time(Duration::new(10, 0))
            };
            let factor = downscale(video.size(), size_opt);
            video.thumbnails([position], factor)?
        };
        match thumbnails.into_iter().next() {
            Some(cosmic::widget::image::Handle::Rgba {
                id: _,
                width,
                height,
                pixels,
            }) => RgbaImage::from_raw(width, height, pixels.into())
                .map(DynamicImage::ImageRgba8)
                .ok_or_else(|| "failed to convert thumbnail".to_string()),
            handle => Err(format!("unsupported thumbnail handle {handle:?}")),
        }
    }?;

    if let Some((width, height)) = size_opt {
        image = image.thumbnail(width, height);
    }

    image.save_with_format(output, ImageFormat::Png)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::downscale;

    #[test]
    fn pictures_do_not_shrink_too_much() {
        let factor = |size, asked| downscale(size, Some(asked)).get();
        assert_eq!(factor((1920, 1080), (256, 256)), 4);
        assert_eq!(factor((3840, 2160), (128, 128)), 16);
        assert_eq!(factor((320, 240), (256, 256)), 1);
        assert_eq!(factor((0, 0), (256, 256)), 1);
        assert_eq!(factor((16000, 16000), (1, 1)), 255);
        assert_eq!(downscale((1920, 1080), None).get(), 1);
    }
}
