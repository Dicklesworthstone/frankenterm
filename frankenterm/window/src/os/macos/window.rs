#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::mut_from_ref)]
// let () = msg_send! is a common pattern for objc
#![allow(clippy::let_unit_value)]

use super::keycodes::*;
use super::{nsstring, nsstring_to_str};
use crate::clipboard::Clipboard as ClipboardContext;
use crate::connection::{macos_window_geometry, ConnectionOps, MacWindowGeometry};
use crate::os::macos::menu::{Menu, MenuItem, RepresentedItem};
use crate::parameters::{Border, Parameters, TitleBar};
use crate::{
    Clipboard, Connection, DeadKeyStatus, Dimensions, Handled, KeyCode, KeyEvent, Modifiers,
    MouseButtons, MouseCursor, MouseEvent, MouseEventKind, MousePress, Point, RawKeyEvent, Rect,
    RequestedWindowGeometry, ResizeIncrement, ScreenPoint, Size, ULength, WindowDecorations,
    WindowEvent, WindowEventSender, WindowOps, WindowState,
};
use anyhow::{anyhow, bail, ensure};
use async_trait::async_trait;
use cocoa::appkit::{
    self, CGFloat, NSApplication, NSApplicationActivateIgnoringOtherApps,
    NSApplicationPresentationOptions, NSBackingStoreBuffered, NSEvent, NSEventModifierFlags,
    NSEventType, NSOpenGLContext, NSOpenGLPixelFormat, NSPasteboard, NSRunningApplication,
    NSScreen, NSView, NSViewHeightSizable, NSViewWidthSizable, NSWindow, NSWindowStyleMask,
};
use cocoa::base::*;
use cocoa::foundation::{
    NSArray, NSAutoreleasePool, NSFastEnumeration, NSInteger, NSNotFound, NSPoint, NSRect, NSSize,
    NSString, NSUInteger,
};
use config::keyassignment::{ClipboardPasteSource, KeyAssignment};
use config::window::WindowLevel;
use config::{ConfigHandle, RgbaColor, SrgbaTuple};
use core_foundation::base::{CFTypeID, TCFType};
use core_foundation::bundle::{CFBundleGetBundleWithIdentifier, CFBundleGetFunctionPointerForName};
use core_foundation::data::{CFData, CFDataGetBytePtr, CFDataRef};
use core_foundation::string::{CFString, CFStringRef, UniChar};
use core_foundation::{declare_TCFType, impl_TCFType};
use frankenterm_font::FontConfiguration;
use objc::declare::ClassDecl;
use objc::rc::{StrongPtr, WeakPtr};
use objc::runtime::{Class, Object, Protocol, Sel};
use objc::*;
use promise::{Future, Promise};
use raw_window_handle::{
    AppKitDisplayHandle, AppKitWindowHandle, DisplayHandle, HandleError, HasDisplayHandle,
    HasWindowHandle, RawDisplayHandle, RawWindowHandle, WindowHandle,
};
use std::any::Any;
use std::cell::RefCell;
use std::ffi::{c_void, CStr};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;
use std::str::FromStr;
use std::time::Instant;
use wezterm_input_types::{is_ascii_control, IntegratedTitleButtonStyle, KeyboardLedStatus};

#[allow(non_upper_case_globals)]
const NSViewLayerContentsPlacementTopLeft: NSInteger = 11;
#[allow(non_upper_case_globals)]
const NSViewLayerContentsRedrawDuringViewResize: NSInteger = 2;
/// `NSWindowCollectionBehaviorFullScreenPrimary` (`1 << 7`).
const NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY: u64 = 1 << 7;

fn collection_behavior_for_style_mask(current: u64, mask: NSWindowStyleMask) -> u64 {
    if mask.contains(NSWindowStyleMask::NSResizableWindowMask) {
        current | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY
    } else {
        current
    }
}

fn centered_titlebar_button_y(
    superview_bounds: NSRect,
    button_height: f64,
    superview_is_flipped: bool,
    titlebar_height_pt: f64,
) -> f64 {
    let top_offset = ((titlebar_height_pt - button_height) / 2.0).max(0.0);
    let (raw, min_y, max_y) = if superview_is_flipped {
        let min_y = superview_bounds.origin.y;
        let max_y = superview_bounds.origin.y + superview_bounds.size.height - button_height;
        (min_y + top_offset, min_y, max_y)
    } else {
        let superview_top = superview_bounds.origin.y + superview_bounds.size.height;
        let min_y = superview_bounds.origin.y;
        let max_y = superview_top - button_height;
        (superview_top - top_offset - button_height, min_y, max_y)
    };
    let clamped = if max_y >= min_y {
        raw.clamp(min_y, max_y)
    } else {
        raw
    };
    clamped.round()
}

thread_local! {
    static PREFETCHED_PASTE: RefCell<Option<anyhow::Result<String>>> = const { RefCell::new(None) };
}

struct PrefetchedPasteGuard;

impl PrefetchedPasteGuard {
    fn install(result: anyhow::Result<String>) -> Self {
        PREFETCHED_PASTE.with(|slot| {
            *slot.borrow_mut() = Some(result);
        });
        Self
    }
}

impl Drop for PrefetchedPasteGuard {
    fn drop(&mut self) {
        PREFETCHED_PASTE.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

fn take_prefetched_paste() -> Option<anyhow::Result<String>> {
    PREFETCHED_PASTE.with(|slot| slot.borrow_mut().take())
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSMainConnectionID() -> id;
    fn CGSSetWindowBackgroundBlurRadius(
        connection_id: id,
        window_id: NSInteger,
        radius: i64,
    ) -> i32;
}

fn round_away_from_zerof(value: f64) -> f64 {
    if value > 0. {
        value.max(1.).round()
    } else {
        value.min(-1.).round()
    }
}

fn round_away_from_zero(value: f64) -> i16 {
    let clamped = value.clamp(i16::MIN as f64, i16::MAX as f64);
    if clamped > 0. {
        clamped.max(1.).round() as i16
    } else {
        clamped.min(-1.).round() as i16
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ImeDisposition {
    /// Nothing happened
    None,
    /// IME triggered an action
    Acted,
    /// We decided to continue with key dispatch
    Continue,
}

#[repr(C)]
struct NSRange(cocoa::foundation::NSRange);

#[derive(Debug)]
#[repr(C)]
struct NSRangePointer(*mut NSRange);

impl std::fmt::Debug for NSRange {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::result::Result<(), std::fmt::Error> {
        fmt.debug_struct("NSRange")
            .field("location", &self.0.location)
            .field("length", &self.0.length)
            .finish()
    }
}

unsafe impl objc::Encode for NSRange {
    fn encode() -> objc::Encoding {
        let encoding = format!(
            "{{NSRange={}{}}}",
            NSUInteger::encode().as_str(),
            NSUInteger::encode().as_str()
        );
        unsafe { objc::Encoding::from_str(&encoding) }
    }
}

unsafe impl objc::Encode for NSRangePointer {
    fn encode() -> objc::Encoding {
        unsafe { objc::Encoding::from_str(&format!("^{}", NSRange::encode().as_str())) }
    }
}

impl NSRange {
    fn new(location: u64, length: u64) -> Self {
        Self(cocoa::foundation::NSRange { location, length })
    }
}

#[derive(Clone)]
pub enum BackendImpl {
    Cgl(Rc<cglbits::GlState>),
    Egl(Rc<crate::egl::GlState>),
}

/// Match the WGL/EGL framebuffer contract: invalid driver-reported sizes collapse
/// to zero, while oversized drawable dimensions saturate rather than wrap.
fn normalize_backing_dimension(dimension: f64) -> u32 {
    if dimension.is_nan() || dimension <= 0.0 {
        0
    } else if !dimension.is_finite() || dimension >= u32::MAX as f64 {
        u32::MAX
    } else {
        dimension as u32
    }
}

fn backing_dimensions_from_rect(backing_frame: NSRect) -> (u32, u32) {
    (
        normalize_backing_dimension(backing_frame.size.width),
        normalize_backing_dimension(backing_frame.size.height),
    )
}

/// One of the app's windows, as [`covered_windows`] sees it.
#[derive(Clone, Copy)]
struct CoverFacts {
    /// Position in the app's front-to-back window order; `None` when the
    /// window is not in that order.
    rank: Option<usize>,
    frame: NSRect,
    /// Visible, not minimized and on the active Space.
    shown: bool,
    /// Draws only opaque pixels at full window alpha.
    opaque: bool,
    /// Titled, so its corners are rounded.
    titled: bool,
}

/// Which windows another of the app's windows hides: one in front of it,
/// shown and opaque, whose frame contains its frame. A titled cover's rounded
/// corners would show the square corners of an untitled window behind it,
/// so a titled cover hides only titled windows.
fn covered_windows(windows: &[CoverFacts]) -> Vec<bool> {
    windows
        .iter()
        .enumerate()
        .map(|(index, window)| {
            let Some(rank) = window.rank.filter(|_| window.shown) else {
                return false;
            };
            windows.iter().enumerate().any(|(other, cover)| {
                other != index
                    && cover.shown
                    && cover.opaque
                    && cover.rank.is_some_and(|cover_rank| cover_rank < rank)
                    && rect_contains(cover.frame, window.frame)
                    && (!cover.titled || window.titled)
            })
        })
        .collect()
}

fn rect_contains(outer: NSRect, inner: NSRect) -> bool {
    outer.origin.x <= inner.origin.x
        && outer.origin.y <= inner.origin.y
        && outer.origin.x + outer.size.width >= inner.origin.x + inner.size.width
        && outer.origin.y + outer.size.height >= inner.origin.y + inner.size.height
}

impl BackendImpl {
    /// The native window has already processed the resize. Refresh any
    /// backend-specific drawable bookkeeping before the logical resize event
    /// is dispatched to the embedding application.
    pub fn resize(&self, new_size: (u32, u32)) {
        match self {
            Self::Cgl(be) => glium::backend::Backend::resize(be.as_ref(), new_size),
            Self::Egl(be) => glium::backend::Backend::resize(be.as_ref(), new_size),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        backing_dimensions_from_rect, caret_needs_announcing, centered_titlebar_button_y,
        collection_behavior_for_style_mask, covered_windows, decoration_to_mask, get_window_class,
        normalize_backing_dimension, nswindow_level_to_window_level, retitle,
        take_prefetched_paste, title_apply_delay, window_level_to_nswindow_level, CoverFacts,
        PrefetchedPasteGuard, WindowView, HIDDEN_TITLE_INTERVAL,
        NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY,
    };
    use crate::{Point, Rect, Size, WindowDecorations};
    use cocoa::appkit::NSWindowStyleMask;
    use cocoa::foundation::{NSPoint, NSRect, NSSize};
    use config::window::WindowLevel;
    use objc::{sel, sel_impl};
    use std::time::{Duration, Instant};
    use wezterm_input_types::IntegratedTitleButtonStyle;

    #[test]
    fn resizable_style_mask_adds_fullscreen_primary_collection_behavior() {
        let resizable = decoration_to_mask(
            WindowDecorations::INTEGRATED_BUTTONS | WindowDecorations::RESIZE,
            IntegratedTitleButtonStyle::MacOsNative,
        );
        assert!(resizable.contains(NSWindowStyleMask::NSResizableWindowMask));
        let updated = collection_behavior_for_style_mask(0, resizable);
        assert_ne!(
            updated & NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY,
            0,
            "resizable windows must include NSWindowCollectionBehaviorFullScreenPrimary"
        );
        // Existing collection behavior bits must be preserved.
        let preserved = collection_behavior_for_style_mask(1 << 2, resizable);
        assert_eq!(
            preserved,
            (1 << 2) | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_PRIMARY
        );
        // Non-resizable windows must not force full-screen primary.
        let non_resizable =
            NSWindowStyleMask::NSTitledWindowMask | NSWindowStyleMask::NSClosableWindowMask;
        assert_eq!(collection_behavior_for_style_mask(0, non_resizable), 0);
    }

    #[test]
    fn window_and_view_classes_register_paste_and_fullscreen_exit_selectors() {
        assert!(
            get_window_class().instance_method(sel!(paste:)).is_some(),
            "FrankenTermWindow must implement paste: to forward to contentView"
        );
        let view_cls = WindowView::get_class();
        assert!(
            view_cls.instance_method(sel!(paste:)).is_some(),
            "WindowView must implement standard AppKit paste: action"
        );
        assert!(
            view_cls
                .instance_method(sel!(windowDidExitFullScreen:))
                .is_some(),
            "WindowView must implement windowDidExitFullScreen: to realign integrated buttons"
        );
    }

    #[test]
    fn centered_titlebar_button_y_aligns_flipped_and_unflipped_superviews() {
        let superview = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(800.0, 40.0));
        // Unflipped (bottom-up): top is 40, bar height 32, button height 12 ->
        // top offset = (32 - 12)/2 = 10 -> y = 40 - 10 - 12 = 18.
        assert_eq!(
            centered_titlebar_button_y(superview, 12.0, false, 32.0),
            18.0
        );
        // Flipped (top-down): top is 0, offset 10 -> y = 10.
        assert_eq!(
            centered_titlebar_button_y(superview, 12.0, true, 32.0),
            10.0
        );
        // Clamped within a shorter 28pt titlebar container so buttons never clip.
        let short_bar = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(800.0, 28.0));
        assert_eq!(
            centered_titlebar_button_y(short_bar, 12.0, false, 60.0),
            0.0
        );
        assert_eq!(
            centered_titlebar_button_y(short_bar, 12.0, true, 60.0),
            16.0
        );
    }

    #[test]
    fn prefetched_paste_guard_is_single_use_and_clears_on_drop() {
        assert!(take_prefetched_paste().is_none());
        {
            let _guard = PrefetchedPasteGuard::install(Ok("hello".to_string()));
            assert_eq!(take_prefetched_paste().unwrap().unwrap(), "hello");
            assert!(take_prefetched_paste().is_none());
        }
        {
            let _guard = PrefetchedPasteGuard::install(Ok("unconsumed".to_string()));
        }
        assert!(
            take_prefetched_paste().is_none(),
            "dropping PrefetchedPasteGuard must clear any unconsumed clipboard value"
        );
    }

    #[test]
    fn every_nswindow_level_maps_to_a_window_level() {
        for level in [
            WindowLevel::AlwaysOnBottom,
            WindowLevel::Normal,
            WindowLevel::AlwaysOnTop,
        ] {
            let native = window_level_to_nswindow_level(level.clone());
            assert_eq!(nswindow_level_to_window_level(native), level);
        }
        // Levels this crate never sets, such as AppKit's modal panel (8),
        // status (25), pop-up menu (101) and a desktop-icon level (-20).
        assert_eq!(nswindow_level_to_window_level(8), WindowLevel::AlwaysOnTop);
        assert_eq!(nswindow_level_to_window_level(25), WindowLevel::AlwaysOnTop);
        assert_eq!(
            nswindow_level_to_window_level(101),
            WindowLevel::AlwaysOnTop
        );
        assert_eq!(
            nswindow_level_to_window_level(-20),
            WindowLevel::AlwaysOnBottom
        );
    }

    #[test]
    fn only_a_different_title_retitles_the_window() {
        let mut current = "frankenterm".to_owned();
        assert!(!retitle(&mut current, "frankenterm"));
        assert!(retitle(&mut current, "⠹ build | repo"));
        assert_eq!(current, "⠹ build | repo");
        // The spinner's next frame is a change; repeating it is not.
        assert!(retitle(&mut current, "⠸ build | repo"));
        assert!(!retitle(&mut current, "⠸ build | repo"));
        assert!(retitle(&mut current, ""));
        assert!(!retitle(&mut current, ""));
        assert_eq!(current, "");
    }

    #[test]
    fn a_hidden_title_bar_is_retitled_at_most_once_per_interval() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        // A title bar that shows the title is retitled at once, however
        // recently it was retitled before.
        assert_eq!(title_apply_delay(true, Some(start), start), None);
        assert_eq!(title_apply_delay(true, Some(start), start + ms(10)), None);
        // Hidden: a window not retitled yet takes its title at once.
        assert_eq!(title_apply_delay(false, None, start), None);
        // A spinner frame 300 ms after the last retitle waits out the rest
        // of the interval; the newest title is applied then.
        assert_eq!(
            title_apply_delay(false, Some(start), start + ms(300)),
            Some(HIDDEN_TITLE_INTERVAL - ms(300))
        );
        // A once-a-second spinner is held back too: its next two frames wait.
        assert_eq!(
            title_apply_delay(false, Some(start), start + ms(1000)),
            Some(ms(2000))
        );
        assert_eq!(
            title_apply_delay(false, Some(start), start + ms(2999)),
            Some(ms(1))
        );
        // Once the interval has passed it applies at once.
        assert_eq!(
            title_apply_delay(false, Some(start), start + HIDDEN_TITLE_INTERVAL),
            None
        );
        assert_eq!(
            title_apply_delay(false, Some(start), start + ms(4500)),
            None
        );
    }

    #[test]
    fn only_a_moved_caret_is_announced_to_the_input_method() {
        let caret = |x, y| Rect::new(Point::new(x, y), Size::new(18, 36));
        let mut announced = None;
        // The first frame tells the input method where the caret is.
        assert!(caret_needs_announcing(&mut announced, caret(40, 72)));
        // Paint reports the same caret on every later frame: nothing to tell.
        for _ in 0..3 {
            assert!(!caret_needs_announcing(&mut announced, caret(40, 72)));
        }
        // Typing moves it; so does a wide cell changing its width.
        assert!(caret_needs_announcing(&mut announced, caret(58, 72)));
        assert!(!caret_needs_announcing(&mut announced, caret(58, 72)));
        assert!(caret_needs_announcing(
            &mut announced,
            Rect::new(Point::new(58, 72), Size::new(36, 36))
        ));
        // A move, resize or screen change clears what was announced, so the
        // same caret is announced again at the window's new place.
        announced = None;
        assert!(caret_needs_announcing(
            &mut announced,
            Rect::new(Point::new(58, 72), Size::new(36, 36))
        ));
        assert_eq!(
            announced,
            Some(Rect::new(Point::new(58, 72), Size::new(36, 36)))
        );
    }

    fn facts(rank: usize, x: f64, width: f64, opaque: bool) -> CoverFacts {
        CoverFacts {
            rank: Some(rank),
            frame: NSRect::new(NSPoint::new(x, 30.0), NSSize::new(width, 1600.0)),
            shown: true,
            opaque,
            titled: true,
        }
    }

    #[test]
    fn stacked_windows_behind_an_opaque_window_are_covered() {
        // The operator's smart glass: the front window is glass, the second
        // opaque, and eight more are stacked behind them at the same frame.
        let mut stack = vec![facts(0, 0.0, 3072.0, false), facts(1, 0.0, 3072.0, true)];
        stack.extend((2..10).map(|rank| facts(rank, 0.0, 3072.0, true)));
        let covered = covered_windows(&stack);
        assert!(!covered[0], "front window");
        assert!(!covered[1], "shows through the glass front window");
        assert!(covered[2..].iter().all(|covered| *covered));
    }

    #[test]
    fn glass_partial_or_hidden_covers_hide_nothing() {
        let behind = facts(1, 100.0, 800.0, true);
        let cases = [
            ("glass cover", facts(0, 0.0, 3072.0, false)),
            ("partial cover", facts(0, 200.0, 800.0, true)),
            (
                "minimized cover",
                CoverFacts {
                    shown: false,
                    ..facts(0, 0.0, 3072.0, true)
                },
            ),
            (
                "cover not in the window order",
                CoverFacts {
                    rank: None,
                    ..facts(0, 0.0, 3072.0, true)
                },
            ),
            ("cover behind it", facts(2, 0.0, 3072.0, true)),
        ];
        for (name, cover) in cases {
            assert_eq!(
                covered_windows(&[cover, behind]),
                [false, false],
                "{}",
                name
            );
        }
    }

    #[test]
    fn titled_cover_hides_only_titled_windows() {
        let cover = facts(0, 0.0, 1000.0, true);
        let untitled = CoverFacts {
            titled: false,
            ..facts(1, 0.0, 1000.0, true)
        };
        assert_eq!(covered_windows(&[cover, untitled]), [false, false]);
        let square_cover = CoverFacts {
            titled: false,
            ..cover
        };
        assert_eq!(
            covered_windows(&[square_cover, facts(1, 0.0, 1000.0, true)]),
            [false, true]
        );
    }

    #[test]
    fn a_window_that_is_not_shown_is_not_reported_covered() {
        let hidden = CoverFacts {
            shown: false,
            ..facts(1, 0.0, 1000.0, true)
        };
        assert_eq!(
            covered_windows(&[facts(0, 0.0, 1000.0, true), hidden]),
            [false, false]
        );
    }

    #[test]
    fn backing_dimensions_from_rect_preserve_positive_sizes() {
        assert_eq!(
            backing_dimensions_from_rect(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(640.0, 480.0),
            )),
            (640, 480)
        );
    }

    #[test]
    fn backing_dimensions_from_rect_clamp_negative_sizes() {
        assert_eq!(
            backing_dimensions_from_rect(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(-3.0, 27.0),
            )),
            (0, 27)
        );
    }

