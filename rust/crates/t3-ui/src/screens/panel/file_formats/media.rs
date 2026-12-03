use std::{rc::Rc, sync::Arc};

use nsh_core::prelude::*;
use t3_client::workspace::project_files::assets::AssetReadError;
use t3_platform::media::MediaSource;

use super::{
    asset_failure, asset_preview,
    font::FontSpecimen,
    isolate::{FONT_NEEDS_HELPER, FontOutcome, Helper, load_font},
    no_preview,
};
use crate::{
    i18n::{Value, t, tr},
    runtime::tasks::watch,
    screens::panel::file_viewer::{PreviewAsset, file_surface_loading, file_surface_toggle},
    theme::tw,
    ui::{
        icon::Icon,
        slider::{SliderProps, slider},
    },
};

const MAX_AUDIO_BYTES: usize = 12 * 1024 * 1024;
const MAX_VIDEO_BYTES: usize = 50 * 1024 * 1024;
const MAX_FONT_BYTES: usize = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackKind {
    Audio,
    Video,
}

impl PlaybackKind {
    fn failure(self) -> &'static str {
        match self {
            Self::Audio => "Unable to load audio.",
            Self::Video => "Unable to load video.",
        }
    }

    fn limit(self) -> (usize, &'static str) {
        match self {
            Self::Audio => (MAX_AUDIO_BYTES, "Audio previews are limited to 12 MB."),
            Self::Video => (MAX_VIDEO_BYTES, "Video previews are limited to 50 MB."),
        }
    }
}

/// Mounts authorized media with the host engine. Test implementations have no device access.
pub trait FileMediaPlatform {
    fn playback(
        &self,
        kind: PlaybackKind,
        name: String,
        bytes: Arc<Vec<u8>>,
        visible: Memo<bool>,
    ) -> AnyElement;

    fn font(&self, specimen: Arc<FontSpecimen>) -> AnyElement;
}

#[derive(Clone)]
pub struct FileMediaRuntime(pub Rc<dyn FileMediaPlatform>);

struct NshMedia;

impl FileMediaPlatform for NshMedia {
    fn playback(
        &self,
        kind: PlaybackKind,
        name: String,
        bytes: Arc<Vec<u8>>,
        visible: Memo<bool>,
    ) -> AnyElement {
        let Some(format) = media_format(kind, &bytes) else {
            return asset_failure(t(kind.failure())).into_element();
        };
        let state = signal_with(None::<Option<Rc<MediaSource>>>, SignalEquals::Never);
        #[cfg(not(target_arch = "wasm32"))]
        let directory = data_dir();
        watch(async move {
            #[cfg(not(target_arch = "wasm32"))]
            let source = super::background(move || {
                directory
                    .and_then(|dir| MediaSource::from_bytes(&dir, format.extension(), &bytes).ok())
            })
            .await
            .flatten();
            #[cfg(target_arch = "wasm32")]
            let source = MediaSource::from_bytes(format.mime(), &bytes).ok();
            state.try_set(Some(source.map(Rc::new)));
        });
        view()
            .app_class(tw("flex min-h-0 flex-1 flex-col"))
            .child(dynamic(move || {
                let state = state.get();
                let name = name.clone();
                untracked(|| match state {
                    None => file_surface_loading().into_element(),
                    Some(None) => asset_failure(t(kind.failure())).into_element(),
                    Some(Some(source)) => player(kind, name, source, visible).into_element(),
                })
            }))
            .into_element()
    }
    fn font(&self, specimen: Arc<FontSpecimen>) -> AnyElement {
        specimen.view().into_element()
    }
}

/// `actions` is the media menu of a workspace video (`MediaVideoPlayer`'s `actionsSource`).
pub(crate) fn playback_preview(
    asset: PreviewAsset,
    kind: PlaybackKind,
    name: String,
    visible: Memo<bool>,
    actions: Option<t3_client::preview::media_actions::MediaSource>,
) -> AnyElement {
    let platform = media_platform();
    let (cap, too_large) = kind.limit();
    let environment = asset.environment.clone();
    let preview = asset_preview(asset, cap, move |result| match result {
        Ok(bytes) if !bytes.is_empty() => platform.playback(kind, name.clone(), bytes, visible),
        Err(AssetReadError::TooLarge) => asset_failure(t(too_large)).into_element(),
        _ => asset_failure(t(kind.failure())).into_element(),
    });
    match actions {
        Some(source) => crate::screens::preview::media::media_actions_filling(
            source,
            crate::screens::preview::media::media_host(Some(&environment)),
            preview,
        )
        .into_element(),
        None => preview.into_element(),
    }
}

