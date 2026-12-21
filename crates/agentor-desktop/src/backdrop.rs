//! macOS workspace material. GPUI's raw handle is the Metal view, not its
//! container. Even the lowest child of that view covers the rendered scene.
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Install once at window creation. The container retains both sibling views.
pub(super) fn install(window: &gpui::Window) -> bool {
    let (Some(main), Ok(handle)) = (
        MainThreadMarker::new(),
        HasWindowHandle::window_handle(window),
    ) else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return false;
    };
    // SAFETY: the borrowed AppKit handle guarantees a live NSView for this
    // call. We access it and its attached parent only on the main thread.
    let metal = unsafe { appkit.ns_view.cast::<NSView>().as_ref() };
    // SAFETY: GPUI owns the hierarchy throughout this window creation callback.
    let Some(parent) = (unsafe { metal.superview() }) else {
        return false;
    };
    let blur = NSVisualEffectView::initWithFrame(main.alloc(), parent.bounds());
    blur.setMaterial(NSVisualEffectMaterial::Sidebar);
    blur.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    blur.setState(NSVisualEffectState::Active);
    blur.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    parent.addSubview_positioned_relativeTo(&blur, NSWindowOrderingMode::Below, Some(metal));
    true
}