    #[test]
    fn normalize_backing_dimension_clamps_invalid_and_oversized_values() {
        assert_eq!(normalize_backing_dimension(f64::NAN), 0);
        assert_eq!(normalize_backing_dimension(f64::NEG_INFINITY), 0);
        assert_eq!(normalize_backing_dimension(f64::INFINITY), u32::MAX);
        assert_eq!(
            normalize_backing_dimension(u32::MAX as f64 + 1024.0),
            u32::MAX
        );
    }

    #[test]
    fn backing_dimensions_from_rect_clamp_each_axis_independently() {
        assert_eq!(
            backing_dimensions_from_rect(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(f64::INFINITY, -7.0),
            )),
            (u32::MAX, 0)
        );
    }
}

#[derive(Clone)]
pub struct GlContextPair {
    pub context: Rc<glium::backend::Context>,
    pub backend: BackendImpl,
}

impl GlContextPair {
    /// on macOS we first try to initialize EGL by dynamically loading it.
    /// The system doesn't provide an EGL implementation, but the ANGLE
    /// project (and MetalANGLE) both provide implementations.
    /// The ANGLE EGL implementation wants a CALayer descendant passed
    /// as the EGLNativeWindowType.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn create(view: id) -> anyhow::Result<Self> {
        let behavior = if cfg!(debug_assertions) {
            glium::debug::DebugCallbackBehavior::DebugMessageOnError
        } else {
            glium::debug::DebugCallbackBehavior::Ignore
        };

        // Let's first try to initialize EGL...
        let (context, backend) = match if config::configuration().prefer_egl {
            // ANGLE wants a layer, so tell the view to create one.
            // Importantly, we must set its scale to 1.0 prior to initializing
            // EGL to prevent undesirable scaling.
            let layer: id;
            unsafe {
                let _: () = msg_send![view, setWantsLayer: YES];
                layer = msg_send![view, layer];
                let _: () = msg_send![layer, setContentsScale: 1.0f64];
                let _: () = msg_send![layer, setOpaque: NO];
            };

            let conn = Connection::get()
                .ok_or_else(|| anyhow::anyhow!("Connection not available during OpenGL setup"))?;

            let state = match conn.gl_connection.borrow().as_ref() {
                None => crate::egl::GlState::create(None, layer as *const c_void),
                Some(glconn) => crate::egl::GlState::create_with_existing_connection(
                    glconn,
                    layer as *const c_void,
                ),
            };

            if let Ok(state) = &state {
                conn.gl_connection
                    .borrow_mut()
                    .replace(Rc::clone(state.get_connection()));

                // ANGLE will create a CAMetalLayer as a sublayer of our provided
                // layer.  Even though CALayer defaults to !opaque, CAMetalLayer
                // defaults to opaque, so we need to find that layer and fix
                // the opacity so that our alpha values are respected.
                unsafe {
                    let sublayers: id = msg_send![layer, sublayers];
                    let layer_count = sublayers.count();
                    for i in 0..layer_count {
                        let layer = sublayers.objectAtIndex(i);
                        let _: () = msg_send![layer, setOpaque: NO];
                    }
                }
            }

            state
        } else {
            Err(anyhow!("prefers not to use EGL"))
        } {
            Ok(backend) => {
                let backend = Rc::new(backend);
                let context =
                    unsafe { glium::backend::Context::new(Rc::clone(&backend), true, behavior) }?;
                (context, BackendImpl::Egl(backend))
            }
            // ... and then fallback to the deprecated platform provided CGL
            Err(err) => {
                log::debug!("EGL init failed: {:#}, falling back to CGL", err);
                let backend = Rc::new(cglbits::GlState::create(view)?);
                let context =
                    unsafe { glium::backend::Context::new(Rc::clone(&backend), true, behavior) }?;
                (context, BackendImpl::Cgl(backend))
            }
        };

        unsafe {
            let frame = NSView::frame(view);
            let backing_frame = NSView::convertRectToBacking(view, frame);
            backend.resize(backing_dimensions_from_rect(backing_frame));
        }

        Ok(Self { context, backend })
    }
}

mod cglbits {
    use super::*;

    pub struct GlState {
        _pixel_format: StrongPtr,
        gl_context: StrongPtr,
    }

    impl GlState {
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        pub fn create(view: id) -> anyhow::Result<Self> {
            log::trace!("Calling NSOpenGLPixelFormat::initWithAttributes");
            let pixel_format = unsafe {
                StrongPtr::new(NSOpenGLPixelFormat::alloc(nil).initWithAttributes_(&[
                    appkit::NSOpenGLPFAOpenGLProfile as u32,
                    appkit::NSOpenGLProfileVersion3_2Core as u32,
                    appkit::NSOpenGLPFAClosestPolicy as u32,
                    appkit::NSOpenGLPFAColorSize as u32,
                    32,
                    appkit::NSOpenGLPFAAlphaSize as u32,
                    8,
                    appkit::NSOpenGLPFADepthSize as u32,
                    24,
                    appkit::NSOpenGLPFAStencilSize as u32,
                    8,
                    appkit::NSOpenGLPFAAllowOfflineRenderers as u32,
                    appkit::NSOpenGLPFAAccelerated as u32,
                    appkit::NSOpenGLPFADoubleBuffer as u32,
                    0,
                ]))
            };
            log::trace!("NSOpenGLPixelFormat::initWithAttributes returned");
            ensure!(
                !pixel_format.is_null(),
                "failed to create NSOpenGLPixelFormat"
            );

            // Allow using retina resolutions; without this we're forced into low res
            // and the system will scale us up, resulting in blurry rendering
            unsafe {
                let _: () = msg_send![view, setWantsBestResolutionOpenGLSurface: YES];
            }

            let gl_context = unsafe {
                StrongPtr::new(
                    NSOpenGLContext::alloc(nil).initWithFormat_shareContext_(*pixel_format, nil),
                )
            };
            ensure!(!gl_context.is_null(), "failed to create NSOpenGLContext");

            unsafe {
                let opaque: cgl::GLint = 0;
                gl_context.setValues_forParameter_(
                    &opaque,
                    cocoa::appkit::NSOpenGLContextParameter::NSOpenGLCPSurfaceOpacity,
                );

                gl_context.setView_(view);

                // Explicitly disable vsync; we'll manage throttling frames at
                // the application level
                let swap_interval: cgl::GLint = 0;
                gl_context.setValues_forParameter_(
                    &swap_interval,
                    cocoa::appkit::NSOpenGLContextParameter::NSOpenGLCPSwapInterval,
                );
            }

            Ok(Self {
                _pixel_format: pixel_format,
                gl_context,
            })
        }

        /// Calls NSOpenGLContext update; we need to do this on resize
        pub fn update(&self) {
            unsafe {
                let _: () = msg_send![*self.gl_context, update];
            }
        }
    }

    unsafe impl glium::backend::Backend for GlState {
        fn resize(&self, _: (u32, u32)) {
            self.update();
        }

        fn swap_buffers(&self) -> Result<(), glium::SwapBuffersError> {
            unsafe {
                let pool = NSAutoreleasePool::new(nil);
                self.gl_context.flushBuffer();
                let _: () = msg_send![pool, release];
            }
            Ok(())
        }

        unsafe fn get_proc_address(&self, symbol: &str) -> *const c_void {
            let symbol_name: CFString = FromStr::from_str(symbol).unwrap();
            let framework_name: CFString = FromStr::from_str("com.apple.opengl").unwrap();
            let framework = CFBundleGetBundleWithIdentifier(framework_name.as_concrete_TypeRef());
            let symbol =
                CFBundleGetFunctionPointerForName(framework, symbol_name.as_concrete_TypeRef());
            symbol as *const _
        }

        fn get_framebuffer_dimensions(&self) -> (u32, u32) {
            unsafe {
                let view = self.gl_context.view();
                let frame = NSView::frame(view);
                let backing_frame = NSView::convertRectToBacking(view, frame);
                backing_dimensions_from_rect(backing_frame)
            }
        }

        fn is_current(&self) -> bool {
            unsafe {
                let pool = NSAutoreleasePool::new(nil);
                let current = NSOpenGLContext::currentContext(nil);
                let res = if current != nil {
                    let is_equal: BOOL = msg_send![current, isEqual: *self.gl_context];
                    is_equal != NO
                } else {
                    false
                };
                let _: () = msg_send![pool, release];
                res
            }
        }

        unsafe fn make_current(&self) {
            let _: () = msg_send![*self.gl_context, update];
            self.gl_context.makeCurrentContext();
        }
    }
}

pub(crate) struct WindowInner {
    view: StrongPtr,
    window: StrongPtr,
    config: ConfigHandle,
    /// The title this window was last given: the creation name, then each
    /// `set_title`. Nothing else retitles the NSWindow.
    title: String,
    /// The title AppKit holds and when `apply_title` gave it. Behind a
    /// hidden title bar `title` can run ahead of it for up to
    /// `HIDDEN_TITLE_INTERVAL`.
    applied_title: String,
    title_applied_at: Option<Instant>,
    /// A deferred `apply_title` is scheduled for this window.
    title_apply_scheduled: bool,
    window_id: usize,
}

/// How often a window whose title bar is hidden is retitled at most (B20).
/// AppKit lays out the whole title bar on every `setTitle:` (about 4 ms on
/// the main thread), hidden or not, and an agent's spinner in a pane title
/// changes the window title about once a second or faster. Behind a hidden
/// title bar only the Window menu, Mission Control and accessibility read
/// it. One second would barely bind for a once-a-second spinner.
const HIDDEN_TITLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a new title waits before AppKit gets it: not at all when the
/// title bar shows it or when the window has not been retitled within
/// `HIDDEN_TITLE_INTERVAL`, else the rest of that interval. The newest title
/// is the one applied when the wait ends.
fn title_apply_delay(
    shown: bool,
    applied_at: Option<Instant>,
    now: Instant,
) -> Option<std::time::Duration> {
    if shown {
        return None;
    }
    let next = applied_at?.checked_add(HIDDEN_TITLE_INTERVAL)?;
    let wait = next.saturating_duration_since(now);
    (!wait.is_zero()).then_some(wait)
}

/// Records `title` as `current` and returns whether that changed it. Every
/// `setTitle:` makes AppKit lay out the title bar and open a window-server
/// fence even for the same string, and a window's title is reapplied on
/// every coalesced title update, including those for its background tabs'
/// spinners (B20).
fn retitle(current: &mut String, title: &str) -> bool {
    if current == title {
        return false;
    }
    current.clear();
    current.push_str(title);
    true
}

/// Whether the input method has to be told the caret moved, recording it as
/// told. Paint reports the caret on every frame; a caret where the input
/// method last saw it has nothing to invalidate. `announced` is cleared when
/// the window moves, resizes or changes screen, since the caret's screen
/// position follows the window.
fn caret_needs_announcing(announced: &mut Option<Rect>, caret: Rect) -> bool {
    if *announced == Some(caret) {
        return false;
    }
    *announced = Some(caret);
    true
}

fn function_key_to_keycode(function_key: char) -> KeyCode {
    // FIXME: CTRL-C is 0x3, should it be normalized to C here
    // using the unmod string?  Or should be normalize the 0x3
    // as the canonical representation of that input?
    match function_key as u16 {
        appkit::NSUpArrowFunctionKey => KeyCode::UpArrow,
        appkit::NSDownArrowFunctionKey => KeyCode::DownArrow,
        appkit::NSLeftArrowFunctionKey => KeyCode::LeftArrow,
        appkit::NSRightArrowFunctionKey => KeyCode::RightArrow,
        appkit::NSHomeFunctionKey => KeyCode::Home,
        appkit::NSEndFunctionKey => KeyCode::End,
        appkit::NSPageUpFunctionKey => KeyCode::PageUp,
        appkit::NSPageDownFunctionKey => KeyCode::PageDown,
        appkit::NSClearLineFunctionKey => KeyCode::NumLock,
        value @ appkit::NSF1FunctionKey..=appkit::NSF35FunctionKey => {
            KeyCode::Function((value - appkit::NSF1FunctionKey + 1) as u8)
        }
        appkit::NSInsertFunctionKey => KeyCode::Insert,
        appkit::NSDeleteFunctionKey => KeyCode::Char('\u{7f}'),
        appkit::NSPrintScreenFunctionKey => KeyCode::PrintScreen,
        appkit::NSScrollLockFunctionKey => KeyCode::ScrollLock,
        appkit::NSPauseFunctionKey => KeyCode::Pause,
        appkit::NSBreakFunctionKey => KeyCode::Cancel,
        appkit::NSPrintFunctionKey => KeyCode::Print,
        _ => KeyCode::Char(function_key),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct Window {
    id: usize,
    ns_window: *mut Object,
    ns_view: *mut Object,
}

unsafe impl Send for Window {}
unsafe impl Sync for Window {}

/// Own an unpublished native allocation on its creating thread. Retaining the
/// exact allocation here avoids reacquiring it through a replaceable Connection
/// after initialization yields or dispatches callbacks.
pub struct WindowInitialization {
    window: Window,
    inner: Option<Rc<RefCell<WindowInner>>>,
}

impl WindowInitialization {
    pub fn window(&self) -> &Window {
        &self.window
    }

    pub fn publish(mut self) -> Window {
        self.inner.take();
        self.window.clone()
    }
}

impl Drop for WindowInitialization {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.borrow_mut().close();
        }
    }
}

fn set_window_position(window: *mut Object, coords: ScreenPoint) {
    unsafe {
        let cartesian = screen_point_to_cartesian(coords);
        let frame = NSWindow::frame(window);
        let content_frame = NSWindow::contentRectForFrameRect_(window, frame);
        let delta_x = content_frame.origin.x - frame.origin.x;
        let delta_y = content_frame.origin.y - frame.origin.y;
        let point = NSPoint::new(
            cartesian.x - delta_x,
            cartesian.y - delta_y - content_frame.size.height,
        );
        NSWindow::setFrameOrigin_(window, point);
    }
}