fn media_platform() -> Rc<dyn FileMediaPlatform> {
    use_context::<FileMediaRuntime>().map_or_else(|| Rc::new(NshMedia) as _, |runtime| runtime.0)
}

pub(crate) fn font_preview(asset: PreviewAsset) -> impl IntoElement {
    let platform = media_platform();
    let helper = Helper::current();
    asset_preview(asset, MAX_FONT_BYTES, move |result| match result {
        Ok(bytes) => {
            let outcome = signal_with(None::<Rc<FontOutcome>>, SignalEquals::Never);
            let helper = helper.clone();
            watch(async move {
                outcome.try_set(Some(Rc::new(load_font(helper, bytes).await)));
            });
            let platform = platform.clone();
            view()
                .app_class(tw("flex min-h-0 flex-1 flex-col"))
                .child(dynamic(move || {
                    let outcome = outcome.get();
                    untracked(|| match outcome.as_deref() {
                        None => file_surface_loading().into_element(),
                        Some(FontOutcome::Specimen(specimen)) => platform.font(specimen.clone()),
                        Some(FontOutcome::TooLong) => {
                            no_preview(t("The font took too long to load.")).into_element()
                        }
                        Some(FontOutcome::NeedsHelper) => {
                            no_preview(t(FONT_NEEDS_HELPER)).into_element()
                        }
                        Some(FontOutcome::Damaged) => {
                            no_preview(t("The font is damaged or unsupported.")).into_element()
                        }
                    })
                }))
                .into_element()
        }
        Err(AssetReadError::TooLarge) => {
            no_preview(t("Font previews are limited to 10 MB.")).into_element()
        }
        Err(AssetReadError::Unavailable) => {
            no_preview(t("The font could not be loaded.")).into_element()
        }
    })
}

fn player(
    kind: PlaybackKind,
    name: String,
    source: Rc<MediaSource>,
    visible: Memo<bool>,
) -> impl IntoElement {
    let failed = signal(false);
    let playing = signal(false);
    let duration = signal(0.0_f64);
    let current = signal(0.0_f64);
    let ready = signal(false);
    effect(move || {
        if !visible.get() {
            playing.set(false);
        }
    });
    let host = source.url().to_owned();
    cleanup(move || drop(source));
    view()
        .app_class(tw(
            "flex min-h-0 flex-1 flex-col items-center justify-center",
        ))
        .child(dynamic(move || {
            if failed.get() {
                return asset_failure(t(kind.failure())).into_element();
            }
            untracked(|| {
                let media = element_ref();
                let player = video(host.clone())
                    .element_ref(&media)
                    .controls(false)
                    .label(name.clone())
                    .paused(move || !playing.get() || !visible.get())
                    .on_load(move |info: &VideoInfo| {
                        duration.set(f64::from(info.duration).max(0.0));
                        ready.set(true);
                    })
                    .on_progress(move |event: &VideoProgress| {
                        current.set(f64::from(event.current_time).max(0.0));
                    })
                    .on_end(move || {
                        playing.set(false);
                        current.set(duration.get_untracked());
                    })
                    .on_error(move |_: &str| failed.set(true))
                    .app_class(tw(match kind {
                        PlaybackKind::Audio => "h-px w-px shrink-0",
                        PlaybackKind::Video => "min-h-0 w-full flex-1 bg-black",
                    }));
                let toggle_media = media;
                let mut seek = SliderProps::new(t("Seek"), Prop::bind(move || current.get()));
                seek.max = Prop::bind(move || duration.get().max(0.1));
                seek.step = 0.1.into();
                seek.disabled = Prop::bind(move || duration.get() <= 0.0);
                view()
                    .app_class(tw(match kind {
                        PlaybackKind::Audio => "flex w-full flex-col",
                        PlaybackKind::Video => "flex min-h-0 w-full flex-1 flex-col",
                    }))
                    .child(player)
                    .child(
                        view()
                            .app_class(tw("flex w-full shrink-0 items-center gap-2 px-4 py-3"))
                            .child(file_surface_toggle(
                                computed(move || playing.get()),
                                |on| t(if on { "Pause" } else { "Play" }),
                                |on| if on { Icon::Pause } else { Icon::Play },
                                move || {
                                    if !ready.get_untracked() {
                                        return;
                                    }
                                    let next = !playing.get_untracked();
                                    if next && current.get_untracked() >= duration.get_untracked() {
                                        toggle_media.seek(0.0);
                                        current.set(0.0);
                                    }
                                    playing.set(next);
                                },
                            ))
                            .child(slider(
                                seek,
                                move |value| current.set(value),
                                move |value| media.seek(value),
                            ))
                            .child(
                                text(move || {
                                    tr(
                                        "{elapsed} / {duration}",
                                        &[
                                            ("elapsed", Value::Text(clock(current.get()))),
                                            ("duration", Value::Text(clock(duration.get()))),
                                        ],
                                    )
                                })
                                .app_class(tw("text-xs tabular-nums text-muted-foreground")),
                            ),
                    )
                    .into_element()
            })
        }))
}

