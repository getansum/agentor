use crate::theme::{ACCENT, EDGE, MUTED, RAISED};
use agentor_protocol::ImageRef;
use agentor_runtime::media::MediaStore;
use gpui::{prelude::*, *};
use gpui_component::{WindowExt, notification::Notification};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

struct Preview;
impl Asset for Preview {
    type Source = (PathBuf, ImageRef);
    type Output = Result<Arc<RenderImage>, ()>;

    fn load(
        (root, image): Self::Source,
        cx: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        async move {
            let png = MediaStore::new(&root).preview(&image).map_err(|_| ())?;
            Image::from_bytes(ImageFormat::Png, png)
                .to_image_data(renderer)
                .map_err(|_| ())
        }
    }
}

// The OS viewer may read the file after the launch call returns.
#[derive(Default)]
struct OpenedImages(Vec<tempfile::NamedTempFile>);
impl Global for OpenedImages {}

fn export_image(root: &Path, image: &ImageRef) -> io::Result<tempfile::NamedTempFile> {
    let suffix = match image.mime.as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => return Err(io::Error::other("Unsupported image format")),
    };
    let bytes = MediaStore::new(root).load(image)?;
    let mut file = tempfile::Builder::new()
        .prefix("agentor-image-")
        .suffix(suffix)
        .tempfile()?;
    file.write_all(&bytes)?;
    Ok(file)
}

fn open_original(path: &Path, cx: &mut App) {
    #[cfg(test)]
    if let Some(probe) = cx.try_global::<OpenProbe>() {
        probe.0.borrow_mut().push(path.to_owned());
        return;
    }
    cx.open_with_system(path);
}

#[cfg(test)]
pub(super) struct OpenProbe(pub std::cell::RefCell<Vec<PathBuf>>);
#[cfg(test)]
impl Global for OpenProbe {}

pub(super) fn previews(
    root: Option<&Path>,
    images: &[ImageRef],
    window: &mut Window,
    cx: &mut App,
) -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap_2()
        .py_2()
        .children(images.iter().enumerate().map(|(index, image)| {
            let source = root.map(|root| (root.to_owned(), image.clone()));
            let loaded = source
                .as_ref()
                .map(|source| window.use_asset::<Preview>(source, cx));
            let scale = (240. / image.width.max(image.height).max(1) as f32).min(1.);
            let width = px((image.width as f32 * scale).max(48.));
            let height = px((image.height as f32 * scale).max(40.));
            let tile = div()
                .w(width)
                .max_w_full()
                .h(height)
                .rounded_md()
                .overflow_hidden()
                .border_1()
                .border_color(rgb(EDGE))
                .bg(rgb(RAISED))
                .flex()
                .items_center()
                .justify_center();
            match (loaded, source) {
                (Some(Some(Ok(preview))), Some((root, image))) => tile
                    .id(("image-preview", index))
                    .debug_selector(|| format!("chat-image-{}", image.digest))
                    .cursor_pointer()
                    .hover(|s| s.border_color(rgb(ACCENT)))
                    .child(img(preview).size_full().object_fit(ObjectFit::Contain))
                    .tooltip(|w, cx| {
                        gpui_component::tooltip::Tooltip::new("Open original in system viewer")
                            .build(w, cx)
                    })
                    .on_click(move |_, window, cx| {
                        let root = root.clone();
                        let image = image.clone();
                        let task = cx
                            .background_executor()
                            .spawn(async move { export_image(&root, &image) });
                        window
                            .spawn(cx, async move |cx| {
                                let result = task.await;
                                let _ = cx.update(|window, cx| match result {
                                    Ok(file) => {
                                        open_original(file.path(), cx);
                                        cx.default_global::<OpenedImages>().0.push(file);
                                    }
                                    Err(_) => window.push_notification(
                                        Notification::error("Could not open image"),
                                        cx,
                                    ),
                                });
                            })
                            .detach();
                    })
                    .into_any_element(),
                (state, _) => tile
                    .text_color(rgb(MUTED))
                    .text_size(px(12.))
                    .child(if matches!(state, Some(None)) {
                        "Loading image…"
                    } else {
                        "Image unavailable"
                    })
                    .into_any_element(),
            }
        }))
}