impl Window {
    pub async fn new_window<F>(
        _class_name: &str,
        name: &str,
        geometry: RequestedWindowGeometry,
        config: Option<&ConfigHandle>,
        _font_config: Rc<FontConfiguration>,
        event_handler: F,
    ) -> anyhow::Result<WindowInitialization>
    where
        F: 'static + FnMut(WindowEvent, &Window),
    {
        let config = match config {
            Some(c) => c.clone(),
            None => config::configuration(),
        };

        let conn = Connection::get().ok_or_else(|| {
            anyhow!("new_window must be called after Connection::init has succeeded")
        })?;
        let MacWindowGeometry {
            width_points,
            height_points,
            position_pixels: initial_pos,
        } = macos_window_geometry(conn.resolve_geometry(geometry), &conn.screens()?.active)?;

        unsafe {
            let style_mask = decoration_to_mask(
                config.window_decorations,
                config.integrated_title_button_style,
            );
            let rect = NSRect::new(
                NSPoint::new(0., 0.),
                NSSize::new(width_points, height_points),
            );

            let window_id = conn.next_window_id()?;
            let events = WindowEventSender::new(event_handler);

            let inner = Rc::new(RefCell::new(Inner {
                events,
                owner_connection: Rc::downgrade(&conn),
                registered_window: std::rc::Weak::new(),
                view_id: None,
                window_id,
                window: None,
                screen_changed: false,
                paint_throttled: false,
                focused: false,
                occluded: false,
                covered: false,
                repaint_slot: None,
                invalidated: true,
                gl_context_pair: None,
                text_cursor_position: Rect::new(Point::new(0, 0), Size::new(0, 0)),
                announced_text_cursor: None,
                tracking_rect_tag: 0,
                hscroll_remainder: 0.,
                vscroll_remainder: 0.,
                last_wheel: Instant::now(),
                key_is_down: None,
                dead_pending: None,
                fullscreen: None,
                config: config.clone(),
                ime_state: ImeDisposition::None,
                ime_last_event: None,
                live_resizing: false,
                ime_text: String::new(),
                integrated_titlebar_height_pt: None,
            }));

            let window: id = msg_send![get_window_class(), alloc];
            let window = StrongPtr::new(NSWindow::initWithContentRect_styleMask_backing_defer_(
                window,
                rect,
                style_mask,
                NSBackingStoreBuffered,
                NO,
            ));

            apply_decorations_to_window(
                &window,
                config.window_decorations,
                config.integrated_title_button_style,
            );

            // Prevent Cocoa native tabs from being used
            let _: () = msg_send![*window, setTabbingMode:2 /* NSWindowTabbingModeDisallowed */];
            let _: () = msg_send![*window, setRestorable: NO];

            window.setReleasedWhenClosed_(NO);
            window.setBackgroundColor_(cocoa::appkit::NSColor::clearColor(nil));

            // Tell Cocoa that we output in sRGB, so it handles color space
            // conversion for non-sRGB displays.
            window.setColorSpace_(cocoa::appkit::NSColorSpace::sRGBColorSpace(nil));

            // We could set this, but it makes the entire window, including
            // its titlebar, opaque to this fixed degree.
            // window.setAlphaValue_(0.4);

            // Window positioning: the first window opens up in the center of
            // the screen.  Subsequent windows will be offset from the position
            // of the prior window at the time it was created.  It's not a
            // perfect algorithm by any means, and doesn't take in account
            // windows moving and closing since the last creation, but it is
            // better than creating them all centered which is what we used
            // to do here.
            thread_local! {
                static LAST_POSITION: RefCell<Option<NSPoint>> = const { RefCell::new(None) };
            }

            let frame = NSWindow::frame(*window);
            let active_screen = NSScreen::mainScreen(nil);
            let active_screen_frame = NSScreen::frame(active_screen);

            fn point_in_rect(pt: NSPoint, rect: NSRect) -> bool {
                let rect: euclid::Rect<f64, ()> = euclid::rect(
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                );
                rect.contains(euclid::point2(pt.x, pt.y))
            }

            LAST_POSITION.with(|last_pos| {
                if let Some(pos) = initial_pos {
                    // Put it where they asked it to be, without influencing
                    // future positioning info
                    set_window_position(*window, pos);
                    return;
                }
                let pos = last_pos.borrow_mut().take();
                let next_pos = match pos {
                    Some(pos) if point_in_rect(pos, active_screen_frame) => {
                        // Only continue the cascade if the prior point is
                        // still within the currently active screen
                        window.cascadeTopLeftFromPoint_(pos)
                    }
                    _ => {
                        // Otherwise, position as if it is the first time
                        // we're displaying on this screen
                        window.center();
                        window.cascadeTopLeftFromPoint_(frame.origin)
                    }
                };
                last_pos.borrow_mut().replace(next_pos);
            });

            window.setTitle_(*nsstring(name));
            window.setAcceptsMouseMovedEvents_(YES);

            let view = WindowView::init_with_frame(&inner, rect)?;
            view.setAutoresizingMask_(NSViewHeightSizable | NSViewWidthSizable);

            let () = msg_send![
                *view,
                setLayerContentsPlacement: NSViewLayerContentsPlacementTopLeft
            ];

            CGSSetWindowBackgroundBlurRadius(
                CGSMainConnectionID(),
                window.windowNumber(),
                config.macos_window_background_blur,
            );
            window.setContentView_(*view);
            window.setDelegate_(*view);

            view.setWantsLayer(YES);
            let () = msg_send![
                *view,
                setLayerContentsRedrawPolicy: NSViewLayerContentsRedrawDuringViewResize
            ];

            // register for drag and drop operations.
            let () = msg_send![
                *window,
                registerForDraggedTypes:
                    NSArray::arrayWithObject(nil, appkit::NSFilenamesPboardType)
            ];

            let frame = NSView::frame(*view);
            let backing_frame = NSView::convertRectToBacking(*view, frame);
            let width = backing_frame.size.width;
            let height = backing_frame.size.height;

            let dpi = dpi_for_window_screen(*window, &config)
                .unwrap_or(crate::DEFAULT_DPI * (backing_frame.size.width / frame.size.width))
                as usize;

            let weak_window = window.weak();
            let window_handle = Window {
                id: window_id,
                ns_window: *window,
                ns_view: *view,
            };
            let window_inner = Rc::new(RefCell::new(WindowInner {
                window,
                view,
                config: config.clone(),
                title: name.to_owned(),
                applied_title: name.to_owned(),
                title_applied_at: None,
                title_apply_scheduled: false,
                window_id,
            }));
            {
                let mut inner = inner.borrow_mut();
                inner.window.replace(weak_window);
                inner.registered_window = Rc::downgrade(&window_inner);
            }
            conn.windows
                .borrow_mut()
                .insert(window_id, Rc::clone(&window_inner));
            let initialization = WindowInitialization {
                window: window_handle.clone(),
                inner: Some(window_inner),
            };

            inner
                .borrow_mut()
                .events
                .assign_window(window_handle.clone());

            window_handle.config_did_change(&config);

            // Synthesize a resize event immediately; this allows
            // the embedding application an opportunity to discover
            // the dpi and adjust for display scaling
            inner.borrow_mut().events.dispatch(WindowEvent::Resized {
                dimensions: Dimensions {
                    pixel_width: width as usize,
                    pixel_height: height as usize,
                    dpi,
                },
                window_state: WindowState::default(),
                live_resizing: false,
            });

            Ok(initialization)
        }
    }
}

impl HasDisplayHandle for Window {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        unsafe {
            Ok(DisplayHandle::borrow_raw(RawDisplayHandle::AppKit(
                AppKitDisplayHandle::new(),
            )))
        }
    }
}

impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let handle =
            AppKitWindowHandle::new(NonNull::new(self.ns_view as *mut _).expect("non-null"));
        unsafe { Ok(WindowHandle::borrow_raw(RawWindowHandle::AppKit(handle))) }
    }
}

/// @see https://developer.apple.com/documentation/appkit/nswindow/level
pub type NSWindowLevel = i64;

/// The [`WindowLevel`] a window at `nswindow_level` is in. This reads the
/// level back on every resize, so a level we did not set (AppKit has modal
/// panel, status, pop-up and screen-saver levels, among others) must not
/// panic: below normal is on the bottom, above it on top.
pub fn nswindow_level_to_window_level(nswindow_level: NSWindowLevel) -> WindowLevel {
    match nswindow_level {
        level if level < 0 => WindowLevel::AlwaysOnBottom,
        0 => WindowLevel::Normal,
        _ => WindowLevel::AlwaysOnTop,
    }
}

pub fn window_level_to_nswindow_level(level: WindowLevel) -> NSWindowLevel {
    match level {
        WindowLevel::AlwaysOnBottom => -1,
        WindowLevel::Normal => 0,
        WindowLevel::AlwaysOnTop => 3,
    }
}

#[async_trait(?Send)]
impl WindowOps for Window {
    async fn enable_opengl(&self) -> anyhow::Result<Rc<glium::backend::Context>> {
        let window_id = self.id;
        let reservation = crate::reserve_window_main_thread(
            promise::spawn::MainThreadServiceClass::Interactive,
            64 * 1024,
            "macOS enable OpenGL",
        )
        .map_err(|rejected| anyhow::anyhow!("macOS OpenGL admission rejected: {rejected:?}"))?;
        reservation
            .spawn_local(async move {
                let conn =
                    Connection::get().ok_or_else(|| anyhow::anyhow!("Connection not available"))?;
                if let Some(handle) = conn.window_by_id(window_id) {
                    let mut inner = handle.borrow_mut();
                    inner.enable_opengl()
                } else {
                    bail!("invalid window");
                }
            })
            .into_task()
            .await
    }

    fn notify<T: Any + Send + Sync>(&self, t: T)
    where
        Self: Sized,
    {
        Connection::with_window_inner(self.id, move |inner| {
            inner.dispatch_notification(|| t);
            Ok(())
        });
    }

    fn notify_with_reservation<T: Any + Send + Sync>(
        &self,
        t: T,
        reservation: promise::spawn::MainThreadSpawnReservation,
        actions: Option<std::sync::Arc<crate::AdmittedWindowActions>>,
    ) -> promise::spawn::MainThreadSpawnedTask<()> {
        Connection::with_window_inner_reserved(self.id, reservation, move |inner| {
            inner.dispatch_notification(|| t);
            if let Some(actions) = actions {
                actions.apply(|title, repaint| {
                    if let Some(title) = title {
                        inner.set_title(&title);
                    }
                    if repaint {
                        inner.invalidate();
                    }
                });
            }
        })
    }

    fn notify_with_reservation_factory<T, F>(
        &self,
        reservation: promise::spawn::MainThreadSpawnReservation,
        factory: F,
    ) -> promise::spawn::MainThreadSpawnedTask<()>
    where
        T: Any + Send + Sync,
        F: FnOnce(promise::spawn::MainThreadSpawnReservation) -> T + Send + 'static,
    {
        Connection::with_window_inner_reserved_handoff(
            self.id,
            reservation,
            move |inner, reservation| {
                inner.dispatch_notification(|| factory(reservation));
            },
        )
    }

    fn close(&self) {
        Connection::with_window_inner(self.id, |inner| {
            inner.close();
            Ok(())
        });
    }

    fn focus(&self) {
        Connection::with_window_inner(self.id, |inner| {
            inner.focus();
            Ok(())
        });
    }

    fn hide(&self) {
        Connection::with_window_inner(self.id, |inner| {
            inner.hide();
            Ok(())
        });
    }

    fn show(&self) {
        Connection::with_window_inner(self.id, |inner| {
            inner.show();
            Ok(())
        });
    }

    fn set_cursor(&self, cursor: Option<MouseCursor>) {
        Connection::with_window_inner(self.id, move |inner| {
            let _ = inner.set_cursor(cursor);
            Ok(())
        });
    }

    fn invalidate(&self) {
        Connection::with_window_inner(self.id, |inner| {
            inner.invalidate();
            Ok(())
        });
    }

    fn set_title(&self, title: &str) {
        let title = title.to_owned();
        Connection::with_window_inner(self.id, move |inner| {
            inner.set_title(&title);
            Ok(())
        });
    }

    fn set_window_level(&self, level: WindowLevel) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.set_window_level(level);
            Ok(())
        });
    }

    fn set_inner_size(&self, width: usize, height: usize) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.set_inner_size(width, height);
            if let Some(window_view) = WindowView::get_this(unsafe { &**inner.view }) {
                window_view
                    .inner
                    .borrow_mut()
                    .events
                    .dispatch(WindowEvent::SetInnerSizeCompleted);
            }
            Ok(())
        });
    }

    fn set_window_position(&self, coords: ScreenPoint) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.set_window_position(coords);
            Ok(())
        });
    }

    fn set_text_cursor_position(&self, cursor: Rect) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.set_text_cursor_position(cursor);
            Ok(())
        });
    }

    fn get_clipboard(&self, _clipboard: Clipboard) -> Future<String> {
        if let Some(prefetched) = take_prefetched_paste() {
            return Future::result(prefetched);
        }
        if let Ok(reservation) = crate::reserve_window_main_thread(
            promise::spawn::MainThreadServiceClass::Interactive,
            4 * 1024,
            "macOS clipboard read",
        ) {
            let mut promise = Promise::new();
            let future = promise.get_future().unwrap();
            reservation
                .spawn(async move {
                    promise.result(
                        ClipboardContext::new()
                            .read()
                            .map_err(|e| anyhow!("Failed to get clipboard:{}", e)),
                    );
                })
                .detach();
            return future;
        }
        Future::result(
            ClipboardContext::new()
                .read()
                .map_err(|e| anyhow!("Failed to get clipboard:{}", e)),
        )
    }

    fn set_clipboard(&self, _clipboard: Clipboard, text: String) {
        ClipboardContext::new().write(text).ok();
    }

    fn toggle_fullscreen(&self) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.toggle_fullscreen();
            Ok(())
        });
    }

    fn maximize(&self) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.maximize();
            Ok(())
        });
    }

    fn restore(&self) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.restore();
            Ok(())
        });
    }

    fn set_resize_increments(&self, incr: ResizeIncrement) {
        Connection::with_window_inner(self.id, move |inner| {
            inner.set_resize_increments(incr);
            Ok(())
        });
    }

    fn config_did_change(&self, config: &ConfigHandle) {
        let config = config.clone();
        Connection::with_window_inner(self.id, move |inner| {
            inner.config_did_change(&config);
            Ok(())
        });
    }

    fn get_os_parameters(
        &self,
        config: &ConfigHandle,
        window_state: WindowState,
    ) -> anyhow::Result<Option<Parameters>> {
        // We implement this method primarily to provide Notch-avoidance for
        // systems with a notch.
        // We only need this for non-native full screen mode.

        let native_full_screen = {
            let style_mask = unsafe { NSWindow::styleMask(self.ns_window) };
            style_mask.contains(NSWindowStyleMask::NSFullScreenWindowMask)
        };

        let border_dimensions = if window_state.contains(WindowState::FULL_SCREEN)
            && !native_full_screen
            && !config.macos_fullscreen_extend_behind_notch
        {
            let main_screen = unsafe { NSScreen::mainScreen(nil) };
            let has_safe_area_insets: BOOL =
                unsafe { msg_send![main_screen, respondsToSelector: sel!(safeAreaInsets)] };
            if has_safe_area_insets == YES {
                #[derive(Debug)]
                struct NSEdgeInsets {
                    top: CGFloat,
                    left: CGFloat,
                    bottom: CGFloat,
                    right: CGFloat,
                }
                let insets: NSEdgeInsets = unsafe { msg_send![main_screen, safeAreaInsets] };
                log::trace!("{:?}", insets);

                let scale = unsafe {
                    let frame = NSScreen::frame(main_screen);
                    let backing_frame = NSScreen::convertRectToBacking_(main_screen, frame);
                    backing_frame.size.height / frame.size.height
                };

                let top = (insets.top.ceil() * scale) as usize;
                Some(Border {
                    top: ULength::new(top),
                    left: ULength::new(insets.left.ceil() as usize),
                    right: ULength::new(insets.right.ceil() as usize),
                    bottom: ULength::new(insets.bottom.ceil() as usize),
                    color: crate::color::LinearRgba::with_components(0., 0., 0., 1.),
                })
            } else {
                None
            }
        } else {
            None
        };

        Ok(Some(Parameters {
            title_bar: TitleBar {
                padding_left: ULength::new(0),
                padding_right: ULength::new(0),
                height: None,
                font_and_size: None,
            },
            border_dimensions,
        }))
    }

    fn titlebar_buttons_inset_points(&self) -> Option<f32> {
        titlebar_buttons_inset_points_for_window(self.ns_window)
    }

    fn set_integrated_titlebar_height_points(&self, height_pt: f32) {
        let height_pt = (height_pt.is_finite() && height_pt > 0.0).then_some(height_pt as f64);
        Connection::with_window_inner(self.id, move |inner| {
            inner.set_integrated_titlebar_height_points(height_pt);
            Ok(())
        });
    }
}

/// Convert from a macOS screen coordinate with the origin in the bottom left
/// to a pixel coordinate with its origin in the top left
fn cartesian_to_screen_point(cartesian: NSPoint) -> ScreenPoint {
    unsafe {
        let screens = NSScreen::screens(nil);
        let primary = screens.objectAtIndex(0);
        let frame = NSScreen::frame(primary);
        let backing_frame = NSScreen::convertRectToBacking_(primary, frame);
        let scale = backing_frame.size.height / frame.size.height;
        ScreenPoint::new(
            (cartesian.x * scale) as isize,
            ((frame.size.height - cartesian.y) * scale) as isize,
        )
    }
}

/// Convert from a pixel coordinate in the top left to a macOS screen
/// coordinate with its origin in the bottom left
fn screen_point_to_cartesian(point: ScreenPoint) -> NSPoint {
    unsafe {
        let screens = NSScreen::screens(nil);
        let primary = screens.objectAtIndex(0);
        let frame = NSScreen::frame(primary);
        let backing_frame = NSScreen::convertRectToBacking_(primary, frame);
        let scale = backing_frame.size.height / frame.size.height;
        NSPoint::new(
            point.x as f64 / scale,
            frame.size.height - (point.y as f64 / scale),
        )
    }
}

impl WindowInner {
    fn dispatch_notification<T: Any + Send + Sync>(&mut self, factory: impl FnOnce() -> T) {
        // SAFETY: Connection's owner-thread window lookup retains this
        // WindowInner and its NSView for the entire synchronous call. All
        // notification paths use that main-thread lookup; the view is never
        // borrowed after this method returns. Keep this audited dereference in
        // one place, including the lazy reservation-transfer path.
        if let Some(view) = WindowView::get_this(unsafe { &**self.view }) {
            view.inner
                .borrow_mut()
                .events
                .dispatch(WindowEvent::Notification(Box::new(factory())));
        }
    }

    fn enable_opengl(&mut self) -> anyhow::Result<Rc<glium::backend::Context>> {
        if let Some(window_view) = WindowView::get_this(unsafe { &**self.view }) {
            window_view.inner.borrow_mut().enable_opengl()
        } else {
            anyhow::bail!("window invalid");
        }
    }

    fn is_fullscreen(&mut self) -> bool {
        if self.is_native_fullscreen() {
            true
        } else if let Some(window_view) = WindowView::get_this(unsafe { &**self.view }) {
            window_view.inner.borrow().fullscreen.is_some()
        } else {
            false
        }
    }

    fn integrated_titlebar_height_pt(&self) -> Option<f64> {
        WindowView::get_this(unsafe { &**self.view })
            .and_then(|window_view| window_view.inner.borrow().integrated_titlebar_height_pt)
    }

    fn set_integrated_titlebar_height_points(&mut self, height_pt: Option<f64>) {
        if let Some(window_view) = WindowView::get_this(unsafe { &**self.view }) {
            window_view.inner.borrow_mut().integrated_titlebar_height_pt = height_pt;
        }
        if !self.is_fullscreen() {
            align_integrated_titlebar_buttons_for_window(
                *self.window,
                self.config.window_decorations,
                self.config.integrated_title_button_style,
                height_pt,
            );
        }
    }

    fn apply_decorations(&mut self) {
        if !self.is_fullscreen() {
            apply_decorations_to_window(
                &self.window,
                self.config.window_decorations,
                self.config.integrated_title_button_style,
            );
            align_integrated_titlebar_buttons_for_window(
                *self.window,
                self.config.window_decorations,
                self.config.integrated_title_button_style,
                self.integrated_titlebar_height_pt(),
            );
        }
    }

    fn toggle_native_fullscreen(&mut self) {
        unsafe {
            NSWindow::toggleFullScreen_(*self.window, nil);
        }
    }

    fn is_native_fullscreen(&self) -> bool {
        let style_mask = unsafe { NSWindow::styleMask(*self.window) };
        style_mask.contains(NSWindowStyleMask::NSFullScreenWindowMask)
    }

    /// If we were in native full screen mode, exit it and return true.
    /// Otherwise, return false
    fn exit_native_fullscreen(&mut self) -> bool {
        if self.is_native_fullscreen() {
            self.toggle_native_fullscreen();
            true
        } else {
            false
        }
    }

    /// If we were in simple full screen mode, exit it and return true.
    /// Otherwise, return false
    fn exit_simple_fullscreen(&mut self) -> bool {
        if let Some(window_view) = WindowView::get_this(unsafe { &**self.view }) {
            let is_fullscreen = window_view.inner.borrow().fullscreen.is_some();
            if is_fullscreen {
                self.toggle_simple_fullscreen();
            }
            is_fullscreen
        } else {
            false
        }
    }

    fn toggle_simple_fullscreen(&mut self) {
        let current_app = unsafe { NSApplication::sharedApplication(nil) };

        if let Some(window_view) = WindowView::get_this(unsafe { &**self.view }) {
            let fullscreen = window_view.inner.borrow_mut().fullscreen.take();
            match fullscreen {
                Some(saved_rect) => unsafe {
                    // Restore prior dimensions
                    self.window.orderOut_(nil);
                    apply_decorations_to_window(
                        &self.window,
                        self.config.window_decorations,
                        self.config.integrated_title_button_style,
                    );
                    self.window.setFrame_display_(saved_rect, YES);
                    align_integrated_titlebar_buttons_for_window(
                        *self.window,
                        self.config.window_decorations,
                        self.config.integrated_title_button_style,
                        self.integrated_titlebar_height_pt(),
                    );
                    self.window.makeKeyAndOrderFront_(nil);
                    self.window.setOpaque_(NO);
                    current_app.setPresentationOptions_(
                        NSApplicationPresentationOptions::NSApplicationPresentationDefault,
                    );
                },
                None => unsafe {
                    // Go full screen
                    let saved_rect = NSWindow::frame(*self.window);
                    window_view
                        .inner
                        .borrow_mut()
                        .fullscreen
                        .replace(saved_rect);

                    let main_screen = NSScreen::mainScreen(nil);
                    let screen_rect = NSScreen::frame(main_screen);

                    self.window.orderOut_(nil);
                    self.window
                        .setStyleMask_(NSWindowStyleMask::NSBorderlessWindowMask);
                    self.window.setFrame_display_(screen_rect, YES);
                    self.window.makeKeyAndOrderFront_(nil);
                    self.window.setOpaque_(YES);
                    current_app.setPresentationOptions_(
                        NSApplicationPresentationOptions:: NSApplicationPresentationAutoHideMenuBar
                            | NSApplicationPresentationOptions::NSApplicationPresentationAutoHideDock
                    );
                },
            }
        }
    }