struct MediaFormat {
    #[cfg(not(target_arch = "wasm32"))]
    extension: &'static str,
    #[cfg(target_arch = "wasm32")]
    mime: &'static str,
}

impl MediaFormat {
    const fn new(_extension: &'static str, _mime: &'static str) -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            extension: _extension,
            #[cfg(target_arch = "wasm32")]
            mime: _mime,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn extension(&self) -> &'static str {
        self.extension
    }

    #[cfg(target_arch = "wasm32")]
    fn mime(&self) -> &'static str {
        self.mime
    }
}

fn media_format(kind: PlaybackKind, bytes: &[u8]) -> Option<MediaFormat> {
    use PlaybackKind::{Audio, Video};

    // File names and declared MIME types can designate playlists that open other resources.
    let (extension, mime) = match (kind, bytes) {
        (
            Audio,
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'A',
                b'V',
                b'E',
                ..,
            ],
        ) => ("wav", "audio/wav"),
        (
            Audio,
            [
                b'F',
                b'O',
                b'R',
                b'M',
                _,
                _,
                _,
                _,
                b'A',
                b'I',
                b'F',
                b'F' | b'C',
                ..,
            ],
        ) => ("aiff", "audio/aiff"),
        (Audio, [b'f', b'L', b'a', b'C', ..]) => ("flac", "audio/flac"),
        (Audio, [b'I', b'D', b'3', ..]) => ("mp3", "audio/mpeg"),
        (Audio, [0xff, next, ..]) if next & 0xf6 == 0xf0 => ("aac", "audio/aac"),
        (Audio, [0xff, next, ..]) if next & 0xe0 == 0xe0 && next & 0x06 != 0 => {
            ("mp3", "audio/mpeg")
        }
        (Audio, [b'O', b'g', b'g', b'S', ..]) => ("ogg", "audio/ogg"),
        (Video, [b'O', b'g', b'g', b'S', ..]) => ("ogv", "video/ogg"),
        (Audio, [0x1a, 0x45, 0xdf, 0xa3, ..]) => ("webm", "audio/webm"),
        (Video, [0x1a, 0x45, 0xdf, 0xa3, ..]) => ("mkv", "video/webm"),
        (
            Video,
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'A',
                b'V',
                b'I',
                b' ',
                ..,
            ],
        ) => ("avi", "video/x-msvideo"),
        (Audio, [_, _, _, _, b'f', b't', b'y', b'p', ..]) => ("m4a", "audio/mp4"),
        (
            Video,
            [
                _,
                _,
                _,
                _,
                b'f',
                b't',
                b'y',
                b'p',
                b'q',
                b't',
                b' ',
                b' ',
                ..,
            ],
        ) => ("mov", "video/quicktime"),
        (Video, [_, _, _, _, b'f', b't', b'y', b'p', ..]) => ("mp4", "video/mp4"),
        _ => return None,
    };
    Some(MediaFormat::new(extension, mime))
}

fn clock(seconds: f64) -> String {
    let seconds = seconds as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_rejects_content_that_could_resolve_as_a_playlist() {
        let playlist = b"#EXTM3U\n#EXT-X-VERSION:3\nhttps://example.test/audio.ts";
        for kind in [PlaybackKind::Audio, PlaybackKind::Video] {
            assert!(media_format(kind, playlist).is_none());
        }
        assert!(media_format(PlaybackKind::Audio, b"RIFF\0\0\0\0WAVE").is_some());
        assert!(media_format(PlaybackKind::Audio, b"RIFF\0\0\0\0AVI ").is_none());
    }
}