    fn update_window_shadow(&mut self) {
        let is_opaque = if self.config.window_background_opacity >= 1.0 {
            YES
        } else {
            NO
        };
        unsafe {
            self.window.setOpaque_(is_opaque);
            // when transparent, also turn off the window shadow,
            // because having the shadow enabled seems to correlate
            // with ghostly remnants see:
            // https://github.com/wezterm/wezterm/issues/310.
            // But allow overriding the shadows independent of opacity as well:
            // <https://github.com/wezterm/wezterm/issues/2669>
            let shadow = if self
                .config
                .window_decorations
                .contains(WindowDecorations::MACOS_FORCE_ENABLE_SHADOW)
            {
                YES
            } else if self
                .config
                .window_decorations
                .contains(WindowDecorations::MACOS_FORCE_DISABLE_SHADOW)
            {
                NO
            } else {
                is_opaque
            };
            self.window.setHasShadow_(shadow);
        }
    }

    fn update_titlebar_background(&self) {
        if !self
            .config
            .window_decorations
            .contains(WindowDecorations::MACOS_USE_BACKGROUND_COLOR_AS_TITLEBAR_COLOR)
        {
            return;
        }

        // Set the titlebar background to the theme color falling back to black if there is no
        // specified color scheme
        let color = self
            .config
            .resolved_palette
            .background
            .unwrap_or(RgbaColor::from(SrgbaTuple(0., 0., 0., 255.)));

        unsafe {
            if let Some(titlebar_view_container) = get_titlebar_view_container(&self.window) {
                let layer: id = msg_send![*titlebar_view_container.load(), layer];

                if layer.is_null() {
                    return;
                }

                // We need to make sure to convert the config color into an sRGB CGColor or the color will be slightly off
                let srgb_cgcolor = objc2_core_graphics::CGColor::new_srgb(
                    color.0.into(),
                    color.1.into(),
                    color.2.into(),
                    color.3.into(),
                );

                let _: () = msg_send![layer, setBackgroundColor: srgb_cgcolor];
            } else {
                log::trace!("failed to get titlebar view container from window");
            }
        }
    }

    fn update_window_background_blur(&mut self) {
        unsafe {
            CGSSetWindowBackgroundBlurRadius(
                CGSMainConnectionID(),
                self.window.windowNumber(),
                self.config.macos_window_background_blur,
            );
        }
    }
}

impl WindowInner {
    fn show(&mut self) {
        unsafe {
            let nonactivating_native_e2e = super::connection::nonactivating_native_e2e_enabled();
            if !nonactivating_native_e2e {
                let current_app = NSRunningApplication::currentApplication(nil);
                current_app.activateWithOptions_(NSApplicationActivateIgnoringOtherApps);
            }

            // Stupid hack: adjust the window style mask and set it back
            // to what it was.
            // Without this, the CAMetalLayer used by webgpu seems to get
            // stuck with a scale factor of 2 despite us having configured 1.
            self.window
                .setStyleMask_(NSWindowStyleMask::NSBorderlessWindowMask);

            apply_decorations_to_window(
                &self.window,
                self.config.window_decorations,
                self.config.integrated_title_button_style,
            );
            align_integrated_titlebar_buttons_for_window(
                *self.window,
                self.config.window_decorations,
                self.config.integrated_title_button_style,
                self.integrated_titlebar_height_pt(),
            );

            self.update_titlebar_background();

            if nonactivating_native_e2e {
                self.window.orderBack_(nil);
            } else {
                self.window.makeKeyAndOrderFront_(nil);
            }
        }
        schedule_window_cover_refresh();
    }

    fn close(&mut self) {
        unsafe {
            self.window.close();
        }
    }

    fn focus(&mut self) {
        unsafe {
            self.window.makeKeyAndOrderFront_(nil);
        }
        // An inactive app's window comes to the front without becoming key.
        schedule_window_cover_refresh();
    }

    fn hide(&mut self) {
        unsafe {
            NSWindow::miniaturize_(*self.window, *self.window);
            // We could literally set it invisible like this, but
            // then there is no UI to make it visible again later.
            //let () = msg_send![*self.window, setIsVisible: NO];
        }
    }

    fn set_cursor(&mut self, cursor: Option<MouseCursor>) {
        unsafe {
            let ns_cursor_cls = class!(NSCursor);
            if let Some(cursor) = cursor {
                // Unconditionally apply the requested cursor, as there are
                // cases where macOS can decide to change the cursor to something
                // that we don't know about.
                let instance: id = match cursor {
                    MouseCursor::Arrow => msg_send![ns_cursor_cls, arrowCursor],
                    MouseCursor::Text => msg_send![ns_cursor_cls, IBeamCursor],
                    MouseCursor::Hand => msg_send![ns_cursor_cls, pointingHandCursor],
                    MouseCursor::SizeUpDown => msg_send![ns_cursor_cls, resizeUpDownCursor],
                    MouseCursor::SizeLeftRight => msg_send![ns_cursor_cls, resizeLeftRightCursor],
                };
                let () = msg_send![ns_cursor_cls, setHiddenUntilMouseMoves: NO];
                let () = msg_send![instance, set];
            } else {
                let () = msg_send![ns_cursor_cls, setHiddenUntilMouseMoves: YES];
            }
        }
    }

    fn invalidate(&mut self) {
        unsafe {
            let () = msg_send![*self.view, setNeedsDisplay: YES];
            if let Some(window_view) = WindowView::get_this(&**self.view) {
                window_view.inner.borrow_mut().invalidated = true;
            }
        }
    }
    fn set_title(&mut self, title: &str) {
        if !retitle(&mut self.title, title) {
            return;
        }
        self.apply_title();
    }

    /// Gives AppKit the newest title: at once when the title bar shows it,
    /// else at most once per `HIDDEN_TITLE_INTERVAL` (`title_apply_delay`).
    fn apply_title(&mut self) {
        if self.applied_title == self.title {
            return;
        }
        let now = Instant::now();
        let shown = self
            .config
            .window_decorations
            .contains(WindowDecorations::TITLE);
        if let Some(wait) = title_apply_delay(shown, self.title_applied_at, now) {
            if self.schedule_title_apply(wait) {
                return;
            }
        }
        let title = nsstring(&self.title);
        unsafe {
            NSWindow::setTitle_(*self.window, *title);
        }
        self.applied_title.clone_from(&self.title);
        self.title_applied_at = Some(now);
    }

    /// Runs `apply_title` again after `wait`, once per window. Returns false
    /// when the main thread refuses the timer, so the caller applies now
    /// rather than leave the title behind.
    fn schedule_title_apply(&mut self, wait: std::time::Duration) -> bool {
        if self.title_apply_scheduled {
            return true;
        }
        let Ok(reservation) = crate::reserve_window_main_thread(
            promise::spawn::MainThreadServiceClass::Render,
            4 * 1024,
            "macOS hidden title",
        ) else {
            return false;
        };
        self.title_apply_scheduled = true;
        let window_id = self.window_id;
        reservation
            .spawn_local(async move {
                promise::spawn::sleep(wait).await;
                let Some(conn) = Connection::get() else {
                    return;
                };
                let Some(handle) = conn.window_by_id(window_id) else {
                    return;
                };
                let mut inner = handle.borrow_mut();
                inner.title_apply_scheduled = false;
                inner.apply_title();
            })
            .detach();
        true
    }

    fn set_window_level(&mut self, level: WindowLevel) {
        unsafe {
            NSWindow::setLevel_(*self.window, window_level_to_nswindow_level(level));
            // Dispatch a resize event with the updated window state
            WindowView::did_resize(&mut **self.view, sel!(windowDidResize:), nil);
        }
    }

    fn set_inner_size(&mut self, width: usize, height: usize) {
        unsafe {
            let frame = NSView::frame(*self.view as *mut _);
            let backing_frame = NSView::convertRectToBacking(*self.view as *mut _, frame);
            let scale = backing_frame.size.width / frame.size.width;

            NSWindow::setContentSize_(
                *self.window,
                NSSize::new(width as f64 / scale, height as f64 / scale),
            );

            // setContentSize_ doesn't explicitly invalidate,
            // so we need to do it ourselves
            self.invalidate();
        }
    }

    fn set_window_position(&self, coords: ScreenPoint) {
        set_window_position(*self.window, coords);
    }

    fn set_text_cursor_position(&mut self, cursor: Rect) {
        let mut moved = true;
        if let Some(window_view) = WindowView::get_this(unsafe { &**self.view }) {
            let mut inner = window_view.inner.borrow_mut();
            inner.text_cursor_position = cursor;
            if self.config.use_ime {
                moved = caret_needs_announcing(&mut inner.announced_text_cursor, cursor);
            }
        }
        // Paint reports the caret on every frame. The input method asks for
        // it when it needs it (firstRectForCharacterRange), so it is told
        // only that it moved: AppKit's invalidation is the costly part.
        if self.config.use_ime && moved {
            unsafe {
                let input_context: id = msg_send![&**self.view, inputContext];
                let () = msg_send![input_context, invalidateCharacterCoordinates];
            }
        }
    }

    fn is_zoomed(&self) -> bool {
        unsafe { msg_send![*self.window, isZoomed] }
    }

    fn maximize(&mut self) {
        if !self.is_zoomed() {
            unsafe {
                NSWindow::zoom_(*self.window, nil);
            }
        }
    }

    fn restore(&mut self) {
        if self.is_zoomed() {
            unsafe {
                NSWindow::zoom_(*self.window, nil);
            }
        }
    }

    fn toggle_fullscreen(&mut self) {
        let native_fullscreen = self.config.native_macos_fullscreen_mode;

        // If they changed their config since going full screen, be sure
        // to undo whichever fullscreen mode they had active rather than
        // trying to undo the one they have configured.

        if native_fullscreen {
            if !self.exit_simple_fullscreen() {
                self.toggle_native_fullscreen();
            }
        } else {
            if !self.exit_native_fullscreen() {
                self.toggle_simple_fullscreen();
            }
        }
    }

    fn set_resize_increments(&self, incr: ResizeIncrement) {
        let min_width = incr.base_width + incr.x;
        let min_height = incr.base_height + incr.y;
        unsafe {
            self.window
                .setResizeIncrements_(NSSize::new(incr.x.into(), incr.y.into()));
            let () = msg_send![
                *self.window,
                setContentMinSize: NSSize::new(min_width.into(), min_height.into())
            ];
        }
    }

    fn config_did_change(&mut self, config: &ConfigHandle) {
        let dpi_changed =
            self.config.dpi != config.dpi || self.config.dpi_by_screen != config.dpi_by_screen;

        self.config = config.clone();
        if let Some(window_view) = WindowView::get_this(unsafe { &**self.view }) {
            let mut inner = window_view.inner.borrow_mut();
            inner.config = config.clone();
            if dpi_changed {
                inner.screen_changed = true;
            }
        }
        self.update_window_shadow();
        self.update_window_background_blur();
        self.update_titlebar_background();
        self.apply_decorations();
        // A title bar that now shows its title shows the newest one.
        self.apply_title();
        // Its opacity decides whether it covers the windows behind it.
        schedule_window_cover_refresh();
    }
}

thread_local! {
    static WINDOW_COVER_REFRESH_PENDING: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Runs [`refresh_window_cover`] once the current AppKit event has been
/// handled, when the windows' order, frames and visibility have settled.
/// Requests made before it runs share it.
fn schedule_window_cover_refresh() {
    if WINDOW_COVER_REFRESH_PENDING.with(|pending| pending.replace(true)) {
        return;
    }
    match crate::reserve_window_main_thread(
        promise::spawn::MainThreadServiceClass::Interactive,
        4 * 1024,
        "macOS window cover refresh",
    ) {
        Ok(reservation) => reservation
            .spawn_local(async {
                WINDOW_COVER_REFRESH_PENDING.with(|pending| pending.set(false));
                refresh_window_cover();
            })
            .detach(),
        Err(_) => WINDOW_COVER_REFRESH_PENDING.with(|pending| pending.set(false)),
    }
}

/// AppKit reports a window visible while any part of it may show, and on
/// macOS 26 neither a titled window nor one whose layer is not opaque hides
/// the window behind it (ft-yccm0.7 probe: a stock titled window 20 pt larger
/// on every side left the window behind it visible; an untitled window with
/// an opaque layer hid it). So FrankenTerm windows stacked behind another
/// never report occlusion and never park their surfaces (ft-34at5). This
/// also reports a window occluded while another of the app's windows covers
/// it ([`covered_windows`]).
fn refresh_window_cover() {
    let Some(conn) = Connection::get() else {
        return;
    };
    let registered: Vec<_> = conn.windows.borrow().values().map(Rc::clone).collect();
    let ordered: Vec<id> = unsafe {
        let app = NSApplication::sharedApplication(nil);
        let ordered: id = msg_send![app, orderedWindows];
        (0..ordered.count())
            .map(|index| ordered.objectAtIndex(index))
            .collect()
    };
    let mut views = Vec::with_capacity(registered.len());
    let mut facts = Vec::with_capacity(registered.len());
    for handle in registered {
        let Ok(handle) = handle.try_borrow() else {
            // A window operation holds it; look again after that.
            schedule_window_cover_refresh();
            return;
        };
        let Some(view) = WindowView::get_this(unsafe { &**handle.view }) else {
            continue;
        };
        let Ok(inner) = view.inner.try_borrow() else {
            schedule_window_cover_refresh();
            return;
        };
        let window = *handle.window;
        let (shown, alpha, frame, titled) = unsafe {
            let visible: BOOL = msg_send![window, isVisible];
            let miniaturized: BOOL = msg_send![window, isMiniaturized];
            let on_active_space: BOOL = msg_send![window, isOnActiveSpace];
            let alpha: CGFloat = msg_send![window, alphaValue];
            (
                visible == YES && miniaturized == NO && on_active_space == YES,
                alpha,
                NSWindow::frame(window),
                NSWindow::styleMask(window).contains(NSWindowStyleMask::NSTitledWindowMask),
            )
        };
        facts.push(CoverFacts {
            rank: ordered.iter().position(|ordered| *ordered == window),
            frame,
            shown,
            opaque: alpha >= 1.0 && inner.config.window_content_is_opaque(),
            titled,
        });
        views.push(Rc::clone(&view.inner));
    }
    for (inner, covered) in views.iter().zip(covered_windows(&facts)) {
        let Ok(mut inner) = inner.try_borrow_mut() else {
            schedule_window_cover_refresh();
            continue;
        };
        if inner.covered != covered {
            log::debug!(
                "window {} covered by another window: {}",
                inner.window_id,
                covered
            );
            let hidden = inner.occluded || inner.covered;
            inner.covered = covered;
            if hidden != (inner.occluded || covered) {
                inner
                    .events
                    .dispatch(WindowEvent::OcclusionChanged(!hidden));
            }
        }
    }
}

fn effective_decorations(
    mut decorations: WindowDecorations,
    integrated_title_button_style: IntegratedTitleButtonStyle,
) -> WindowDecorations {
    if integrated_title_button_style != IntegratedTitleButtonStyle::MacOsNative {
        decorations.remove(WindowDecorations::INTEGRATED_BUTTONS);
    }
    decorations
}

fn apply_decorations_to_window(
    window: &StrongPtr,
    decorations: WindowDecorations,
    integrated_title_button_style: IntegratedTitleButtonStyle,
) {
    let mask = decoration_to_mask(decorations, integrated_title_button_style);
    let decorations = effective_decorations(decorations, integrated_title_button_style);
    unsafe {
        window.setStyleMask_(mask);

        let behavior: u64 = msg_send![**window, collectionBehavior];
        let updated_behavior = collection_behavior_for_style_mask(behavior, mask);
        if updated_behavior != behavior {
            let _: () = msg_send![**window, setCollectionBehavior: updated_behavior];
        }

        let hidden = if decorations.contains(WindowDecorations::TITLE)
            || decorations.contains(WindowDecorations::INTEGRATED_BUTTONS)
        {
            NO
        } else {
            YES
        };

        for titlebar_button in &[
            appkit::NSWindowButton::NSWindowMiniaturizeButton,
            appkit::NSWindowButton::NSWindowCloseButton,
            appkit::NSWindowButton::NSWindowZoomButton,
        ] {
            let button = window.standardWindowButton_(*titlebar_button);
            let _: () = msg_send![button, setHidden: hidden];
        }

        window.setTitleVisibility_(if decorations.contains(WindowDecorations::TITLE) {
            appkit::NSWindowTitleVisibility::NSWindowTitleVisible
        } else {
            appkit::NSWindowTitleVisibility::NSWindowTitleHidden
        });

        if decorations.contains(WindowDecorations::INTEGRATED_BUTTONS)
            || decorations.contains(WindowDecorations::MACOS_USE_BACKGROUND_COLOR_AS_TITLEBAR_COLOR)
        {
            window.setTitlebarAppearsTransparent_(YES);
        } else {
            window.setTitlebarAppearsTransparent_(hidden);
        }
    }
}

fn titlebar_buttons_inset_points_for_window(window: id) -> Option<f32> {
    if window.is_null() {
        return None;
    }
    unsafe {
        let style_mask = NSWindow::styleMask(window);
        if style_mask.contains(NSWindowStyleMask::NSFullScreenWindowMask) {
            return None;
        }
        let mut max_right_edge: Option<f32> = None;
        for titlebar_button in &[
            appkit::NSWindowButton::NSWindowCloseButton,
            appkit::NSWindowButton::NSWindowMiniaturizeButton,
            appkit::NSWindowButton::NSWindowZoomButton,
        ] {
            let button = window.standardWindowButton_(*titlebar_button);
            if button.is_null() {
                continue;
            }
            let hidden: BOOL = msg_send![button, isHidden];
            if hidden == YES {
                continue;
            }
            let bounds: NSRect = msg_send![button, bounds];
            let rect_in_window: NSRect = msg_send![button, convertRect: bounds toView: nil];
            let right_edge = (rect_in_window.origin.x + rect_in_window.size.width) as f32;
            if right_edge.is_finite() && right_edge > 0.0 {
                max_right_edge =
                    Some(max_right_edge.map_or(right_edge, |prev| prev.max(right_edge)));
            }
        }
        max_right_edge
    }
}

fn align_integrated_titlebar_buttons_for_window(
    window: id,
    decorations: WindowDecorations,
    integrated_title_button_style: IntegratedTitleButtonStyle,
    integrated_height_pt: Option<f64>,
) {
    if window.is_null() {
        return;
    }
    let Some(height_pt) = integrated_height_pt.filter(|h| h.is_finite() && *h > 0.0) else {
        return;
    };
    let decorations = effective_decorations(decorations, integrated_title_button_style);
    if !decorations.contains(WindowDecorations::INTEGRATED_BUTTONS) {
        return;
    }
    unsafe {
        let style_mask = NSWindow::styleMask(window);
        if style_mask.contains(NSWindowStyleMask::NSFullScreenWindowMask) {
            return;
        }
        for titlebar_button in &[
            appkit::NSWindowButton::NSWindowCloseButton,
            appkit::NSWindowButton::NSWindowMiniaturizeButton,
            appkit::NSWindowButton::NSWindowZoomButton,
        ] {
            let button = window.standardWindowButton_(*titlebar_button);
            if button.is_null() {
                continue;
            }
            let hidden: BOOL = msg_send![button, isHidden];
            if hidden == YES {
                continue;
            }
            let superview: id = msg_send![button, superview];
            if superview.is_null() {
                continue;
            }
            let superview_bounds: NSRect = msg_send![superview, bounds];
            let superview_flipped: BOOL = msg_send![superview, isFlipped];
            let mut frame: NSRect = msg_send![button, frame];
            let target_y = centered_titlebar_button_y(
                superview_bounds,
                frame.size.height,
                superview_flipped == YES,
                height_pt,
            );
            if target_y.is_finite() && (frame.origin.y - target_y).abs() > 0.5 {
                frame.origin.y = target_y;
                let () = msg_send![button, setFrameOrigin: frame.origin];
            }
        }
    }
}

fn decoration_to_mask(
    decorations: WindowDecorations,
    integrated_title_button_style: IntegratedTitleButtonStyle,
) -> NSWindowStyleMask {
    let decorations = effective_decorations(decorations, integrated_title_button_style);
    let decorations = decorations.difference(
        WindowDecorations::MACOS_FORCE_DISABLE_SHADOW
            | WindowDecorations::MACOS_FORCE_ENABLE_SHADOW,
    );
    if decorations == WindowDecorations::TITLE | WindowDecorations::RESIZE {
        NSWindowStyleMask::NSTitledWindowMask
            | NSWindowStyleMask::NSClosableWindowMask
            | NSWindowStyleMask::NSMiniaturizableWindowMask
            | NSWindowStyleMask::NSResizableWindowMask
    } else if decorations
        == WindowDecorations::MACOS_FORCE_SQUARE_CORNERS | WindowDecorations::RESIZE
    {
        NSWindowStyleMask::NSClosableWindowMask
            | NSWindowStyleMask::NSMiniaturizableWindowMask
            | NSWindowStyleMask::NSResizableWindowMask
            | NSWindowStyleMask::NSFullSizeContentViewWindowMask
    } else if decorations == WindowDecorations::RESIZE
        || decorations == WindowDecorations::INTEGRATED_BUTTONS
        || decorations == WindowDecorations::INTEGRATED_BUTTONS | WindowDecorations::RESIZE
    {
        NSWindowStyleMask::NSTitledWindowMask
            | NSWindowStyleMask::NSClosableWindowMask
            | NSWindowStyleMask::NSMiniaturizableWindowMask
            | NSWindowStyleMask::NSResizableWindowMask
            | NSWindowStyleMask::NSFullSizeContentViewWindowMask
    } else if decorations == WindowDecorations::NONE {
        NSWindowStyleMask::NSTitledWindowMask
            | NSWindowStyleMask::NSClosableWindowMask
            | NSWindowStyleMask::NSMiniaturizableWindowMask
            | NSWindowStyleMask::NSFullSizeContentViewWindowMask
    } else if decorations == WindowDecorations::TITLE {
        NSWindowStyleMask::NSTitledWindowMask
            | NSWindowStyleMask::NSClosableWindowMask
            | NSWindowStyleMask::NSMiniaturizableWindowMask
    } else if decorations == WindowDecorations::MACOS_FORCE_SQUARE_CORNERS {
        NSWindowStyleMask::NSClosableWindowMask
            | NSWindowStyleMask::NSMiniaturizableWindowMask
            | NSWindowStyleMask::NSFullSizeContentViewWindowMask
    } else {
        NSWindowStyleMask::NSTitledWindowMask
            | NSWindowStyleMask::NSClosableWindowMask
            | NSWindowStyleMask::NSMiniaturizableWindowMask
            | NSWindowStyleMask::NSResizableWindowMask
    }
}

unsafe fn get_view_class_name(id: id) -> Option<String> {
    if id.is_null() {
        return None;
    }

    let class_name: id = msg_send![id, className];

    if class_name.is_null() {
        return None;
    }

    let cstr = CStr::from_ptr(class_name.UTF8String()).to_str();

    match cstr {
        Ok(s) => Some(s.to_string()),
        Err(_) => None,
    }
}

fn get_titlebar_view_container(window: &StrongPtr) -> Option<WeakPtr> {
    // The view container for the titlebar on macos is found next to the primary window view
    // so we need to traverse up to the super view to find it
    let super_view = get_view_superview(window)?;

    let sub_views = get_view_subviews(&super_view.load())?;

    let count = unsafe { sub_views.load().count() };

    for i in 0..count {
        let sub_view: id = unsafe { sub_views.load().objectAtIndex(i) };

        if sub_view.is_null() {
            continue;
        }

        let class_name = unsafe { get_view_class_name(sub_view)? };

        if class_name == TITLEBAR_VIEW_NAME {
            let titlebar_view = unsafe { WeakPtr::new(sub_view) };
            return Some(titlebar_view);
        }
    }

    None
}

fn get_view_superview(view: &StrongPtr) -> Option<WeakPtr> {
    let super_view_id: id = unsafe { msg_send![view.contentView(), superview] };

    if super_view_id.is_null() {
        return None;
    }

    let super_view = unsafe { WeakPtr::new(super_view_id) };

    Some(super_view)
}

fn get_view_subviews(view: &StrongPtr) -> Option<WeakPtr> {
    let sub_views_id: id = unsafe { msg_send![**view, subviews] };
    if sub_views_id.is_null() {
        return None;
    }

    let sub_views = unsafe { WeakPtr::new(sub_views_id) };
    Some(sub_views)
}

#[derive(Debug)]
struct DeadKeyState {
    /// The private dead key state preserved from UCKeyTranslate
    dead_state: u32,
}

struct Inner {
    events: WindowEventSender,
    owner_connection: std::rc::Weak<Connection>,
    registered_window: std::rc::Weak<RefCell<WindowInner>>,
    view_id: Option<WeakPtr>,
    window: Option<WeakPtr>,
    screen_changed: bool,
    paint_throttled: bool,
    /// Whether this is the key window; paces repaints by
    /// `Config::max_fps_for_focus`.
    focused: bool,
    /// No part of the window is visible (`NSWindowOcclusionState`).
    occluded: bool,
    /// Another of the app's windows hides it (`refresh_window_cover`). The
    /// window is reported occluded while either holds.
    covered: bool,
    /// The latest paint's throttle slot (`crate::repaint_slot`, ft-1w85m).
    repaint_slot: Option<Instant>,
    window_id: usize,
    invalidated: bool,
    gl_context_pair: Option<GlContextPair>,
    text_cursor_position: Rect,
    /// The caret the input method was last told about
    /// (`caret_needs_announcing`). Cleared when the window moves, resizes or
    /// changes screen: the caret's screen position follows the window.
    announced_text_cursor: Option<Rect>,
    tracking_rect_tag: NSInteger,
    hscroll_remainder: f64,
    vscroll_remainder: f64,
    last_wheel: Instant,
    /// We use this to avoid double-emitting events when
    /// procesing key-up events.
    key_is_down: Option<bool>,

    /// First in a dead-key sequence
    dead_pending: Option<DeadKeyState>,

    /// When using simple fullscreen mode, this tracks
    /// the window dimensions that need to be restored
    fullscreen: Option<NSRect>,

    config: ConfigHandle,

    /// Used to signal when IME really just swallowed a key
    ime_state: ImeDisposition,
    /// Captures the last event that had ImeDisposition::Acted,
    /// so that we can use it to generate a repeat in the cases
    /// where the IME mysteriously swallows repeats but only
    /// for certain keys.
    ime_last_event: Option<KeyEvent>,

    /// Whether we're in live resize
    live_resizing: bool,

    ime_text: String,

    /// Logical point height of the integrated fancy tab bar for vertically
    /// centering the native macOS traffic-light buttons.
    integrated_titlebar_height_pt: Option<f64>,
}

#[repr(C)]
pub struct __InputSource {
    _dummy: i32,
}
pub type InputSourceRef = *const __InputSource;

declare_TCFType!(InputSource, InputSourceRef);
impl_TCFType!(InputSource, InputSourceRef, TISInputSourceGetTypeID);

#[repr(C)]
struct UCKeyboardLayout {
    _dummy: i32,
}

type UniCharCount = std::os::raw::c_ulong;

/// key is going down
#[allow(non_upper_case_globals)]
const kUCKeyActionDown: u16 = 0;
/// key is going up
#[allow(non_upper_case_globals, dead_code)]
const kUCKeyActionUp: u16 = 1;
/// auto-key down
#[allow(non_upper_case_globals, dead_code)]
const kUCKeyActionAutoKey: u16 = 2;
/// get information for key display (as in Key Caps)
#[allow(non_upper_case_globals)]
const kUCKeyActionDisplay: u16 = 3;

extern "C" {
    fn TISInputSourceGetTypeID() -> CFTypeID;
    fn TISCopyCurrentKeyboardInputSource() -> InputSourceRef;
    fn TISGetInputSourceProperty(source: InputSourceRef, propertyKey: CFStringRef) -> CFDataRef;

    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;

    fn UCKeyTranslate(
        layout: *const UCKeyboardLayout,
        virtualKeyCode: u16,
        keyAction: u16,
        modifierKeyState: u32,
        keyboardType: u32,
        keyTranslateOptions: u32,
        deadKeyState: *mut u32,
        maxStringLength: UniCharCount,
        actualStringLength: *mut UniCharCount,
        unicodeString: *mut UniChar,
    ) -> u32;

    fn LMGetKbdType() -> u8;
}

#[derive(Debug)]
enum TranslateStatus {
    Composing(String),
    Composed(String),
    NotDead,
}

/// Represents the current keyboard layout.
/// Holds state needed to perform keymap translation.
struct Keyboard {
    _kbd: InputSource,
    layout_data: Option<CFData>,
}

/// Slightly more intelligible parameters for keymap translation
struct TranslateParams {
    virtual_key_code: u16,
    modifier_flags: NSEventModifierFlags,
    dead_state: u32,
    ignore_dead_keys: bool,
    display: bool,
}

/// The results of a keymap translation
#[derive(Debug)]
struct TranslateResults {
    dead_state: u32,
    text: String,
}

impl Keyboard {
    pub fn new() -> Self {
        let _kbd =
            unsafe { InputSource::wrap_under_create_rule(TISCopyCurrentKeyboardInputSource()) };

        let layout_data = unsafe {
            let data = TISGetInputSourceProperty(
                _kbd.as_concrete_TypeRef(),
                kTISPropertyUnicodeKeyLayoutData,
            );
            if data.is_null() {
                None
            } else {
                Some(CFData::wrap_under_get_rule(data))
            }
        };
        Self { _kbd, layout_data }
    }

    /// A wrapper around UCKeyTranslate
    pub fn translate(&self, params: TranslateParams) -> anyhow::Result<TranslateResults> {
        let layout_data = match &self.layout_data {
            Some(data) => unsafe {
                CFDataGetBytePtr(data.as_concrete_TypeRef()) as *const UCKeyboardLayout
            },
            None => std::ptr::null(),
        };

        let modifier_key_state: u32 = (params.modifier_flags.bits() >> 16) as u32 & 0xFF;

        let kbd_type = unsafe { LMGetKbdType() } as _;
        #[allow(non_upper_case_globals)]
        const kUCKeyTranslateNoDeadKeysBit: u32 = 0;

        let mut unicode_buffer = [0u16; 32];
        let mut length = 0;
        let mut dead_state = params.dead_state;
        unsafe {
            UCKeyTranslate(
                layout_data,
                params.virtual_key_code,
                if params.display {
                    kUCKeyActionDisplay
                } else {
                    kUCKeyActionDown
                },
                modifier_key_state,
                kbd_type,
                if params.ignore_dead_keys {
                    1 << kUCKeyTranslateNoDeadKeysBit
                } else {
                    0
                },
                &mut dead_state,
                unicode_buffer.len() as _,
                &mut length,
                unicode_buffer.as_mut_ptr(),
            )
        };

        let text = String::from_utf16(unsafe {
            std::slice::from_raw_parts(unicode_buffer.as_mut_ptr(), length as _)
        })?;

        Ok(TranslateResults { text, dead_state })
    }
}

impl Inner {
    fn enable_opengl(&mut self) -> anyhow::Result<Rc<glium::backend::Context>> {
        let Some(view_id) = self.view_id.as_ref() else {
            bail!("cannot enable OpenGL: macOS window view unavailable");
        };
        let view = view_id.load();
        if view.is_null() {
            bail!("cannot enable OpenGL: macOS window view was destroyed");
        }

        let glium_context = GlContextPair::create(*view)?;

        self.gl_context_pair.replace(glium_context.clone());

        Ok(glium_context.context)
    }

    /// <https://stackoverflow.com/a/22677690>
    /// <https://stackoverflow.com/a/12548163>
    /// <https://stackoverflow.com/a/8263841>
    /// <https://developer.apple.com/documentation/coreservices/1390584-uckeytranslate?language=objc>
    fn translate_key_event(
        &mut self,
        virtual_key_code: u16,
        modifier_flags: NSEventModifierFlags,
    ) -> anyhow::Result<TranslateStatus> {
        let keyboard = Keyboard::new();

        let mods = key_modifiers(modifier_flags);

        let config = &self.config;

        let use_dead_keys = if !config.use_dead_keys {
            false
        } else if mods.contains(Modifiers::LEFT_ALT) {
            config.send_composed_key_when_left_alt_is_pressed
        } else if mods.contains(Modifiers::RIGHT_ALT) {
            config.send_composed_key_when_right_alt_is_pressed
        } else {
            true
        };

        if let Some(DeadKeyState { dead_state }) = self.dead_pending.take() {
            let result = keyboard.translate(TranslateParams {
                virtual_key_code,
                modifier_flags,
                dead_state,
                ignore_dead_keys: false,
                display: true,
            })?;

            // If length == 0 it means that they double-pressed the dead key.
            // We treat that the same as the dead key disabled state:
            // we want to clock through a space keypress so that we clear
            // the state and output the original keypress.
            let generate_space = !use_dead_keys || result.text.is_empty();

            if generate_space {
                // synthesize a SPACE press to
                // elicit the underlying key code and get out
                // of the dead key state
                let result = keyboard.translate(TranslateParams {
                    virtual_key_code,
                    modifier_flags,
                    dead_state: result.dead_state,
                    ignore_dead_keys: false,
                    display: false,
                })?;
                Ok(TranslateStatus::Composed(result.text))
            } else {
                Ok(TranslateStatus::Composed(result.text))
            }
        } else if use_dead_keys {
            let result = keyboard.translate(TranslateParams {
                virtual_key_code,
                modifier_flags,
                dead_state: 0,
                ignore_dead_keys: false,
                display: false,
            })?;

            self.dead_pending.replace(DeadKeyState {
                dead_state: result.dead_state,
            });

            // Get the non-dead-key rendition to show as the composing state
            let composing = keyboard.translate(TranslateParams {
                virtual_key_code,
                modifier_flags,
                dead_state: 0,
                ignore_dead_keys: true,
                display: true,
            })?;

            Ok(TranslateStatus::Composing(composing.text))
        } else {
            Ok(TranslateStatus::NotDead)
        }
    }
}

const VIEW_CLS_NAME: &str = "FrankenTermWindowView";
const WINDOW_CLS_NAME: &str = "FrankenTermWindow";
const TITLEBAR_VIEW_NAME: &str = "NSTitlebarContainerView";

struct WindowView {
    inner: Rc<RefCell<Inner>>,
}

pub fn superclass(this: &Object) -> &'static Class {
    unsafe {
        let superclass: id = msg_send![this, superclass];
        &*(superclass as *const _)
    }
}

fn dpi_for_window_screen(ns_window: *mut Object, config: &ConfigHandle) -> Option<f64> {
    if config.dpi_by_screen.is_empty() {
        return config.dpi;
    }

    let screen = unsafe { msg_send![ns_window, screen] };
    let info = crate::os::macos::connection::nsscreen_to_screen_info(screen);

    config.dpi_by_screen.get(&info.name).copied()
}

#[allow(clippy::identity_op)]
fn decode_mouse_buttons(mask: u64) -> MouseButtons {
    let mut buttons = MouseButtons::NONE;

    if (mask & (1 << 0)) != 0 {
        buttons |= MouseButtons::LEFT;
    }
    if (mask & (1 << 1)) != 0 {
        buttons |= MouseButtons::RIGHT;
    }
    if (mask & (1 << 2)) != 0 {
        buttons |= MouseButtons::MIDDLE;
    }
    if (mask & (1 << 3)) != 0 {
        buttons |= MouseButtons::X1;
    }
    if (mask & (1 << 4)) != 0 {
        buttons |= MouseButtons::X2;
    }
    buttons
}

fn key_modifiers(flags: NSEventModifierFlags) -> Modifiers {
    let mut mods = Modifiers::NONE;

    if flags.contains(NSEventModifierFlags::NSShiftKeyMask) {
        mods |= Modifiers::SHIFT;
    }
    if flags.contains(NSEventModifierFlags::NSAlternateKeyMask) && (flags.bits() & 0x20) != 0 {
        mods |= Modifiers::LEFT_ALT | Modifiers::ALT;
    }
    if flags.contains(NSEventModifierFlags::NSAlternateKeyMask) && (flags.bits() & 0x40) != 0 {
        mods |= Modifiers::RIGHT_ALT | Modifiers::ALT;
    }
    if flags.contains(NSEventModifierFlags::NSControlKeyMask) {
        mods |= Modifiers::CTRL;
    }
    if flags.contains(NSEventModifierFlags::NSCommandKeyMask) {
        mods |= Modifiers::SUPER;
    }

    mods
}

/// We register our own subclass of NSWindow so that we can override
/// canBecomeKeyWindow so that our simple fullscreen style can keep
/// focus once the titlebar has been removed; the default behavior of
/// NSWindow is to reject focus when it doesn't have a titlebar!
fn get_window_class() -> &'static Class {
    Class::get(WINDOW_CLS_NAME).unwrap_or_else(|| {
        let mut cls = ClassDecl::new(WINDOW_CLS_NAME, class!(NSWindow))
            .expect("Unable to register Window class");

        extern "C" fn yes(_: &mut Object, _: Sel) -> BOOL {
            YES
        }

        extern "C" fn paste(this: &mut Object, _sel: Sel, sender: id) {
            unsafe {
                let content_view: id = msg_send![this, contentView];
                if !content_view.is_null() {
                    let responds: BOOL = msg_send![content_view, respondsToSelector: sel!(paste:)];
                    if responds == YES {
                        let () = msg_send![content_view, paste: sender];
                    }
                }
            }
        }

        unsafe {
            cls.add_method(
                sel!(canBecomeKeyWindow),
                yes as extern "C" fn(&mut Object, Sel) -> BOOL,
            );
            cls.add_method(
                sel!(canBecomeMainWindow),
                yes as extern "C" fn(&mut Object, Sel) -> BOOL,
            );
            cls.add_method(sel!(paste:), paste as extern "C" fn(&mut Object, Sel, id));
        }

        cls.register()
    })
}

impl WindowView {
    extern "C" fn dealloc(this: &mut Object, _sel: Sel) {
        Self::drop_inner(this);
        unsafe {
            let superclass = superclass(this);
            let () = msg_send![super(this, superclass), dealloc];
        }
    }

    fn drop_inner(this: &mut Object) {
        unsafe {
            let myself: *mut c_void = *this.get_ivar(VIEW_CLS_NAME);
            this.set_ivar(VIEW_CLS_NAME, std::ptr::null_mut::<c_void>());

            if !myself.is_null() {
                let myself = Box::from_raw(myself as *mut Self);
                drop(myself);
            }
        }
    }

    // Called by the inputContext manager when the IME processes events.
    // We need to translate the selector back into appropriate key
    // sequences
    extern "C" fn do_command_by_selector(this: &mut Object, _sel: Sel, a_selector: Sel) {
        let selector = format!("{:?}", a_selector);
        log::trace!("do_command_by_selector {:?}", selector);

        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();
            inner.ime_state = ImeDisposition::Continue;
            inner.ime_last_event.take();
        }
    }

    extern "C" fn has_marked_text(this: &mut Object, _sel: Sel) -> BOOL {
        if let Some(myself) = Self::get_this(this) {
            let inner = myself.inner.borrow();
            if inner.ime_text.is_empty() {
                NO
            } else {
                YES
            }
        } else {
            NO
        }
    }

    extern "C" fn marked_range(this: &mut Object, _sel: Sel) -> NSRange {
        if let Some(myself) = Self::get_this(this) {
            let inner = myself.inner.borrow();
            log::trace!("marked_range {:?}", inner.ime_text);
            if inner.ime_text.is_empty() {
                NSRange::new(NSNotFound as _, 0)
            } else {
                NSRange::new(0, inner.ime_text.len() as u64)
            }
        } else {
            NSRange::new(NSNotFound as _, 0)
        }
    }

    extern "C" fn selected_range(_this: &mut Object, _sel: Sel) -> NSRange {
        NSRange::new(NSNotFound as _, 0)
    }

    // Called by the IME when inserting composed text and/or emoji
    extern "C" fn insert_text_replacement_range(
        this: &mut Object,
        _sel: Sel,
        astring: id,
        replacement_range: NSRange,
    ) {
        let s = unsafe { nsstring_to_str(astring) };
        log::trace!(
            "insert_text_replacement_range {} {:?}",
            s,
            replacement_range
        );
        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();

            let key_is_down = inner.key_is_down.take().unwrap_or(true);

            let key = KeyCode::composed(s);

            let event = KeyEvent {
                key,
                modifiers: Modifiers::NONE,
                leds: KeyboardLedStatus::empty(),
                repeat_count: 1,
                key_is_down,
                raw: None,
            };

            inner.ime_text.clear();
            inner
                .events
                .dispatch(WindowEvent::AdviseDeadKeyStatus(DeadKeyStatus::None));
            inner.ime_last_event.replace(event.clone());
            inner.events.dispatch(WindowEvent::KeyEvent(event));
            inner.ime_state = ImeDisposition::Acted;
        }
    }

    extern "C" fn set_marked_text_selected_range_replacement_range(
        this: &mut Object,
        _sel: Sel,
        astring: id,
        selected_range: NSRange,
        replacement_range: NSRange,
    ) {
        let s = unsafe { nsstring_to_str(astring) };
        log::trace!(
            "set_marked_text_selected_range_replacement_range {} {:?} {:?}",
            s,
            selected_range,
            replacement_range
        );
        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();
            inner.ime_text = s.to_string();

            /*
            let key_is_down = inner.key_is_down.take().unwrap_or(true);

            let key = KeyCode::composed(s);

            let event = KeyEvent {
                key,
                modifiers: Modifiers::NONE,
                repeat_count: 1,
                key_is_down,
            }
            .normalize_shift();

            inner.ime_last_event.replace(event.clone());
            inner.events.dispatch(WindowEvent::KeyEvent(event));
            */
            inner.ime_last_event.take();
            inner.ime_state = ImeDisposition::Acted;
        }
    }

    extern "C" fn unmark_text(this: &mut Object, _sel: Sel) {
        log::trace!("unmarkText");
        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();
            // FIXME: docs say to insert the text here,
            // but iterm doesn't... and we've never seen
            // this get called so far?
            inner.ime_text.clear();
            inner.ime_last_event.take();
            inner.ime_state = ImeDisposition::Acted;
        }
    }

    extern "C" fn valid_attributes_for_marked_text(_this: &mut Object, _sel: Sel) -> id {
        // FIXME: returns NSArray<NSAttributedStringKey> *
        // log::trace!("valid_attributes_for_marked_text");
        // nil
        unsafe { NSArray::arrayWithObjects(nil, &[]) }
    }

    extern "C" fn attributed_substring_for_proposed_range(
        _this: &mut Object,
        _sel: Sel,
        _proposed_range: NSRange,
        _actual_range: NSRangePointer,
    ) -> id {
        log::trace!(
            "attributedSubstringForProposedRange {:?} {:?}",
            _proposed_range,
            _actual_range
        );
        nil
    }

    extern "C" fn character_index_for_point(
        _this: &mut Object,
        _sel: Sel,
        _point: NSPoint,
    ) -> NSUInteger {
        NSNotFound as _
    }

    extern "C" fn first_rect_for_character_range(
        this: &mut Object,
        _sel: Sel,
        range: NSRange,
        actual: NSRangePointer,
    ) -> NSRect {
        // Returns a rect in screen coordinates; this is used to place
        // the input method editor
        log::trace!(
            "firstRectForCharacterRange: range:{:?} actual:{:?}",
            range,
            actual
        );
        let window: id = unsafe { msg_send![this, window] };
        let frame = unsafe { NSWindow::frame(window) };
        let content: NSRect = unsafe { msg_send![window, contentRectForFrameRect: frame] };
        let backing_frame: NSRect = unsafe { msg_send![this, convertRectToBacking: frame] };
        let scale = frame.size.width / backing_frame.size.width;

        if let Some(this) = Self::get_this(this) {
            let cursor_pos = this
                .inner
                .borrow()
                .text_cursor_position
                .to_f64()
                .scale(scale, scale);

            NSRect::new(
                NSPoint::new(
                    content.origin.x + cursor_pos.min_x(),
                    content.origin.y + content.size.height - cursor_pos.max_y(),
                ),
                NSSize::new(cursor_pos.size.width, cursor_pos.size.height),
            )
        } else {
            frame
        }
    }

    extern "C" fn accepts_first_mouse(_this: &mut Object, _sel: Sel, _nsevent: id) -> BOOL {
        YES
    }

    extern "C" fn accepts_first_responder(_this: &mut Object, _sel: Sel) -> BOOL {
        YES
    }

    extern "C" fn view_did_change_effective_appearance(this: &mut Object, _sel: Sel) {
        if let Some(this) = Self::get_this(this) {
            if let Some(conn) = Connection::get() {
                let appearance = conn.get_appearance();
                this.inner
                    .borrow_mut()
                    .events
                    .dispatch(WindowEvent::AppearanceChanged(appearance));
            }
        }
    }

    extern "C" fn update_tracking_areas(this: &mut Object, _sel: Sel) {
        let frame = unsafe { NSView::frame(this as *mut _) };

        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();
            if let Some(ref view) = inner.view_id {
                let view = view.load();
                if view.is_null() {
                    return;
                }

                let tag = inner.tracking_rect_tag;
                if tag != 0 {
                    unsafe {
                        let () = msg_send![*view, removeTrackingRect: tag];
                    }
                }

                let rect = NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(frame.size.width, frame.size.height),
                );
                inner.tracking_rect_tag = unsafe {
                    msg_send![*view, addTrackingRect: rect owner: *view userData: nil assumeInside: NO]
                };
            }
        }
    }

    extern "C" fn window_should_close(this: &mut Object, _sel: Sel, _id: id) -> BOOL {
        unsafe {
            let () = msg_send![this, setNeedsDisplay: YES];
        }

        if let Some(this) = Self::get_this(this) {
            this.inner
                .borrow_mut()
                .events
                .dispatch(WindowEvent::CloseRequested);
            NO
        } else {
            YES
        }
    }

    /// Ensure that the menubar is shown when we transition from a fullscreen window
    /// to either a non-fullscreen window or no windows.
    /// Without this, we can end up in a state where the menu bar is invisible when
    /// it should otherwise be visible, and it is especially confusing when there
    /// are no windows.
    fn update_application_presentation(&self, is_key: bool) {
        let is_simple_full_screen;
        let native_full_screen;

        {
            let inner = self.inner.borrow();
            native_full_screen = inner.config.native_macos_fullscreen_mode;
            is_simple_full_screen = inner.fullscreen.is_some();
        }

        if !native_full_screen {
            let current_app = unsafe { NSApplication::sharedApplication(nil) };
            let target_options = match (is_key, is_simple_full_screen) {
                (true, true) => {
                    NSApplicationPresentationOptions::NSApplicationPresentationAutoHideMenuBar
                        | NSApplicationPresentationOptions::NSApplicationPresentationAutoHideDock
                }
                (true, false) | (false, _) => {
                    NSApplicationPresentationOptions::NSApplicationPresentationDefault
                }
            };
            unsafe {
                let current_options: NSApplicationPresentationOptions =
                    msg_send![current_app, presentationOptions];
                if current_options != target_options {
                    current_app.setPresentationOptions_(target_options);
                }
            }
        }
    }

    fn realign_integrated_buttons(&self) {
        let params = self.inner.try_borrow().ok().and_then(|inner| {
            if inner.fullscreen.is_some() {
                return None;
            }
            let window = inner.window.as_ref()?.load();
            Some((
                window,
                inner.config.window_decorations,
                inner.config.integrated_title_button_style,
                inner.integrated_titlebar_height_pt,
            ))
        });
        if let Some((window, decorations, style, height_pt)) = params {
            align_integrated_titlebar_buttons_for_window(*window, decorations, style, height_pt);
        }
    }

    extern "C" fn did_become_key(this: &mut Object, _sel: Sel, _id: id) {
        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();
            inner.focused = true;
            // A throttle taken at a lower unfocused rate would hold the
            // focus repaint back for up to that longer interval. Let the
            // paint that the focus change requests start now; the stale
            // completion then leaves the new throttle alone (slot check).
            if inner.paint_throttled
                && inner.config.max_fps_for_focus(false) < inner.config.max_fps_for_focus(true)
            {
                inner.paint_throttled = false;
            }
            inner.events.dispatch(WindowEvent::FocusChanged(true));
            drop(inner);
            this.update_application_presentation(true);
            this.realign_integrated_buttons();
        }
        // Becoming key usually brings the window to the front.
        schedule_window_cover_refresh();
    }

    extern "C" fn did_exit_full_screen(this: &mut Object, _sel: Sel, _notification: id) {
        if let Some(this) = Self::get_this(this) {
            this.realign_integrated_buttons();
        }
        schedule_window_cover_refresh();
    }

    extern "C" fn did_change_occlusion_state(this: &mut Object, _sel: Sel, notification: id) {
        // NSWindowOcclusionStateVisible: some part of the window is visible.
        const VISIBLE: NSUInteger = 1 << 1;
        let window: id = unsafe { msg_send![notification, object] };
        if window.is_null() {
            return;
        }
        let state: NSUInteger = unsafe { msg_send![window, occlusionState] };
        let occluded = state & VISIBLE == 0;
        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();
            let hidden = inner.occluded || inner.covered;
            inner.occluded = occluded;
            if hidden != (occluded || inner.covered) {
                inner
                    .events
                    .dispatch(WindowEvent::OcclusionChanged(!hidden));
            }
        }
        // A window AppKit hides or shows may cover others.
        schedule_window_cover_refresh();
    }

    extern "C" fn did_resign_key(this: &mut Object, _sel: Sel, _id: id) {
        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();
            inner.focused = false;
            inner.events.dispatch(WindowEvent::FocusChanged(false));
            drop(inner);
            this.update_application_presentation(true);
        }
        schedule_window_cover_refresh();
    }

    // Switch the coordinate system to have 0,0 in the top left
    extern "C" fn is_flipped(_this: &Object, _sel: Sel) -> BOOL {
        YES
    }

    // Tell the window/view/layer stuff that we only have a single opaque
    // thing in the window so that it can optimize rendering
    extern "C" fn is_opaque(_this: &Object, _sel: Sel) -> BOOL {
        NO
    }

    // Don't use Cocoa native window tabbing
    extern "C" fn allow_automatic_tabbing(_this: &Object, _sel: Sel) -> BOOL {
        NO
    }

    extern "C" fn paste(this: &mut Object, _sel: Sel, _sender: id) {
        if Self::get_this(this).is_none() {
            return;
        }
        // Read NSPasteboard inside AppKit's standard `paste:` responder action
        // BEFORE borrowing `this.inner` so macOS Pasteboard Privacy recognizes
        // the user gesture and any modal approval dialog cannot trigger a
        // re-entrant `RefCell` borrow panic.
        let prefetched = ClipboardContext::new()
            .read()
            .map_err(|e| anyhow!("Failed to get clipboard:{}", e));
        let _guard = PrefetchedPasteGuard::install(prefetched);
        if let Some(this) = Self::get_this(this) {
            this.inner
                .borrow_mut()
                .events
                .dispatch(WindowEvent::PerformKeyAssignment(KeyAssignment::PasteFrom(
                    ClipboardPasteSource::Clipboard,
                )));
        }
    }

    extern "C" fn frankenterm_perform_key_assignment(
        this: &mut Object,
        _sel: Sel,
        menu_item: *mut Object,
    ) {
        let menu_item = MenuItem::with_menu_item(menu_item);
        // Safe because frankentermPerformKeyAssignment: is only used with KeyAssignment
        let action = menu_item.get_represented_item();
        log::debug!("frankenterm_perform_key_assignment {action:?}",);
        match action {
            Some(RepresentedItem::KeyAssignment(action)) => {
                if let Some(this) = Self::get_this(this) {
                    this.inner
                        .borrow_mut()
                        .events
                        .dispatch(WindowEvent::PerformKeyAssignment(action));
                }
            }
            None => {}
        }
    }

    extern "C" fn window_will_close(this: &mut Object, _sel: Sel, _id: id) {
        if let Some(this) = Self::get_this(this) {
            let (owner, registered_window, window_id) = {
                let inner = this.inner.borrow();
                (
                    inner.owner_connection.upgrade(),
                    inner.registered_window.upgrade(),
                    inner.window_id,
                )
            };
            // Advise the window of its impending death
            this.inner
                .borrow_mut()
                .events
                .dispatch(WindowEvent::Destroyed);
            if let (Some(owner), Some(expected)) = (owner, registered_window) {
                let retired = crate::connection::remove_exact_window_registration(
                    &owner.windows,
                    window_id,
                    &expected,
                );
                if retired.is_some()
                    && Connection::get().is_some_and(|current| Rc::ptr_eq(&current, &owner))
                {
                    this.update_application_presentation(false);
                }
                drop(retired);
            }
        }
        // The windows it covered show once it is gone.
        schedule_window_cover_refresh();
    }

    fn mouse_common(this: &mut Object, nsevent: id, kind: MouseEventKind) {
        let view = this as id;
        let coords;
        let mouse_buttons;
        let modifiers;
        let screen_coords;
        unsafe {
            let point = NSView::convertPoint_fromView_(view, nsevent.locationInWindow(), nil);
            let rect = NSRect::new(NSPoint::new(0., 0.), NSSize::new(point.x, point.y));
            let backing_rect = NSView::convertRectToBacking(view, rect);
            // backing_rect computes abs() values, so we need to restore the sign
            // from the original point
            coords = NSPoint::new(
                f64::copysign(backing_rect.size.width, point.x),
                f64::copysign(backing_rect.size.height, point.y),
            );
            mouse_buttons = decode_mouse_buttons(NSEvent::pressedMouseButtons(nsevent));
            modifiers = key_modifiers(nsevent.modifierFlags());
            screen_coords = NSEvent::mouseLocation(nsevent);
        }
        let event = MouseEvent {
            kind,
            coords: Point::new(coords.x as isize, coords.y as isize),
            screen_coords: cartesian_to_screen_point(screen_coords),
            mouse_buttons,
            modifiers,
        };

        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();
            inner.events.dispatch(WindowEvent::MouseEvent(event));
        }
    }

    extern "C" fn mouse_up(this: &mut Object, _sel: Sel, nsevent: id) {
        Self::mouse_common(this, nsevent, MouseEventKind::Release(MousePress::Left));
    }

    extern "C" fn mouse_down(this: &mut Object, _sel: Sel, nsevent: id) {
        Self::mouse_common(this, nsevent, MouseEventKind::Press(MousePress::Left));
    }
    extern "C" fn right_mouse_up(this: &mut Object, _sel: Sel, nsevent: id) {
        Self::mouse_common(this, nsevent, MouseEventKind::Release(MousePress::Right));
    }

    extern "C" fn other_mouse_up(this: &mut Object, _sel: Sel, nsevent: id) {
        // Safety: We know this is an button event
        unsafe {
            let button_number = NSEvent::buttonNumber(nsevent);
            // Button 2 is the middle mouse button (scroll wheel)
            // but is the dedicated middle mouse button on 4 button mouses
            if button_number == 2 {
                Self::mouse_common(this, nsevent, MouseEventKind::Release(MousePress::Middle));
            }
        }
    }

    extern "C" fn scroll_wheel(this: &mut Object, _sel: Sel, nsevent: id) {
        let precise = unsafe { nsevent.hasPreciseScrollingDeltas() } == YES;
        let scale = if precise {
            // Devices with precise deltas report number of pixels scrolled.
            // At this layer we don't know how many pixels comprise a cell
            // in the terminal widget, and our abstraction doesn't allow being
            // told what that amount should be, so we come up with a hard
            // coded factor based on the likely default font size and dpi
            // to make the scroll speed feel a bit better.
            15.0
        } else {
            // Whereas imprecise deltas report the number of lines scrolled,
            // so we want to report those lines here wholesale.
            1.0
        };
        let mut vert_delta = unsafe { nsevent.scrollingDeltaY() } / scale;
        let mut horz_delta = unsafe { nsevent.scrollingDeltaX() } / scale;

        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();

            let elapsed = inner.last_wheel.elapsed();

            // If it's been a while since the last wheel movement,
            // we want to clear out any accumulated fractional amount
            // and round this event up to 1 line so that we get an
            // immediate scroll on the first move.
            let stale = std::time::Duration::from_millis(250);
            if elapsed >= stale {
                if vert_delta != 0.0 && vert_delta.abs() < 1.0 {
                    vert_delta = round_away_from_zerof(vert_delta);
                }
                if horz_delta != 0.0 && horz_delta.abs() < 1.0 {
                    horz_delta = round_away_from_zerof(horz_delta);
                }
                inner.vscroll_remainder = 0.;
                inner.hscroll_remainder = 0.;
            }

            inner.last_wheel = Instant::now();

            // Reset remainder when changing scroll direction
            if vert_delta.signum() != inner.vscroll_remainder.signum() {
                inner.vscroll_remainder = 0.;
            }
            if horz_delta.signum() != inner.hscroll_remainder.signum() {
                inner.hscroll_remainder = 0.;
            }

            vert_delta += inner.vscroll_remainder;
            horz_delta += inner.hscroll_remainder;

            inner.vscroll_remainder = vert_delta.fract();
            inner.hscroll_remainder = horz_delta.fract();

            vert_delta = vert_delta.trunc();
            horz_delta = horz_delta.trunc();
        }

        if vert_delta.abs() < 1.0 && horz_delta.abs() < 1.0 {
            return;
        }

        let kind = if vert_delta.abs() > horz_delta.abs() {
            MouseEventKind::VertWheel(round_away_from_zero(vert_delta))
        } else {
            MouseEventKind::HorzWheel(round_away_from_zero(horz_delta))
        };
        Self::mouse_common(this, nsevent, kind);
    }

    extern "C" fn right_mouse_down(this: &mut Object, _sel: Sel, nsevent: id) {
        Self::mouse_common(this, nsevent, MouseEventKind::Press(MousePress::Right));
    }

    extern "C" fn other_mouse_down(this: &mut Object, _sel: Sel, nsevent: id) {
        // Safety: See `other_mouse_up`
        unsafe {
            let button_number = NSEvent::buttonNumber(nsevent);
            // See `other_mouse_up`
            if button_number == 2 {
                Self::mouse_common(this, nsevent, MouseEventKind::Press(MousePress::Middle));
            }
        }
    }

    extern "C" fn mouse_moved_or_dragged(this: &mut Object, _sel: Sel, nsevent: id) {
        Self::mouse_common(this, nsevent, MouseEventKind::Move);
    }

    extern "C" fn mouse_exited(this: &mut Object, _sel: Sel, _nsevent: id) {
        if let Some(myself) = Self::get_this(this) {
            myself
                .inner
                .borrow_mut()
                .events
                .dispatch(WindowEvent::MouseLeave);
        }
    }

    fn key_common(this: &mut Object, nsevent: id, key_is_down: bool) {
        let is_a_repeat = unsafe { nsevent.isARepeat() == YES };
        let chars = unsafe { nsstring_to_str(nsevent.characters()) };
        let unmod = unsafe { nsstring_to_str(nsevent.charactersIgnoringModifiers()) };
        let modifier_flags = unsafe { nsevent.modifierFlags() };
        let modifiers = key_modifiers(modifier_flags);
        let leds = if modifier_flags.bits() & (1 << 16) != 0 {
            KeyboardLedStatus::CAPS_LOCK
        } else {
            KeyboardLedStatus::empty()
        };
        let virtual_key = unsafe { nsevent.keyCode() };

        log::debug!(
            "key_common: chars=`{}` unmod=`{}` modifiers=`{:?}` virtual_key={:?} key_is_down:{}",
            chars.escape_debug(),
            unmod.escape_debug(),
            modifiers,
            virtual_key,
            key_is_down
        );

        // `Delete` on macos is really Backspace and emits BS.
        // `Fn-Delete` emits DEL.
        // Alt-Delete is mapped by the IME to be equivalent to Fn-Delete.
        // We want to emit Alt-BS in that situation.
        let (prefer_vkey, unmod) =
            if virtual_key == kVK_Delete && modifiers.contains(Modifiers::ALT) {
                (true, "\x08")
            } else if virtual_key == kVK_Tab {
                (true, "\t")
            } else if virtual_key == kVK_Delete {
                (true, "\x08")
            } else if virtual_key == kVK_ANSI_KeypadEnter {
                // https://github.com/wezterm/wezterm/issues/739
                // Keypad enter sends ctrl-c for some reason; explicitly
                // treat that as enter here.
                (true, "\r")
            } else {
                (false, unmod)
            };

        // Shift-Tab on macOS produces \x19 for some reason.
        // Rewrite it to something we understand.
        // <https://github.com/wezterm/wezterm/issues/1902>
        let chars = if virtual_key == kVK_Tab && modifiers.contains(Modifiers::SHIFT) {
            "\t"
        } else {
            chars
        };

        let phys_code = vkey_to_phys(virtual_key);
        let raw_key_handled = Handled::new();
        let raw_key_event = RawKeyEvent {
            key: if unmod.is_empty() {
                match phys_code {
                    Some(phys) => KeyCode::Physical(phys),
                    None => KeyCode::RawCode(virtual_key as _),
                }
            } else {
                KeyCode::composed(unmod)
            },
            phys_code,
            raw_code: virtual_key as _,
            leds,
            modifiers,
            repeat_count: 1,
            key_is_down,
            handled: raw_key_handled.clone(),
        };
        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();
            inner
                .events
                .dispatch(WindowEvent::RawKeyEvent(raw_key_event.clone()));
        }

        if raw_key_handled.is_handled() {
            log::trace!("raw key was handled; not processing further");
            return;
        }

        let chars = if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();

            if chars.is_empty() || inner.dead_pending.is_some() {
                // Dead key!
                if !key_is_down {
                    return;
                }

                match inner.translate_key_event(virtual_key, modifier_flags) {
                    Ok(TranslateStatus::Composing(composing)) => {
                        // Next key press in dead key sequence is pending.
                        inner.events.dispatch(WindowEvent::AdviseDeadKeyStatus(
                            DeadKeyStatus::Composing(composing),
                        ));

                        return;
                    }
                    Ok(TranslateStatus::Composed(translated)) => {
                        inner
                            .events
                            .dispatch(WindowEvent::AdviseDeadKeyStatus(DeadKeyStatus::None));
                        let event = KeyEvent {
                            key: KeyCode::composed(&translated),
                            modifiers: Modifiers::NONE,
                            leds: KeyboardLedStatus::empty(),
                            repeat_count: 1,
                            key_is_down,
                            raw: None,
                        };
                        inner.events.dispatch(WindowEvent::KeyEvent(event));
                        return;
                    }
                    Ok(TranslateStatus::NotDead) => {
                        // Turned out that while it would have been a dead
                        // key combo, our send_composed_key_when_XXX settings
                        // said otherwise. Let's continue as if it was not
                        // a dead key.
                        unmod
                    }
                    Err(e) => {
                        log::error!("Failed to translate dead key: {}", e);
                        return;
                    }
                }
            } else {
                chars
            }
        } else {
            return;
        };

        let config_handle = config::configuration();
        let use_ime = config_handle.use_ime;
        let send_composed_key_when_left_alt_is_pressed =
            config_handle.send_composed_key_when_left_alt_is_pressed;
        let send_composed_key_when_right_alt_is_pressed =
            config_handle.send_composed_key_when_right_alt_is_pressed;

        // If unmod is empty it most likely means that the user has selected
        // an alternate keymap that has a chorded representation of eg: an ASCII
        // character.  One example of this is selecting a Norwegian keymap on
        // a US keyboard.  The `~` symbol is produced by pressing CTRL-].
        // That shows up here as unmod=`` with modifiers=CTRL.  In this situation
        // we want to cancel the modifiers out so that we just focus on
        // `chars` instead.
        let modifiers = if unmod.is_empty() {
            Modifiers::NONE
        } else {
            modifiers
        };

        let alt_mods = Modifiers::LEFT_ALT | Modifiers::RIGHT_ALT | Modifiers::ALT;
        let only_left_alt = (modifiers & alt_mods) == (Modifiers::LEFT_ALT | Modifiers::ALT);
        let only_right_alt = (modifiers & alt_mods) == (Modifiers::RIGHT_ALT | Modifiers::ALT);

        // Also respect `send_composed_key_when_(left|right)_alt_is_pressed` configs
        // when `use_ime` is true.
        let forward_to_ime = {
            if (only_left_alt && !send_composed_key_when_left_alt_is_pressed)
                || (only_right_alt && !send_composed_key_when_right_alt_is_pressed)
            {
                false
            } else {
                modifiers.is_empty()
                    || modifiers.intersects(config_handle.macos_forward_to_ime_modifier_mask)
            }
        };

        if key_is_down && use_ime && forward_to_ime {
            if let Some(myself) = Self::get_this(this) {
                let mut inner = myself.inner.borrow_mut();
                inner.key_is_down.replace(key_is_down);
                inner.ime_state = ImeDisposition::None;
                inner.ime_text.clear();
            }

            unsafe {
                let array: id = msg_send![class!(NSArray), arrayWithObject: nsevent];
                let _: () = msg_send![this, interpretKeyEvents: array];

                if let Some(myself) = Self::get_this(this) {
                    let mut inner = myself.inner.borrow_mut();
                    log::trace!(
                        "IME state: {:?}, last_event: {:?}",
                        inner.ime_state,
                        inner.ime_last_event
                    );
                    match inner.ime_state {
                        ImeDisposition::Continue => {
                            // IME handled the event by generating NOOP;
                            // let's continue with our normal handling
                            // code below.
                            inner.ime_last_event.take();
                        }
                        ImeDisposition::Acted => {
                            // The key caused the IME to call one of our
                            // callbacks, which may have generated an event and
                            // stashed it into ime_last_event.
                            // If it didn't generate an event, then a composition
                            // is pending.
                            let status = if inner.ime_last_event.is_none() {
                                DeadKeyStatus::Composing(inner.ime_text.clone())
                            } else {
                                DeadKeyStatus::None
                            };
                            inner
                                .events
                                .dispatch(WindowEvent::AdviseDeadKeyStatus(status));
                            return;
                        }
                        ImeDisposition::None => {
                            // The IME clocked something in its state,
                            // but didn't call one of our callbacks.
                            // In theory, we should stop here, but the IME
                            // mysteriously swallows key repeats for certain
                            // keys (i.e. b, f, j, m, p, q, v, x) but not others.
                            // To compensate for that, if the current event
                            // is a repeat, and the IME previously generated
                            // `Acted`, we will assume that we're safe to replay
                            // that last action.
                            if is_a_repeat {
                                if let Some(event) = inner.ime_last_event.clone() {
                                    inner.events.dispatch(WindowEvent::KeyEvent(event));
                                    return;
                                }
                            }
                            let status = if inner.ime_text.is_empty() {
                                DeadKeyStatus::None
                            } else {
                                DeadKeyStatus::Composing(inner.ime_text.clone())
                            };
                            inner
                                .events
                                .dispatch(WindowEvent::AdviseDeadKeyStatus(status));
                            return;
                        }
                    }
                }
            }
        }

        fn key_string_to_key_code(s: &str) -> Option<KeyCode> {
            let mut char_iter = s.chars();
            if let Some(first_char) = char_iter.next() {
                if char_iter.next().is_none() {
                    // A single unicode char
                    Some(function_key_to_keycode(first_char))
                } else {
                    Some(KeyCode::Composed(s.to_owned()))
                }
            } else {
                None
            }
        }

        // When both shift and alt are pressed, macos appears to swap `chars` with `unmod`,
        // which isn't particularly helpful. eg: ALT+SHIFT+` produces chars='`' and unmod='~'
        // In this case, we take the key from unmod.
        // We leave `raw` set to None as we want to preserve the value of modifiers.
        // <https://github.com/wezterm/wezterm/issues/1706>.
        // We can't do this for every ALT+SHIFT combo, as the weird behavior doesn't
        // apply to eg: ALT+SHIFT+789 for Norwegian layouts
        // <https://github.com/wezterm/wezterm/issues/760>
        let swap_unmod_and_chars = (modifiers.contains(Modifiers::SHIFT | Modifiers::ALT)
            && virtual_key == kVK_ANSI_Grave)
            ||
            // <https://github.com/wezterm/wezterm/issues/1907>
            (modifiers.contains(Modifiers::SHIFT | Modifiers::CTRL)
                && virtual_key == kVK_ANSI_Slash);

        if let Some(key) = key_string_to_key_code(chars).or_else(|| key_string_to_key_code(unmod)) {
            let (key, raw_key) = if prefer_vkey {
                match phys_code {
                    Some(phys) => (phys.to_key_code(), None),
                    None => {
                        log::error!(
                            "prefer_vkey=true, but phys_code is None. {:?}",
                            raw_key_event
                        );
                        return;
                    }
                }
            } else if (only_left_alt && !send_composed_key_when_left_alt_is_pressed)
                || (only_right_alt && !send_composed_key_when_right_alt_is_pressed)
            {
                // Take the unmodified key only!
                match key_string_to_key_code(unmod) {
                    Some(key) => (key, None),
                    None => return,
                }
            } else if chars.is_empty() || chars == unmod {
                (key, None)
            } else if swap_unmod_and_chars {
                match key_string_to_key_code(unmod) {
                    Some(key) => (key, None),
                    None => return,
                }
            } else {
                let raw = key_string_to_key_code(unmod);
                match (&key, &raw) {
                    // Avoid eg: \x01 when we can use CTRL-A.
                    // This also helps to keep the correct sequence for backspace/delete.
                    // But take care: on German layouts CTRL-Backslash has unmod="/"
                    // but chars="\x1c"; we only want to do this transformation when
                    // chars and unmod have that base ASCII relationship.
                    // <https://github.com/wezterm/wezterm/issues/1891>
                    (KeyCode::Char(c), Some(KeyCode::Char(raw)))
                        if is_ascii_control(*c) == Some(raw.to_ascii_lowercase()) =>
                    {
                        (KeyCode::Char(*raw), None)
                    }
                    _ => (key, raw),
                }
            };

            let modifiers = if raw_key.is_some() {
                Modifiers::NONE
            } else {
                modifiers
            };

            let event = KeyEvent {
                key,
                modifiers,
                leds,
                repeat_count: 1,
                key_is_down,
                raw: Some(raw_key_event),
            }
            .normalize_shift()
            .resurface_positional_modifier_key();

            log::debug!(
                "key_common {:?} (chars={:?} unmod={:?} modifiers={:?})",
                event,
                chars,
                unmod,
                modifiers
            );

            if let Some(myself) = Self::get_this(this) {
                let mut inner = myself.inner.borrow_mut();
                // Don't clear the last IME event when a key is up otherwise it
                // could mess up the succeeding key repeats.
                if key_is_down {
                    inner.ime_last_event.take();
                }
                inner.events.dispatch(WindowEvent::KeyEvent(event));
            }
        }
    }

    /// A menu action can synchronously reenter this view. Only inspect state in
    /// this predicate; the RefCell guard must be gone before native dispatch.
    fn owns_font_menu_event(this: &Object, event: id) -> bool {
        unsafe {
            let event_type: u64 = msg_send![event, type];
            if event_type != NSEventType::NSKeyDown as u64 {
                return false;
            }
            let app = appkit::NSApp();
            let active: BOOL = msg_send![app, isActive];
            let modal: id = msg_send![app, modalWindow];
            let window: id = msg_send![this, window];
            let key_window: id = msg_send![app, keyWindow];
            let event_window: id = msg_send![event, window];
            if active != YES
                || !modal.is_null()
                || window.is_null()
                || key_window != window
                || event_window != window
            {
                return false;
            }
            let first_responder: id = msg_send![window, firstResponder];
            let sheet: id = msg_send![window, attachedSheet];
            if !std::ptr::eq(first_responder, this as *const Object as id) || !sheet.is_null() {
                return false;
            }
        }
        let Some(myself) = Self::get_this(this) else {
            return false;
        };
        let Ok(inner) = myself.inner.try_borrow() else {
            return false;
        };
        inner.ime_text.is_empty() && inner.dead_pending.is_none()
    }

    fn perform_font_menu_equivalent(this: &Object, nsevent: id) -> bool {
        // Same-binary native diagnostic control: 1 restores the original full
        // menu route for font shortcuts only. It does not change rendering,
        // bindings or any other platform's event dispatch. Read once per process.
        static DISABLE_FONT_MENU_ACCELERATOR: std::sync::OnceLock<bool> =
            std::sync::OnceLock::new();
        let disabled = *DISABLE_FONT_MENU_ACCELERATOR.get_or_init(|| {
            std::env::var_os("FRANKENTERM_DISABLE_FONT_MENU_ACCELERATOR")
                .is_some_and(|value| value == "1")
        });
        if !disabled && Self::owns_font_menu_event(this, nsevent) {
            if let Some(menu) = Menu::get_main_menu() {
                // AppKit owns this event and calls the view on its main thread.
                // The predicate drops its WindowInner borrow before the menu
                // invokes frankentermPerformKeyAssignment synchronously.
                if unsafe {
                    menu.perform_font_key_equivalent(nsevent, || {
                        Self::owns_font_menu_event(this, nsevent)
                    })
                } {
                    return true;
                }
            }
        }
        false
    }

    extern "C" fn perform_key_equivalent(this: &mut Object, _sel: Sel, nsevent: id) -> BOOL {
        let chars = unsafe { nsstring_to_str(nsevent.characters()) };
        let modifier_flags = unsafe { nsevent.modifierFlags() };
        let modifiers = key_modifiers(modifier_flags);

        log::trace!(
            "perform_key_equivalent: chars=`{}` modifiers=`{:?}`",
            chars.escape_debug(),
            modifiers,
        );

        if (chars == "." && modifiers == Modifiers::SUPER)
            || (chars == "\u{1b}" && modifiers == Modifiers::CTRL)
            || (chars == "\t" && modifiers == Modifiers::CTRL)
            || (chars == "\x19"/* Shift-Tab: See issue #1902 */)
        {
            // Synthesize a key down event for this, because macOS will
            // not do that, even though we tell it that we handled this event.
            // <https://github.com/wezterm/wezterm/issues/1867>
            Self::key_common(this, nsevent, true);

            // Prevent macOS from calling doCommandBySelector(cancel:)
            YES
        } else if Self::perform_font_menu_equivalent(this, nsevent) {
            YES
        } else {
            // Allow macOS to process built-in shortcuts like CMD-`
            // to cycle though windows
            NO
        }
    }

    extern "C" fn flags_changed(this: &mut Object, _sel: Sel, nsevent: id) {
        let modifier_flags = unsafe { nsevent.modifierFlags() };
        let modifiers = key_modifiers(modifier_flags);
        let leds = if modifier_flags.bits() & (1 << 16) != 0 {
            KeyboardLedStatus::CAPS_LOCK
        } else {
            KeyboardLedStatus::empty()
        };

        if let Some(myself) = Self::get_this(this) {
            let mut inner = myself.inner.borrow_mut();
            inner
                .events
                .dispatch(WindowEvent::AdviseModifiersLedStatus(modifiers, leds));
        }
    }

    extern "C" fn key_down(this: &mut Object, _sel: Sel, nsevent: id) {
        Self::key_common(this, nsevent, true);
    }

    extern "C" fn key_up(this: &mut Object, _sel: Sel, nsevent: id) {
        Self::key_common(this, nsevent, false);
    }

    extern "C" fn did_change_screen(this: &mut Object, _sel: Sel, _notification: id) {
        log::trace!("did_change_screen");
        if let Some(this) = Self::get_this(this) {
            // Just set a flag; we don't want to react immediately
            // as this even fires as part of a live move and the
            // resize flow may try to re-position the window to
            // the wrong place.
            let mut inner = this.inner.borrow_mut();
            inner.screen_changed = true;
            inner.announced_text_cursor = None;
            drop(inner);
            this.realign_integrated_buttons();
        }
        schedule_window_cover_refresh();
    }

    extern "C" fn will_start_live_resize(this: &mut Object, _sel: Sel, _notification: id) {
        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();
            inner.live_resizing = true;
        }
    }

    extern "C" fn did_end_live_resize(this: &mut Object, sel: Sel, notification: id) {
        if let Some(window) = Self::get_this(this) {
            window.inner.borrow_mut().live_resizing = false;
        } else {
            return;
        }
        // Cocoa need not send another geometry change after mouse-up. Publish
        // the non-live boundary even when the final dimensions are unchanged.
        // The RefCell borrow above must end before did_resize borrows it again.
        Self::did_resize(this, sel, notification);
    }

    extern "C" fn did_resize(this: &mut Object, _sel: Sel, _notification: id) {
        let frame = unsafe { NSView::frame(this as *mut _) };
        let backing_frame = unsafe { NSView::convertRectToBacking(this as *mut _, frame) };
        let (pixel_width, pixel_height) = backing_dimensions_from_rect(backing_frame);
        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();
            inner.announced_text_cursor = None;

            if let Some(gl_context_pair) = inner.gl_context_pair.as_ref() {
                gl_context_pair.backend.resize((pixel_width, pixel_height));
            }

            // This is a little gross; ideally we'd call
            // WindowInner:is_fullscreen to determine this, but
            // we can't get a mutable reference to it from here
            // as we can be called in a context where something
            // higher up the callstack already has a mutable
            // reference and we'd panic.
            let is_full_screen = inner.fullscreen.is_some()
                || inner.window.as_ref().is_some_and(|window| {
                    let window = window.load();
                    let style_mask = unsafe { NSWindow::styleMask(*window) };
                    style_mask.contains(NSWindowStyleMask::NSFullScreenWindowMask)
                });

            let live_resizing = inner.live_resizing;

            // Note: isZoomed can falsely return YES in situations such as
            // the current screen changing. We cannot detect that case here.
            // There is some logic to compensate for this in
            // wezterm-gui/src/termwindow/resize.rs.
            // <https://github.com/wezterm/wezterm/issues/3503>
            let is_zoomed = !is_full_screen
                && inner.window.as_ref().is_some_and(|window| {
                    let window = window.load();
                    unsafe { msg_send![*window, isZoomed] }
                });

            let window_level = inner
                .window
                .as_ref()
                .map(|window| {
                    let level = unsafe { window.load().level() };
                    nswindow_level_to_window_level(level)
                })
                .unwrap_or_default();

            let level_state = match window_level {
                WindowLevel::AlwaysOnBottom => WindowState::ALWAYS_ON_BOTTOM,
                WindowLevel::AlwaysOnTop => WindowState::ALWAYS_ON_TOP,
                WindowLevel::Normal => WindowState::default(),
            };

            let screen_state = match (is_full_screen, is_zoomed) {
                (true, _) => WindowState::FULL_SCREEN,
                (_, true) => WindowState::MAXIMIZED,
                _ => WindowState::default(),
            };

            let dpi = inner
                .window
                .as_ref()
                .and_then(|window| {
                    let window = window.load();
                    dpi_for_window_screen(*window, &inner.config)
                })
                .unwrap_or(crate::DEFAULT_DPI * (backing_frame.size.width / frame.size.width))
                as usize;

            inner.events.dispatch(WindowEvent::Resized {
                dimensions: Dimensions {
                    pixel_width: pixel_width as usize,
                    pixel_height: pixel_height as usize,
                    dpi,
                },
                window_state: screen_state | level_state,
                live_resizing,
            });
            drop(inner);
            this.realign_integrated_buttons();
        }
        schedule_window_cover_refresh();
    }

    /// Moving a window can cover or uncover others, and moves its caret on
    /// screen: the next frame tells the input method again.
    extern "C" fn did_move(this: &mut Object, _sel: Sel, _notification: id) {
        if let Some(this) = Self::get_this(this) {
            // A move can be reported from inside an AppKit call made while
            // the view state is borrowed; then the next resize or move
            // clears it instead.
            if let Ok(mut inner) = this.inner.try_borrow_mut() {
                inner.announced_text_cursor = None;
            }
        }
        schedule_window_cover_refresh();
    }

    extern "C" fn update_layer(_view: &mut Object, _sel: Sel) {
        log::trace!("update_layer called");
    }

    extern "C" fn wants_update_layer(_view: &mut Object, _sel: Sel) -> BOOL {
        log::trace!("wants_update_layer called");
        YES
    }

    extern "C" fn display_layer(view: &mut Object, sel: Sel, _layer_id: id) {
        Self::draw_rect(
            view,
            sel,
            NSRect::new(NSPoint::new(0., 0.), NSSize::new(0., 0.)),
        )
    }

    extern "C" fn draw_layer_in_context(
        _view: &mut Object,
        _sel: Sel,
        _layer_id: id,
        _context: id,
    ) {
    }

    extern "C" fn layer_should_inherit_contents_scale_from_window(
        _: &Object,
        _: Sel,
        layer: *mut Object,
        _: CGFloat,
        _: *mut Object,
    ) -> BOOL {
        log::trace!("layer_should_inherit_contents_scale_from_window");
        unsafe {
            let () = msg_send![layer, setContentsScale: 1.0];
        }
        YES
    }

    extern "C" fn make_backing_layer(view: &mut Object, _: Sel) -> id {
        log::trace!("make_backing_layer");
        let class = class!(CAMetalLayer);
        unsafe {
            // Use type method to get a instance of CAMetalLayer.
            // So that we don't have to worry about retaining/releasing it.
            let layer: id = msg_send![class, layer];
            let () = msg_send![layer, setDelegate: view];
            let () = msg_send![layer, setContentsScale: 1.0];
            let () = msg_send![layer, setOpaque: NO];
            layer
        }
    }

    extern "C" fn draw_rect(view: &mut Object, sel: Sel, _dirty_rect: NSRect) {
        if let Some(this) = Self::get_this(view) {
            let mut inner = this.inner.borrow_mut();

            if inner.screen_changed {
                // If the screen resolution changed (which can also
                // happen if the window was dragged to another monitor
                // with different dpi), then we treat this as a resize
                // event that will in turn trigger an invalidation
                // and a repaint.
                inner.screen_changed = false;
                drop(inner);
                Self::did_resize(view, sel, nil);
                return;
            }

            if inner.paint_throttled && !inner.live_resizing {
                inner.invalidated = true;
            } else {
                let paint_started = Instant::now();
                inner.events.dispatch(WindowEvent::NeedRepaint);
                inner.invalidated = false;
                if inner.live_resizing {
                    // AppKit expects this resized layer to be painted in the
                    // current display transaction. Keep any existing throttle
                    // owner, but do not create a timer for every drag frame.
                    return;
                }
                inner.paint_throttled = true;

                let window_id = inner.window_id;
                let interval = config::frame_interval_for_max_fps(
                    inner.config.max_fps_for_focus(inner.focused),
                );
                let slot = crate::repaint_slot(inner.repaint_slot, paint_started, interval);
                inner.repaint_slot = Some(slot);
                let connection = Connection::get().map(|connection| Rc::downgrade(&connection));
                let original_state = Rc::downgrade(&this.inner);
                if let Ok(reservation) = crate::reserve_window_main_thread(
                    promise::spawn::MainThreadServiceClass::Render,
                    4 * 1024,
                    "macOS repaint throttle",
                ) {
                    reservation
                        .spawn_local(crate::complete_repaint_after_interval(
                            slot,
                            interval,
                            move || {
                                let Some(connection) = connection.and_then(|weak| weak.upgrade())
                                else {
                                    return;
                                };
                                let Some(current) = Connection::get() else {
                                    return;
                                };
                                if !Rc::ptr_eq(&connection, &current) {
                                    return;
                                }
                                let Some(original_state) = original_state.upgrade() else {
                                    return;
                                };
                                let Some(handle) = connection.window_by_id(window_id) else {
                                    return;
                                };
                                // Retain the native view only after the timer wakes, and release
                                // every RefCell guard before reentrant AppKit invalidation.
                                let view = handle.borrow().view.clone();
                                let Some(window_view) = WindowView::get_this(unsafe { &**view })
                                else {
                                    return;
                                };
                                if !Rc::ptr_eq(&window_view.inner, &original_state) {
                                    return;
                                }
                                let invalidated = {
                                    let mut state = original_state.borrow_mut();
                                    if state.repaint_slot != Some(slot) {
                                        // A newer paint owns the throttle:
                                        // focus released this one early.
                                        return;
                                    }
                                    state.paint_throttled = false;
                                    state.invalidated
                                };
                                if invalidated {
                                    unsafe {
                                        let () = msg_send![*view, setNeedsDisplay: YES];
                                    }
                                }
                            },
                        ))
                        .detach();
                } else {
                    inner.paint_throttled = false;
                }
            }
        }
    }

    extern "C" fn dragging_entered(this: &mut Object, _: Sel, sender: id) -> BOOL {
        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();

            let pb: id = unsafe { msg_send![sender, draggingPasteboard] };
            if pb.is_null() {
                return NO;
            }

            let filenames =
                unsafe { NSPasteboard::propertyListForType(pb, appkit::NSFilenamesPboardType) };
            if filenames.is_null() {
                return NO;
            }

            let paths = unsafe { filenames.iter() }
                .map(|file| unsafe {
                    let path = nsstring_to_str(file);
                    PathBuf::from(path)
                })
                .collect::<Vec<_>>();
            inner.events.dispatch(WindowEvent::DraggedFile(paths));
        }
        YES
    }

    extern "C" fn perform_drag_operation(this: &mut Object, _: Sel, sender: id) -> BOOL {
        if let Some(this) = Self::get_this(this) {
            let mut inner = this.inner.borrow_mut();

            let pb: id = unsafe { msg_send![sender, draggingPasteboard] };
            if pb.is_null() {
                return NO;
            }

            let filenames =
                unsafe { NSPasteboard::propertyListForType(pb, appkit::NSFilenamesPboardType) };
            if filenames.is_null() {
                return NO;
            }

            let paths = unsafe { filenames.iter() }
                .map(|file| unsafe {
                    let path = nsstring_to_str(file);
                    PathBuf::from(path)
                })
                .collect::<Vec<_>>();
            inner.events.dispatch(WindowEvent::DroppedFile(paths));
        }
        YES
    }

    #[allow(clippy::mut_from_ref)]
    fn get_this(this: &Object) -> Option<&mut Self> {
        unsafe {
            let myself: *mut c_void = *this.get_ivar(VIEW_CLS_NAME);
            if myself.is_null() {
                None
            } else {
                Some(&mut *(myself as *mut Self))
            }
        }
    }

    fn init_with_frame(inner: &Rc<RefCell<Inner>>, rect: NSRect) -> anyhow::Result<StrongPtr> {
        let cls = Self::get_class();

        let view_id: id = unsafe { msg_send![cls, alloc] };
        let view_id: StrongPtr = unsafe { StrongPtr::new(msg_send![view_id, initWithFrame:rect]) };
        inner.borrow_mut().view_id.replace(view_id.weak());

        let view = Box::into_raw(Box::new(Self {
            inner: Rc::clone(inner),
        }));

        unsafe {
            (**view_id).set_ivar(VIEW_CLS_NAME, view as *mut c_void);
        }

        Ok(view_id)
    }

    fn get_class() -> &'static Class {
        Class::get(VIEW_CLS_NAME).unwrap_or_else(Self::define_class)
    }

    fn define_class() -> &'static Class {
        let mut cls = ClassDecl::new(VIEW_CLS_NAME, class!(NSView))
            .expect("Unable to register WindowView class");

        cls.add_ivar::<*mut c_void>(VIEW_CLS_NAME);
        cls.add_protocol(
            Protocol::get("NSTextInputClient").expect("failed to get NSTextInputClient protocol"),
        );

        cls.add_protocol(Protocol::get("CALayerDelegate").expect("CALayerDelegate not defined"));

        unsafe {
            cls.add_method(
                sel!(dealloc),
                WindowView::dealloc as extern "C" fn(&mut Object, Sel),
            );

            cls.add_method(
                sel!(frankentermPerformKeyAssignment:),
                Self::frankenterm_perform_key_assignment
                    as extern "C" fn(&mut Object, Sel, *mut Object),
            );

            cls.add_method(
                sel!(paste:),
                Self::paste as extern "C" fn(&mut Object, Sel, id),
            );

            cls.add_method(
                sel!(windowWillClose:),
                Self::window_will_close as extern "C" fn(&mut Object, Sel, id),
            );

            cls.add_method(
                sel!(windowShouldClose:),
                Self::window_should_close as extern "C" fn(&mut Object, Sel, id) -> BOOL,
            );

            cls.add_method(
                sel!(makeBackingLayer),
                Self::make_backing_layer as extern "C" fn(&mut Object, Sel) -> id,
            );

            cls.add_method(
                sel!(layer:shouldInheritContentsScale:fromWindow:),
                Self::layer_should_inherit_contents_scale_from_window
                    as extern "C" fn(&Object, Sel, *mut Object, CGFloat, *mut Object) -> BOOL,
            );

            cls.add_method(
                sel!(drawRect:),
                Self::draw_rect as extern "C" fn(&mut Object, Sel, NSRect),
            );

            cls.add_method(
                sel!(updateLayer),
                Self::update_layer as extern "C" fn(&mut Object, Sel),
            );

            cls.add_method(
                sel!(wantsUpdateLayer),
                Self::wants_update_layer as extern "C" fn(&mut Object, Sel) -> BOOL,
            );

            cls.add_method(
                sel!(displayLayer:),
                Self::display_layer as extern "C" fn(&mut Object, Sel, id),
            );

            cls.add_method(
                sel!(drawLayer:inContext:),
                Self::draw_layer_in_context as extern "C" fn(&mut Object, Sel, id, id),
            );

            cls.add_method(
                sel!(isFlipped),
                Self::is_flipped as extern "C" fn(&Object, Sel) -> BOOL,
            );

            cls.add_method(
                sel!(isOpaque),
                Self::is_opaque as extern "C" fn(&Object, Sel) -> BOOL,
            );

            cls.add_method(
                sel!(allowsAutomaticWindowTabbing),
                Self::allow_automatic_tabbing as extern "C" fn(&Object, Sel) -> BOOL,
            );

            cls.add_method(
                sel!(windowWillStartLiveResize:),
                Self::will_start_live_resize as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(windowDidEndLiveResize:),
                Self::did_end_live_resize as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(windowDidResize:),
                Self::did_resize as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(windowDidChangeScreen:),
                Self::did_change_screen as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(windowDidMove:),
                Self::did_move as extern "C" fn(&mut Object, Sel, id),
            );

            cls.add_method(
                sel!(windowDidBecomeKey:),
                Self::did_become_key as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(windowDidExitFullScreen:),
                Self::did_exit_full_screen as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(windowDidResignKey:),
                Self::did_resign_key as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(windowDidChangeOcclusionState:),
                Self::did_change_occlusion_state as extern "C" fn(&mut Object, Sel, id),
            );

            cls.add_method(
                sel!(mouseMoved:),
                Self::mouse_moved_or_dragged as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(mouseDragged:),
                Self::mouse_moved_or_dragged as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(rightMouseDragged:),
                Self::mouse_moved_or_dragged as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(mouseDown:),
                Self::mouse_down as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(mouseUp:),
                Self::mouse_up as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(rightMouseDown:),
                Self::right_mouse_down as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(rightMouseUp:),
                Self::right_mouse_up as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(otherMouseDragged:),
                Self::mouse_moved_or_dragged as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(otherMouseDown:),
                Self::other_mouse_down as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(otherMouseUp:),
                Self::other_mouse_up as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(scrollWheel:),
                Self::scroll_wheel as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(mouseExited:),
                Self::mouse_exited as extern "C" fn(&mut Object, Sel, id),
            );

            cls.add_method(
                sel!(keyDown:),
                Self::key_down as extern "C" fn(&mut Object, Sel, id),
            );
            cls.add_method(
                sel!(keyUp:),
                Self::key_up as extern "C" fn(&mut Object, Sel, id),
            );

            cls.add_method(
                sel!(performKeyEquivalent:),
                Self::perform_key_equivalent as extern "C" fn(&mut Object, Sel, id) -> BOOL,
            );

            cls.add_method(
                sel!(acceptsFirstResponder),
                Self::accepts_first_responder as extern "C" fn(&mut Object, Sel) -> BOOL,
            );

            cls.add_method(
                sel!(acceptsFirstMouse:),
                Self::accepts_first_mouse as extern "C" fn(&mut Object, Sel, id) -> BOOL,
            );

            cls.add_method(
                sel!(viewDidChangeEffectiveAppearance),
                Self::view_did_change_effective_appearance as extern "C" fn(&mut Object, Sel),
            );

            cls.add_method(
                sel!(updateTrackingAreas),
                Self::update_tracking_areas as extern "C" fn(&mut Object, Sel),
            );

            cls.add_method(
                sel!(flagsChanged:),
                Self::flags_changed as extern "C" fn(&mut Object, Sel, id),
            );

            // NSTextInputClient

            cls.add_method(
                sel!(hasMarkedText),
                Self::has_marked_text as extern "C" fn(&mut Object, Sel) -> BOOL,
            );
            cls.add_method(
                sel!(markedRange),
                Self::marked_range as extern "C" fn(&mut Object, Sel) -> NSRange,
            );
            cls.add_method(
                sel!(selectedRange),
                Self::selected_range as extern "C" fn(&mut Object, Sel) -> NSRange,
            );
            cls.add_method(
                sel!(setMarkedText:selectedRange:replacementRange:),
                Self::set_marked_text_selected_range_replacement_range
                    as extern "C" fn(&mut Object, Sel, id, NSRange, NSRange),
            );
            cls.add_method(
                sel!(unmarkText),
                Self::unmark_text as extern "C" fn(&mut Object, Sel),
            );
            cls.add_method(
                sel!(validAttributesForMarkedText),
                Self::valid_attributes_for_marked_text as extern "C" fn(&mut Object, Sel) -> id,
            );
            cls.add_method(
                sel!(doCommandBySelector:),
                Self::do_command_by_selector as extern "C" fn(&mut Object, Sel, Sel),
            );

            cls.add_method(
                sel!( attributedSubstringForProposedRange:actualRange:),
                Self::attributed_substring_for_proposed_range
                    as extern "C" fn(&mut Object, Sel, NSRange, NSRangePointer) -> id,
            );
            cls.add_method(
                sel!(insertText:replacementRange:),
                Self::insert_text_replacement_range as extern "C" fn(&mut Object, Sel, id, NSRange),
            );

            cls.add_method(
                sel!(characterIndexForPoint:),
                Self::character_index_for_point
                    as extern "C" fn(&mut Object, Sel, NSPoint) -> NSUInteger,
            );
            cls.add_method(
                sel!(firstRectForCharacterRange:actualRange:),
                Self::first_rect_for_character_range
                    as extern "C" fn(&mut Object, Sel, NSRange, NSRangePointer) -> NSRect,
            );
            cls.add_method(
                sel!(draggingEntered:),
                Self::dragging_entered as extern "C" fn(&mut Object, Sel, id) -> BOOL,
            );
            cls.add_method(
                sel!(performDragOperation:),
                Self::perform_drag_operation as extern "C" fn(&mut Object, Sel, id) -> BOOL,
            );
        }

        cls.register()
    }
}
