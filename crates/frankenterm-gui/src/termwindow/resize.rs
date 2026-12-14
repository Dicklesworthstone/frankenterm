use crate::resize_increment_calculator::ResizeIncrementCalculator;
use crate::shapecache::{CachedShape, ShapeCacheKey};
use crate::termwindow::render::{
    LineQuadCacheKey, LineQuadCacheValue, LineToEleShapeCacheKey, LineToElementShapeItem,
};
use crate::utilsprites::RenderMetrics;
use ::window::{Dimensions, ResizeIncrement, Window, WindowOps, WindowState};
use config::{ConfigHandle, DimensionContext};
use frankenterm_font::FontConfiguration;
use lfucache::LfuCache;
use mux::Mux;
use std::cell::RefCell;
use std::rc::Rc;
use wezterm_term::TerminalSize;

/// Synchronous glyph warm-up budget applied on a font scale change (ft-uroqc).
/// Scale changes are rare, user-initiated events (zoom / DPI change), so a
/// budget pre-rasterizes the common ASCII/Latin set at the new `CellMetricKey`.
/// It is checked between synchronous operations, so an individual shaping or
/// raster call can exceed it. The value is a perf knob,
/// not a correctness parameter — warm-up is idempotent and any unwarmed glyph
/// still rasterizes lazily on first paint exactly as before. Tunable once
/// a native scale-change-to-present experiment qualifies a replacement.
const SCALE_CHANGE_GLYPH_WARMUP_BUDGET: std::time::Duration = std::time::Duration::from_millis(16);

/// Minimum interval between active-tab mux `tab.resize` dispatches during an
/// interactive `live_resizing` drag. Inactive tabs are deferred until the live
/// resize gesture ends so each drag step does not broadcast an N-tab resize
/// storm over the mux connection.
const LIVE_RESIZE_MUX_THROTTLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LiveResizeCommitAction {
    None,
    ActiveTabOnly(TerminalSize),
    AllTabs(TerminalSize),
}

#[derive(Clone, Debug, Default)]
pub(super) struct LiveResizeMuxThrottle {
    last_active_dispatch: Option<std::time::Instant>,
    last_active_size: Option<TerminalSize>,
    pending_size: Option<TerminalSize>,
    trailing_flush_scheduled: bool,
    generation: u64,
}

impl LiveResizeMuxThrottle {
    fn has_pending(&self) -> bool {
        self.pending_size.is_some()
    }

    fn on_grid_size_change(
        &mut self,
        size: TerminalSize,
        live_resizing: bool,
        now: std::time::Instant,
    ) -> (LiveResizeCommitAction, Option<(u64, std::time::Duration)>) {
        if !live_resizing {
            self.generation = self.generation.wrapping_add(1);
            self.last_active_dispatch = None;
            self.last_active_size = None;
            self.pending_size = None;
            self.trailing_flush_scheduled = false;
            return (LiveResizeCommitAction::AllTabs(size), None);
        }

        self.pending_size = Some(size);
        let elapsed = self
            .last_active_dispatch
            .map(|last| now.saturating_duration_since(last));
        if elapsed.is_none_or(|elapsed| elapsed >= LIVE_RESIZE_MUX_THROTTLE_INTERVAL) {
            self.last_active_dispatch = Some(now);
            self.last_active_size = Some(size);
            self.trailing_flush_scheduled = false;
            (LiveResizeCommitAction::ActiveTabOnly(size), None)
        } else if !self.trailing_flush_scheduled {
            self.trailing_flush_scheduled = true;
            let delay =
                LIVE_RESIZE_MUX_THROTTLE_INTERVAL.saturating_sub(elapsed.unwrap_or_default());
            (LiveResizeCommitAction::None, Some((self.generation, delay)))
        } else {
            (LiveResizeCommitAction::None, None)
        }
    }

    fn on_trailing_flush(
        &mut self,
        generation: u64,
        now: std::time::Instant,
    ) -> LiveResizeCommitAction {
        if generation != self.generation {
            return LiveResizeCommitAction::None;
        }
        self.trailing_flush_scheduled = false;
        let Some(size) = self.pending_size else {
            return LiveResizeCommitAction::None;
        };
        if self.last_active_size == Some(size) {
            return LiveResizeCommitAction::None;
        }
        self.last_active_dispatch = Some(now);
        self.last_active_size = Some(size);
        LiveResizeCommitAction::ActiveTabOnly(size)
    }

    fn finish_gesture(&mut self) -> LiveResizeCommitAction {
        self.generation = self.generation.wrapping_add(1);
        self.last_active_dispatch = None;
        self.last_active_size = None;
        self.trailing_flush_scheduled = false;
        self.pending_size.take().map_or(
            LiveResizeCommitAction::None,
            LiveResizeCommitAction::AllTabs,
        )
    }
}

/// Put visible work ahead of hidden tabs on the shared mux connection. Keep
/// every tab's resize and preserve the relative order of the remaining tabs.
/// A missing active index falls back to the original order.
fn resize_tab_indices(tab_count: usize, active_index: usize) -> impl Iterator<Item = usize> {
    let active = (active_index < tab_count).then_some(active_index);
    active
        .into_iter()
        .chain((0..tab_count).filter(move |index| Some(*index) != active))
}

/// Finite production reasons, shared by cache mutation, overlay hooks and
/// content-free render traces. Row-keyed causes retain global caches: line
/// content/sequence, cursor, selection, composition, position and expiration
/// remain the existing per-entry authorities. This is not a second damage or
/// presentation generation, and does not enable sparse painting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RenderInvalidationCause {
    Content,
    TerminalGrid,
    FontMetrics,
    Palette,
    Overlay,
    Cursor,
    Selection,
    Ime,
    Image,
    SurfaceSize,
    Projection,
    DisplayDpi,
    AtlasResource,
    FallbackFont,
    Focus,
    Viewport,
    UnknownFull,
}

impl RenderInvalidationCause {
    const ALL: [Self; 17] = [
        Self::Content,
        Self::TerminalGrid,
        Self::FontMetrics,
        Self::Palette,
        Self::Overlay,
        Self::Cursor,
        Self::Selection,
        Self::Ime,
        Self::Image,
        Self::SurfaceSize,
        Self::Projection,
        Self::DisplayDpi,
        Self::AtlasResource,
        Self::FallbackFont,
        Self::Focus,
        Self::Viewport,
        Self::UnknownFull,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::TerminalGrid => "terminal_grid",
            Self::FontMetrics => "font_metrics",
            Self::Palette => "palette",
            Self::Overlay => "overlay",
            Self::Cursor => "cursor",
            Self::Selection => "selection",
            Self::Ime => "ime",
            Self::Image => "image",
            Self::SurfaceSize => "surface_size",
            Self::Projection => "projection",
            Self::DisplayDpi => "display_dpi",
            Self::AtlasResource => "atlas_resource",
            Self::FallbackFont => "fallback_font",
            Self::Focus => "focus",
            Self::Viewport => "viewport",
            Self::UnknownFull => "unknown_full",
        }
    }

    const fn rebuild(self) -> CacheRebuild {
        match self {
            Self::Content
            | Self::Overlay
            | Self::Cursor
            | Self::Selection
            | Self::Ime
            | Self::Image
            | Self::Viewport => CacheRebuild::RowKeyed,
            Self::TerminalGrid | Self::SurfaceSize | Self::Projection | Self::Focus => {
                CacheRebuild::Quads
            }
            Self::Palette => CacheRebuild::ColoredLines,
            Self::AtlasResource => CacheRebuild::AtlasSprites,
            Self::FontMetrics | Self::DisplayDpi | Self::FallbackFont | Self::UnknownFull => {
                CacheRebuild::ShapingInputs
            }
        }
    }

    pub(super) fn for_shape_notification(self) -> Self {
        match self {
            Self::Palette | Self::FallbackFont => self,
            // An unspecified/future notification must not accidentally turn
            // a whole-shape invalidation into a row-keyed no-op.
            _ => Self::UnknownFull,
        }
    }
}

/// A cause bundle coalesces before one synchronous cache mutation. No clearing
/// is deferred across callbacks or frames. Private bits prevent an unknown
/// value from accidentally selecting the row-keyed fast path.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct RenderInvalidationSet(u32);

impl From<RenderInvalidationCause> for RenderInvalidationSet {
    fn from(cause: RenderInvalidationCause) -> Self {
        Self(1 << cause as u8)
    }
}

impl RenderInvalidationSet {
    fn with(self, cause: RenderInvalidationCause) -> Self {
        Self(self.0 | Self::from(cause).0)
    }

    fn causes(self) -> impl Iterator<Item = RenderInvalidationCause> {
        let known_bits = (1 << RenderInvalidationCause::ALL.len()) - 1;
        let bits = if self.0 == 0 || self.0 & !known_bits != 0 {
            self.0 | Self::from(RenderInvalidationCause::UnknownFull).0
        } else {
            self.0
        };
        RenderInvalidationCause::ALL
            .into_iter()
            .filter(move |cause| bits & Self::from(*cause).0 != 0)
    }

    fn rebuild(self) -> CacheRebuild {
        let known_bits = (1 << RenderInvalidationCause::ALL.len()) - 1;
        if self.0 == 0 || self.0 & !known_bits != 0 {
            return CacheRebuild::ShapingInputs;
        }
        self.causes()
            .map(RenderInvalidationCause::rebuild)
            .max()
            .unwrap_or(CacheRebuild::ShapingInputs)
    }
}

/// Nested rebuild sets make invalid combinations (for example retiring glyph
/// sprites while retaining quads that point into them) unrepresentable.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum CacheRebuild {
    RowKeyed,
    Quads,
    ColoredLines,
    AtlasSprites,
    ShapingInputs,
}

impl CacheRebuild {
    const fn label(self) -> &'static str {
        match self {
            Self::RowKeyed => "row_keyed",
            Self::Quads => "quads",
            Self::ColoredLines => "colored_lines",
            Self::AtlasSprites => "atlas_sprites",
            Self::ShapingInputs => "shaping_inputs",
        }
    }
}

/// The exact cache mutation used by TermWindow, separately callable without a
/// native window so tests exercise real LFU entries and generation fences.
struct RenderCaches<'a> {
    shapes: &'a RefCell<LfuCache<ShapeCacheKey, Rc<CachedShape>>>,
    lines: &'a RefCell<LfuCache<LineToEleShapeCacheKey, LineToElementShapeItem>>,
    quads: &'a RefCell<LfuCache<LineQuadCacheKey, LineQuadCacheValue>>,
}

impl RenderCaches<'_> {
    fn invalidate(
        &self,
        causes: RenderInvalidationSet,
        shape_generation: &mut usize,
        quad_generation: &mut usize,
    ) -> CacheRebuild {
        let mut rebuild = causes.rebuild();
        if rebuild == CacheRebuild::RowKeyed {
            return rebuild;
        }
        let advances_shape = rebuild >= CacheRebuild::AtlasSprites;
        let next = next_cache_generation(if advances_shape {
            *shape_generation
        } else {
            *quad_generation
        });
        if next.recycled_epoch {
            // Unknown prior keys cannot survive either recycled authority.
            rebuild = CacheRebuild::ShapingInputs;
        }
        // An atlas rebuild keeps the shape cache: its entries hold no sprite,
        // and their bindings die with the replaced glyph cache (ft-yccm0.4.3.4).
        if rebuild == CacheRebuild::ShapingInputs {
            self.shapes.borrow_mut().clear();
        }
        if rebuild >= CacheRebuild::ColoredLines {
            clear_generation_keyed_line_shape_cache(self.lines);
        }
        self.quads.borrow_mut().clear();
        if next.recycled_epoch {
            *shape_generation = 0;
            *quad_generation = 0;
        } else if advances_shape {
            *shape_generation = next.generation;
        } else {
            *quad_generation = next.generation;
        }
        rebuild
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CacheGenerationAdvance {
    generation: usize,
    recycled_epoch: bool,
}

/// Select the next live generation-keyed cache authority.
///
/// A saturating counter is not an invalidation authority: once it reaches
/// `usize::MAX`, a later input change would publish the same generation and
/// could hit stale entries.  Recycling to zero is safe only when the caller
/// observes `recycled_epoch` and first retires every cache that can contain an
/// older zero-generation key.
fn next_cache_generation(generation: usize) -> CacheGenerationAdvance {
    match generation.checked_add(1) {
        Some(generation) => CacheGenerationAdvance {
            generation,
            recycled_epoch: false,
        },
        None => CacheGenerationAdvance {
            generation: 0,
            recycled_epoch: true,
        },
    }
}

/// Drop line-shaping results keyed by a superseded shaping-input generation.
///
/// Unlike the lower-level HarfBuzz `shape_cache`, these entries include the
/// pixel-scale-dependent glyph resolution produced by `render_screen_line`.
/// A generation bump makes every prior entry unreachable, and leaving hot
/// unreachable entries in the LFU can crowd out newly shaped lines. Atlas-only
/// generation changes retain the HarfBuzz cache through their separate path,
/// but every font/config/scale input change must clear this derived cache.
fn clear_generation_keyed_line_shape_cache(
    cache: &RefCell<LfuCache<LineToEleShapeCacheKey, LineToElementShapeItem>>,
) {
    cache.borrow_mut().clear();
}

#[derive(Debug, Clone, Copy)]
pub struct RowsAndCols {
    pub rows: usize,
    pub cols: usize,
}

#[derive(Debug)]
pub enum ScaleChange {
    Absolute(f64),
    Relative(f64),
}

impl super::TermWindow {
    pub(super) fn record_render_invalidation(&self, cause: RenderInvalidationCause) {
        metrics::counter!("gui.render.invalidation", "cause" => cause.label()).increment(1);
        log::trace!(
            "render invalidation cause={} shape_generation={} quad_generation={}",
            cause.label(),
            self.shape_generation,
            self.quad_generation
        );
    }

    pub(super) fn invalidate_render_caches(&mut self, causes: impl Into<RenderInvalidationSet>) {
        let causes = causes.into();
        let rebuild = RenderCaches {
            shapes: &self.shape_cache,
            lines: &self.line_to_ele_shape_cache,
            quads: &self.line_quad_cache,
        }
        .invalidate(
            causes,
            &mut self.shape_generation,
            &mut self.quad_generation,
        );
        // The cleared shapes' bindings can never answer again (shape ids are
        // unique); dropping them only keeps them from crowding out live ones.
        if rebuild == CacheRebuild::ShapingInputs
            && let Some(render_state) = self.render_state.as_ref()
            && let Ok(mut glyph_cache) = render_state.glyph_cache.try_borrow_mut()
        {
            glyph_cache.clear_shape_bindings();
        }
        for cause in causes.causes() {
            self.record_render_invalidation(cause);
        }
        metrics::counter!("gui.render.cache_rebuild", "scope" => rebuild.label()).increment(1);
    }

    pub fn resize(
        &mut self,
        dimensions: Dimensions,
        window_state: WindowState,
        window: &Window,
        live_resizing: bool,
    ) {
        log::trace!(
            "resize event, live={} current cells: {:?}, current dims: {:?}, new dims: {:?} window_state:{:?}",
            live_resizing,
            self.current_cell_dimensions(),
            self.dimensions,
            dimensions,
            window_state,
        );
        // Gesture boundaries are independent of geometry changes. In
        // particular, Cocoa's final non-live event repeats the last live
        // dimensions, and minimizing can report zero dimensions. Consume the
        // boundary before either geometry-only early return.
        if live_resizing {
            self.begin_quad_resize_gesture();
        } else {
            self.end_quad_resize_gesture();
        }
        if dimensions.pixel_width == 0 || dimensions.pixel_height == 0 {
            if !live_resizing {
                self.flush_pending_live_resize_mux_tabs();
            }
            // on windows, this can happen when minimizing the window.
            // NOP!
            log::trace!("new dimensions are zero: NOP!");
            return;
        }
        if self.dimensions == dimensions && self.window_state == window_state {
            if !live_resizing {
                self.flush_pending_live_resize_mux_tabs();
            }
            // It didn't really change
            log::trace!("dimensions didn't change NOP!");
            return;
        }

        // A real non-zero resize is a legitimate recovery signal for a stale,
        // lost, timed-out, or occluded presentation surface. It may reopen
        // only those surface-related recovery states; renderer invariant
        // circuits remain closed until reinitialization.
        self.note_render_surface_recovery_signal();

        let last_state = self.window_state;
        self.window_state = window_state;
        if last_state != self.window_state {
            self.load_os_parameters();
            // Queue the maximize/fullscreen bits for this window's workspace
            // so a relaunch can restore them. The persistence coordinator only
            // takes a short in-memory lock here; bounded coalescing, validation,
            // and crash-consistent disk I/O run on its dedicated worker.
            if let Some(mux) = Mux::try_get() {
                if let Some(mux_window) = mux.get_window(self.mux_window_id) {
                    crate::window_state_persist::save_for_workspace(
                        mux_window.get_workspace(),
                        self.window_state,
                    );
                }
            }
        }

        if let Some(webgpu) = self.webgpu.as_mut() {
            webgpu.resize(dimensions);
        }

        // `apply_dimensions` is the single resize invalidation authority. It
        // advances the quad/damage generations and marks the pane bitmaps once
        // after the final dimensions have been selected. Keeping that work out
        // of this outer dispatcher avoids doing the same whole-window dirty
        // walk twice for every high-frequency live-resize event.
        //
        // For simple, user-interactive resizes where the dpi doesn't change,
        // skip our scaling recalculation.
        if live_resizing && self.dimensions.dpi == dimensions.dpi {
            self.apply_dimensions(&dimensions, None, window);
        } else {
            self.scaling_changed(dimensions, self.fonts.get_font_scale(), window);
        }
        // Generated gradients/colors depend on the current pixel geometry.
        // The coordinator coalesces resize storms to one newest pending job,
        // cancels obsolete work, and never performs decode/raster work here.
        self.schedule_background_reload();
        if let Some(modal) = self.get_modal() {
            modal.reconfigure(self);
        }
        self.emit_window_event("window-resized", None);
    }

    pub fn apply_pending_scale_changes(&mut self) {
        while self.resizes_pending == 0 {
            match self.pending_scale_changes.pop_front() {
                Some(ScaleChange::Relative(change)) => {
                    if let Some(window) = self.window.as_ref().map(|w| w.clone()) {
                        self.profile_native_scale_stage("font_command", |this| {
                            this.adjust_font_scale(this.fonts.get_font_scale() * change, &window);
                        });
                    }
                }
                Some(ScaleChange::Absolute(change)) => {
                    if let Some(window) = self.window.as_ref().map(|w| w.clone()) {
                        self.profile_native_scale_stage("font_command", |this| {
                            this.adjust_font_scale(change, &window);
                        });
                    }
                }
                None => break,
            }
        }
    }

    /// Attribute font-command work on the same Mach clock as native submission.
    /// Disabled by default; these brackets measure host work, not visible pixels.
    fn profile_native_scale_stage<T>(
        &mut self,
        stage: &'static str,
        work: impl FnOnce(&mut Self) -> T,
    ) -> T {
        if log::log_enabled!(
            target: "frankenterm_gui::native_present_stages",
            log::Level::Debug
        ) && let Some(webgpu) = self.webgpu.as_ref().cloned()
        {
            return webgpu.profile_native_stage(stage, || work(self));
        }
        work(self)
    }

    /// Returns whether the new metrics were installed. Optional glyph warmup
    /// follows dimension admission so it can overlap the native reflow worker.
    pub fn apply_scale_change(&mut self, dimensions: &Dimensions, font_scale: f64) -> bool {
        let config = &self.config;
        let font_size = config.font_size * font_scale;
        let theoretical_height = font_size * dimensions.dpi as f64 / 72.0;

        if theoretical_height < 2.0 {
            log::warn!(
                "refusing to go to an unreasonably small font scale {:?}
                       font_scale={} would yield font_height {}",
                dimensions,
                font_scale,
                theoretical_height
            );
            return false;
        }

        let (prior_font, prior_dpi) = self.profile_native_scale_stage("font_select", |this| {
            this.fonts.change_scaling(font_scale, dimensions.dpi)
        });
        let metrics =
            self.profile_native_scale_stage("font_metrics", |this| RenderMetrics::new(&this.fonts));
        let scale_applied = match metrics {
            Ok(metrics) => {
                self.render_metrics = metrics;
                // Invalidate the shape cache: shaped runs cache per-glyph
                // `x_advance` (kerning) + cluster metrics computed against the
                // PRIOR `render_metrics` cell size. Without bumping the
                // generation, the next paint reuses those stale advances and
                // draws old-scale kerning/leading into the new cells — the
                // "absurd kerning/leading on Cmd +/-" bug. Config changes
                // already bump this (mod.rs); scale changes must too. Bump only
                // in the Ok arm: on metric failure we roll back below, so the
                // old cache stays consistent with the old metrics.
                // A scale change alters per-glyph PIXEL advances, so the cached
                // shaping is genuinely stale — not merely its atlas sprites.
                // Clear the shape cache so the next paint re-SHAPES at the new
                // scale. This is also load-bearing for the shape-cache/atlas
                // decoupling (render/mod.rs `recreate_texture_atlas`): every
                // shaping-input change (font/config/scale) must clear, so the
                // only entries that survive a `shape_generation` bump are those
                // that saw an *atlas* rebuild — for which re-resolving sprites
                // (without re-shaping) is correct.
                let cause = if prior_dpi != dimensions.dpi {
                    RenderInvalidationCause::DisplayDpi
                } else {
                    RenderInvalidationCause::FontMetrics
                };
                self.invalidate_render_caches(cause);
                if let Some(render_state) = self.render_state.as_ref() {
                    let mut glyph_cache = render_state.glyph_cache.borrow_mut();
                    // ft-b4vw9: drop now-unreachable old-CellMetricKey glyphs/
                    // blocks before warming the new scale, so the CPU-side caches
                    // stay bounded across repeated scale changes. Evicted entries
                    // are keyed by a different CellMetricKey and can't be hit at
                    // the new scale, so rendering is unchanged.
                    let _evicted =
                        glyph_cache.evict_stale_cell_metrics((&self.render_metrics).into());
                }
                true
            }
            Err(err) => {
                log::error!(
                    "{:#} while attempting to scale font to {} with {:?}",
                    err,
                    font_scale,
                    dimensions
                );
                // Restore prior scaling factors
                self.fonts.change_scaling(prior_font, prior_dpi);
                false
            }
        };

        // ft-c9arc: drop the wholesale `recreate_texture_atlas(None)`
        // call (ghostty pattern). The atlas is now versioned —
        // GlyphKey carries CellMetricKey so old-scale glyphs become
        // unreachable from new-scale lookups, and the next allocate
        // bumps the atlas version. Glyphs at the new scale are
        // rasterized lazily on demand. The atlas's version cursor
        // lets the per-frame renderer detect drift; an
        // OutOfTextureSpace return from a future allocate routes
        // through `Atlas::grow` instead of a wholesale rebuild.
        //
        // The integration is observable: `window.atlas.rebuilds.total`
        // should stay flat across pure scale changes once
        // ft-mpc9b.7's RQ-S10 atlas-stability bench enforces it.
        self.invalidate_fancy_tab_bar();
        self.invalidate_modal();
        scale_applied
    }

    /// Run the same optional raster work after `apply_dimensions`, allowing
    /// admitted reflow to overlap it in this GUI turn before the next paint.
    /// Metrics, shaping generations and stale glyph eviction are already updated.
    /// Unwarmed glyphs continue through the identical lazy rasterization path.
    pub(super) fn warm_scale_change_glyphs(&mut self) {
        self.profile_native_scale_stage("font_warmup", |this| {
            if let Some(render_state) = this.render_state.as_ref() {
                let mut glyph_cache = render_state.glyph_cache.borrow_mut();
                let _warm = glyph_cache
                    .warm_up_default_glyphs(&this.render_metrics, SCALE_CHANGE_GLYPH_WARMUP_BUDGET);
            }
        });
    }

    /// A scrolled remote viewport's row is meaningful only in its current
    /// layout. Capture the content origin before tab.resize changes that layout;
    /// the paint path will publish the remapped row after the new layout arrives.
    fn capture_remote_viewports_before_resize(&mut self, mux: &Mux) {
        let candidates: Vec<_> = self
            .pane_state
            .borrow()
            .iter()
            .filter_map(|(&pane_id, state)| {
                if state.overlay.is_some() {
                    return None;
                }
                state.viewport.map(|row| (pane_id, row))
            })
            .collect();

        for (pane_id, row) in candidates {
            let Some((_, window_id, _)) = mux.resolve_pane_id(pane_id) else {
                continue;
            };
            if window_id != self.mux_window_id {
                continue;
            }
            let Some(pane) = mux.get_pane(pane_id) else {
                continue;
            };
            if pane
                .downcast_ref::<frankenterm_client::pane::ClientPane>()
                .is_none()
            {
                continue;
            }
            if let Some(mut state) = self.pane_state(pane_id) {
                if let Some(anchor) = state.remote_viewport.as_mut() {
                    anchor.begin_resize_wait();
                    continue;
                }
            }
            let dimensions = pane.get_dimensions();
            let Some(mut anchor) =
                super::render::pane::ViewportAnchor::new(&*pane, row, dimensions).or_else(|| {
                    self.pane_state(pane_id)
                        .and_then(|state| state.last_viewport_source)
                        .filter(|(_, _, observed)| {
                            mux::renderable::same_line_layout_geometry(observed, &dimensions)
                        })
                        .map(|source| {
                            super::render::pane::ViewportAnchor::from_source(source, row)
                                .bind_pane_identity(&*pane)
                        })
                })
            else {
                continue;
            };
            // Admit the owned anchor while the old layout still names `row`.
            if matches!(
                anchor.poll(&*pane),
                Err(mux::pane::PaneSelectionAnchorError::SourceChanged
                    | mux::pane::PaneSelectionAnchorError::Unsupported)
            ) {
                continue;
            }
            anchor.begin_resize_wait();
            if let Some(mut state) = self.pane_state(pane_id) {
                if state.viewport == Some(row)
                    && state.remote_viewport.is_none()
                    && state.overlay.is_none()
                {
                    state.remote_viewport = Some(anchor);
                }
            }
        }
    }

    fn apply_mux_tab_resize(&mut self, action: LiveResizeCommitAction) {
        let (size, active_only) = match action {
            LiveResizeCommitAction::None => return,
            LiveResizeCommitAction::ActiveTabOnly(size) => (size, true),
            LiveResizeCommitAction::AllTabs(size) => (size, false),
        };
        if let Some(mux) = Mux::try_get() {
            // Capture without the `mux.windows` read guard held: it takes
            // pane_authority, tabs and windows itself, the reverse of the
            // mux's write order.
            if mux.get_window(self.mux_window_id).is_some() {
                self.capture_remote_viewports_before_resize(&mux);
            }
            if let Some(window) = mux.get_window(self.mux_window_id) {
                if active_only {
                    if let Some(tab) = window.get_active() {
                        tab.resize(size);
                    }
                } else {
                    for index in resize_tab_indices(window.len(), window.get_active_idx()) {
                        if let Some(tab) = window.get_by_idx(index) {
                            tab.resize(size);
                        }
                    }
                }
            }
        }
        self.resize_overlays();
    }

    fn flush_pending_live_resize_mux_tabs(&mut self) {
        let action = self.live_resize_mux_throttle.finish_gesture();
        self.apply_mux_tab_resize(action);
    }

    fn flush_live_resize_trailing(&mut self, generation: u64) {
        if !self.quad_buffer_in_resize_gesture {
            return;
        }
        let action = self
            .live_resize_mux_throttle
            .on_trailing_flush(generation, std::time::Instant::now());
        self.apply_mux_tab_resize(action);
    }

    fn schedule_live_resize_trailing_flush(
        &self,
        window: &Window,
        generation: u64,
        delay: std::time::Duration,
    ) {
        let window = window.clone();
        match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Input,
            4 * 1024,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => {
                reservation
                    .spawn_local(async move {
                        promise::spawn::sleep(delay).await;
                        window.notify(super::TermWindowNotif::Apply(Box::new(move |tw| {
                            tw.flush_live_resize_trailing(generation);
                        })));
                    })
                    .detach();
            }
            rejected => {
                log::debug!("not scheduling live-resize trailing flush: {rejected:?}");
            }
        }
    }

    pub fn apply_dimensions(
        &mut self,
        dimensions: &Dimensions,
        mut scale_changed_cells: Option<RowsAndCols>,
        window: &Window,
    ) {
        log::trace!(
            "apply_dimensions {:?} scale_changed_cells {:?}. window_state {:?}",
            dimensions,
            scale_changed_cells,
            self.window_state
        );
        let saved_dims = self.dimensions;
        self.dimensions = *dimensions;
        self.invalidate_render_caches(
            RenderInvalidationSet::from(RenderInvalidationCause::SurfaceSize)
                .with(RenderInvalidationCause::Projection),
        );
        self.mark_all_panes_dirty_with_source(
            frankenterm_core::dirty_line_telemetry::DirtyEventSource::Resize,
        );

        if scale_changed_cells.is_some() && !self.window_state.can_resize() {
            log::warn!(
                "cannot resize window to match {:?} because window_state is {:?}",
                scale_changed_cells,
                self.window_state
            );
            scale_changed_cells.take();
        }

        // Technically speaking, we should compute the rows and cols
        // from the new dimensions and apply those to the tabs, and
        // then for the scaling changed case, try to re-apply the
        // original rows and cols, but if we do that we end up
        // double resizing the tabs, so we speculatively apply the
        // final size, which in that case should result in a NOP
        // change to the tab size.

        let config = &self.config;

        let tab_bar_height = if self.show_tab_bar {
            self.tab_bar_pixel_height().unwrap_or(0.)
        } else {
            0.
        };

        let border = self.get_os_border();

        let (size, dims, ri_calc) = if let Some(cell_dims) = scale_changed_cells {
            // Scaling preserves existing terminal dimensions, yielding a new
            // overall set of window dimensions
            let size = TerminalSize {
                rows: cell_dims.rows,
                cols: cell_dims.cols,
                pixel_height: cell_dims.rows * self.render_metrics.cell_size.height as usize,
                pixel_width: cell_dims.cols * self.render_metrics.cell_size.width as usize,
                dpi: dimensions.dpi as u32,
            };

            let rows = size.rows;
            let cols = size.cols;

            let h_context = DimensionContext {
                dpi: dimensions.dpi as f32,
                pixel_max: size.pixel_width as f32,
                pixel_cell: self.render_metrics.cell_size.width as f32,
            };
            let v_context = DimensionContext {
                dpi: dimensions.dpi as f32,
                pixel_max: size.pixel_height as f32,
                pixel_cell: self.render_metrics.cell_size.height as f32,
            };
            let padding_left = config.window_padding.left.evaluate_as_pixels(h_context) as usize;
            let padding_top = config.window_padding.top.evaluate_as_pixels(v_context) as usize;
            let padding_bottom =
                config.window_padding.bottom.evaluate_as_pixels(v_context) as usize;
            let padding_right = effective_right_padding(&config, h_context);

            let pixel_height = (rows * self.render_metrics.cell_size.height as usize)
                + (padding_top + padding_bottom)
                + (border.top + border.bottom).get() as usize
                + tab_bar_height as usize;

            let pixel_width = (cols * self.render_metrics.cell_size.width as usize)
                + (padding_left + padding_right)
                + (border.left + border.right).get() as usize;

            let dims = Dimensions {
                pixel_width: pixel_width as usize,
                pixel_height: pixel_height as usize,
                dpi: dimensions.dpi,
            };

            let ri_calc = ResizeIncrementCalculator {
                x: self.render_metrics.cell_size.width as u16,
                y: self.render_metrics.cell_size.height as u16,
                padding_left,
                padding_top,
                padding_right,
                padding_bottom,
                border,
                tab_bar_height: tab_bar_height as usize,
            };

            (size, dims, ri_calc)
        } else {
            // Resize of the window dimensions may result in changed terminal dimensions

            let h_context = DimensionContext {
                dpi: dimensions.dpi as f32,
                pixel_max: self.terminal_size.pixel_width as f32,
                pixel_cell: self.render_metrics.cell_size.width as f32,
            };
            let v_context = DimensionContext {
                dpi: dimensions.dpi as f32,
                pixel_max: self.terminal_size.pixel_height as f32,
                pixel_cell: self.render_metrics.cell_size.height as f32,
            };
            let padding_left = config.window_padding.left.evaluate_as_pixels(h_context) as usize;
            let padding_top = config.window_padding.top.evaluate_as_pixels(v_context) as usize;
            let padding_bottom =
                config.window_padding.bottom.evaluate_as_pixels(v_context) as usize;
            let padding_right = effective_right_padding(&config, h_context);

            let avail_width = dimensions.pixel_width.saturating_sub(
                (padding_left + padding_right) as usize
                    + (border.left + border.right).get() as usize,
            );
            let avail_height = dimensions
                .pixel_height
                .saturating_sub(
                    (padding_top + padding_bottom) as usize
                        + (border.top + border.bottom).get() as usize,
                )
                .saturating_sub(tab_bar_height as usize);

            let cell_h = (self.render_metrics.cell_size.height as usize).max(1);
            let cell_w = (self.render_metrics.cell_size.width as usize).max(1);
            let rows = avail_height / cell_h;
            let cols = avail_width / cell_w;

            let size = TerminalSize {
                rows,
                cols,
                // Take care to use the exact pixel dimensions of the cells, rather
                // than the available space, so that apps that are sensitive to
                // the pixels-per-cell have consistent values at a given font size.
                // https://github.com/wezterm/wezterm/issues/535
                pixel_height: rows * self.render_metrics.cell_size.height as usize,
                pixel_width: cols * self.render_metrics.cell_size.width as usize,
                dpi: dimensions.dpi as u32,
            };

            let ri_calc = ResizeIncrementCalculator {
                x: self.render_metrics.cell_size.width as u16,
                y: self.render_metrics.cell_size.height as u16,
                padding_left,
                padding_top,
                padding_right,
                padding_bottom,
                border,
                tab_bar_height: tab_bar_height as usize,
            };

            (size, *dimensions, ri_calc)
        };

        log::trace!("apply_dimensions computed size {:?}, dims {:?}", size, dims);

        // ft-t9l62: consecutive pixel resize events can map to the same terminal
        // geometry. This check avoids repeated window/tab locks, pane resize
        // callbacks, and overlay work when the GUI's target is unchanged.
        // Compare the complete TerminalSize, including pixels and DPI. The
        // window pixel dimensions were updated above, so rendering still uses
        // the new window bounds even when the terminal geometry is unchanged.
        let grid_size_changed = size != self.terminal_size;
        self.terminal_size = size;

        if grid_size_changed {
            self.render_recovery_state.note_interactive_layout_change();
            // The same transition already retired coordinate-dependent quads
            // above; record the additional cause without invalidating twice.
            self.record_render_invalidation(RenderInvalidationCause::TerminalGrid);
            let (action, trailing) = self.live_resize_mux_throttle.on_grid_size_change(
                size,
                self.quad_buffer_in_resize_gesture,
                std::time::Instant::now(),
            );
            self.apply_mux_tab_resize(action);
            if let Some((generation, delay)) = trailing {
                self.schedule_live_resize_trailing_flush(window, generation, delay);
            }
        } else if !self.quad_buffer_in_resize_gesture && self.live_resize_mux_throttle.has_pending()
        {
            self.flush_pending_live_resize_mux_tabs();
        }
        self.invalidate_fancy_tab_bar();
        self.sync_integrated_titlebar_height(window);
        self.update_title();

        window.set_resize_increments(if self.config.use_resize_increments {
            ri_calc.into()
        } else {
            ResizeIncrement::disabled()
        });

        // Queue up a speculative resize in order to preserve the number of rows+cols
        if let Some(cell_dims) = scale_changed_cells {
            // If we don't think the dimensions have changed, don't request
            // the window to change.  This seems to help on Wayland where
            // we won't know what size the compositor thinks we should have
            // when we're first opened, until after it sends us a configure event.
            // If we send this too early, it will trump that configure event
            // and we'll end up with weirdness where our window renders in the
            // middle of a larger region that the compositor thinks we live in.
            // Wayland is weird!
            if saved_dims != dims {
                log::trace!(
                    "scale changed so resize from {:?} to {:?} {:?} (event called with {:?})",
                    saved_dims,
                    dims,
                    cell_dims,
                    dimensions
                );
                // Stash this size pre-emptively. Without this, on Windows,
                // when the font scaling is changed we can end up not seeing
                // these dimensions and the scaling_changed logic ends up
                // comparing two dimensions that have the same DPI and recomputing
                // an adjusted terminal size.
                // eg: rather than a simple old-dpi -> new dpi transition, we'd
                // see old-dpi -> new dpi, call set_inner_size, then see a
                // new-dpi -> new-dpi adjustment with a slightly different
                // pixel geometry which is considered to be a user-driven resize.
                // Stashing the dimensions here avoids that misconception.
                self.dimensions = dims;
                self.set_inner_size(window, dims.pixel_width, dims.pixel_height);
            }
        }
    }

    pub fn current_cell_dimensions(&self) -> RowsAndCols {
        RowsAndCols {
            rows: self.terminal_size.rows as usize,
            cols: self.terminal_size.cols as usize,
        }
    }

    #[allow(clippy::float_cmp)]
    pub fn scaling_changed(&mut self, dimensions: Dimensions, font_scale: f64, window: &Window) {
        fn dpi_adjusted(n: usize, dpi: usize) -> f32 {
            n as f32 / dpi as f32
        }

        /// On Windows, scaling changes may adjust the pixel geometry by a few pixels,
        /// so this function checks if we're in a close-enough ballpark.
        fn close_enough(a: f32, b: f32) -> bool {
            let diff = (a - b).abs();
            diff < 10.
        }

        // Distinguish between eg: dpi being detected as double the initial dpi (where
        // the pixel dimensions don't change), and the dpi change being detected, but
        // where the window manager also decides to tile/resize the window.
        // In the latter case, we don't want to preserve the terminal rows/cols.
        let simple_dpi_change = dimensions.dpi != self.dimensions.dpi
            && ((close_enough(
                dpi_adjusted(dimensions.pixel_height, dimensions.dpi),
                dpi_adjusted(self.dimensions.pixel_height, self.dimensions.dpi),
            ) && close_enough(
                dpi_adjusted(dimensions.pixel_width, dimensions.dpi),
                dpi_adjusted(self.dimensions.pixel_width, self.dimensions.dpi),
            )) || (close_enough(
                dimensions.pixel_width as f32,
                self.dimensions.pixel_width as f32,
            ) && close_enough(
                dimensions.pixel_height as f32,
                self.dimensions.pixel_height as f32,
            )));

        if simple_dpi_change && cfg!(target_os = "macos") {
            // Spooky action at a distance: on macOS, NSWindow::isZoomed can falsely
            // return YES in situations such as the current screen changing.
            // That causes window_state to believe that we are MAXIMIZED.
            // We cannot easily detect that in the window layer, but at this
            // layer, if we realize that the dpi was the only thing that changed
            // then remove the MAXIMIZED state so that the can_resize check
            // in adjust_font_scale will not block us from adapting to the new
            // DPI. This is gross and it would be better handled at the macOS
            // layer.
            // <https://github.com/wezterm/wezterm/issues/3503>
            self.window_state -= WindowState::MAXIMIZED;
        }

        let dpi_changed = dimensions.dpi != self.dimensions.dpi;
        let font_scale_changed = font_scale != self.fonts.get_font_scale();
        let scale_changed = dpi_changed || font_scale_changed;

        log::trace!(
            "dpi_changed={}, font_scale_changed={} scale_changed={} simple_dpi_change={}",
            dpi_changed,
            font_scale_changed,
            scale_changed,
            simple_dpi_change
        );

        let cell_dims = self.current_cell_dimensions();

        let scale_applied = scale_changed && self.apply_scale_change(&dimensions, font_scale);

        let scale_changed_cells = if font_scale_changed || simple_dpi_change {
            Some(cell_dims)
        } else {
            None
        };

        log::trace!(
            "scaling_changed, follow with applying dimensions. scale_changed_cells={:?}",
            scale_changed_cells
        );
        self.profile_native_scale_stage("scale_dimensions", |this| {
            this.apply_dimensions(&dimensions, scale_changed_cells, window);
        });
        if scale_applied {
            self.warm_scale_change_glyphs();
        }
    }

    /// Used for applying font size changes only; this takes into account
    /// the `adjust_window_size_when_changing_font_size` configuration and
    /// revises the scaling/resize change accordingly
    pub fn adjust_font_scale(&mut self, font_scale: f64, window: &Window) {
        if self.window_state.can_resize() && self.config.adjust_window_size_when_changing_font_size
        {
            self.scaling_changed(self.dimensions, font_scale, window);
        } else {
            let dimensions = self.dimensions;
            // Compute new font metrics
            let scale_applied = self.apply_scale_change(&dimensions, font_scale);
            // Font zoom keeps the native window fixed by default. Passing no
            // preserved grid recalculates rows/cols and schedules pane reflow.
            self.profile_native_scale_stage("scale_dimensions", |this| {
                this.apply_dimensions(&dimensions, None, window);
            });
            if scale_applied {
                self.warm_scale_change_glyphs();
            }
        }
        self.schedule_background_reload();
    }

    pub fn decrease_font_size(&mut self) {
        self.pending_scale_changes
            .push_back(ScaleChange::Relative(1.0 / 1.1));
        self.apply_pending_scale_changes();
    }

    pub fn increase_font_size(&mut self) {
        self.pending_scale_changes
            .push_back(ScaleChange::Relative(1.1));
        self.apply_pending_scale_changes();
    }

    pub fn reset_font_size(&mut self) {
        self.pending_scale_changes
            .push_back(ScaleChange::Absolute(1.0));
        self.apply_pending_scale_changes();
    }

    pub fn set_window_size(&mut self, size: TerminalSize, window: &Window) -> anyhow::Result<()> {
        let config = &self.config;
        let fontconfig = Rc::new(FontConfiguration::new(
            Some(config.clone()),
            self.dimensions.dpi,
        )?);
        let render_metrics = RenderMetrics::new(&fontconfig)?;

        let terminal_size = TerminalSize {
            rows: size.rows,
            cols: size.cols,
            pixel_width: (render_metrics.cell_size.width as usize * size.cols),
            pixel_height: (render_metrics.cell_size.height as usize * size.rows),
            dpi: size.dpi,
        };

        let show_tab_bar = config.enable_tab_bar && !config.hide_tab_bar_if_only_one_tab;
        let tab_bar_height = if show_tab_bar {
            self.tab_bar_pixel_height()? as usize
        } else {
            0
        };

        let h_context = DimensionContext {
            dpi: self.dimensions.dpi as f32,
            pixel_max: self.dimensions.pixel_width as f32,
            pixel_cell: render_metrics.cell_size.width as f32,
        };
        let v_context = DimensionContext {
            dpi: self.dimensions.dpi as f32,
            pixel_max: self.dimensions.pixel_height as f32,
            pixel_cell: render_metrics.cell_size.height as f32,
        };
        let padding_left = config.window_padding.left.evaluate_as_pixels(h_context) as usize;
        let padding_top = config.window_padding.top.evaluate_as_pixels(v_context) as usize;
        let padding_bottom = config.window_padding.bottom.evaluate_as_pixels(v_context) as usize;

        let dimensions = Dimensions {
            pixel_width: ((terminal_size.cols as usize * render_metrics.cell_size.width as usize)
                + padding_left
                + effective_right_padding(&config, h_context)),
            pixel_height: ((terminal_size.rows as usize * render_metrics.cell_size.height as usize)
                + padding_top
                + padding_bottom) as usize
                + tab_bar_height,
            dpi: self.dimensions.dpi,
        };

        let scale_applied = self.apply_scale_change(&dimensions, 1.0);
        self.apply_dimensions(
            &dimensions,
            Some(RowsAndCols {
                rows: size.rows as usize,
                cols: size.cols as usize,
            }),
            window,
        );
        if scale_applied {
            self.warm_scale_change_glyphs();
        }
        Ok(())
    }

    pub fn reset_font_and_window_size(&mut self, window: &Window) -> anyhow::Result<()> {
        let size = self.config.initial_size(
            self.dimensions.dpi as u32,
            Some(crate::cell_pixel_dims(
                &self.config,
                self.dimensions.dpi as f64,
            )?),
        );
        self.set_window_size(size, window)
    }

    pub fn effective_right_padding(&self, config: &ConfigHandle) -> usize {
        effective_right_padding(
            config,
            DimensionContext {
                pixel_cell: self.render_metrics.cell_size.width as f32,
                dpi: self.dimensions.dpi as f32,
                pixel_max: self.dimensions.pixel_width as f32,
            },
        )
    }
}

/// Computes the effective padding for the RHS.
/// This is needed because the default is 0, but if the user has
/// enabled the scroll bar then they will expect it to have a reasonable
/// size unless they've specified differently.
pub fn effective_right_padding(config: &ConfigHandle, context: DimensionContext) -> usize {
    if config.enable_scroll_bar && config.window_padding.right.is_zero() {
        context.pixel_cell as usize
    } else {
        config.window_padding.right.evaluate_as_pixels(context) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CacheRebuild, RenderCaches, RenderInvalidationCause as Cause, RenderInvalidationSet,
        clear_generation_keyed_line_shape_cache, next_cache_generation, resize_tab_indices,
    };
    use crate::glyphcache::GlyphCache;
    use crate::quad::HeapQuadAllocator;
    use crate::renderstate::{LedgeredTexture, replace_glyph_cache_atlas};
    use crate::shapecache::{BorrowedShapeCacheKey, CachedShape, ShapeCacheKey, ShapedInfo};
    use crate::termwindow::render::{
        LineQuadCacheKey, LineQuadCacheValue, LineToEleShapeCacheKey, LineToElementShape,
        LineToElementShapeItem, resolve_fg_color_attr,
    };
    use crate::utilsprites::{RenderMetrics, UtilSprites};
    use config::{ConfigHandle, TextStyle};
    use frankenterm_alloc::resource_ledger::{GpuResourceLedger, GpuTexturePurpose, texture_bytes};
    use frankenterm_font::{FontConfiguration, GlyphInfo, LoadedFont};
    use lfucache::LfuCache;
    use ordered_float::NotNan;
    use std::cell::RefCell;
    use std::rc::Rc;
    use wezterm_term::color::ColorPalette;
    use wezterm_term::{CellAttributes, Line};
    use window::bitmaps::{BitmapImage, Image, ImageTexture, Texture2d, TextureRect};

    #[test]
    fn active_tab_resize_precedes_hidden_tabs_without_changing_ui_order() {
        let ui_order = ["hidden-a", "hidden-b", "visible", "hidden-c"];
        let dispatched: Vec<_> = resize_tab_indices(ui_order.len(), 2)
            .map(|index| ui_order[index])
            .collect();
        assert_eq!(dispatched, ["visible", "hidden-a", "hidden-b", "hidden-c"]);
        assert_eq!(ui_order, ["hidden-a", "hidden-b", "visible", "hidden-c"]);
    }

    #[test]
    fn active_tab_resize_visits_every_tab_once_for_all_active_positions() {
        for count in 0..16 {
            for active in 0..=count {
                let dispatched: Vec<_> = resize_tab_indices(count, active).collect();
                let mut visited = dispatched.clone();
                visited.sort_unstable();
                assert_eq!(visited, (0..count).collect::<Vec<_>>());
                if active < count {
                    assert_eq!(dispatched[0], active);
                    assert!(dispatched[1..].windows(2).all(|pair| pair[0] < pair[1]));
                } else {
                    assert_eq!(dispatched, (0..count).collect::<Vec<_>>());
                }
            }
        }
    }

    struct CacheFixture {
        shapes: RefCell<LfuCache<ShapeCacheKey, Rc<CachedShape>>>,
        lines: RefCell<LfuCache<LineToEleShapeCacheKey, LineToElementShapeItem>>,
        quads: RefCell<LfuCache<LineQuadCacheKey, LineQuadCacheValue>>,
        shape_generation: usize,
        quad_generation: usize,
    }

    impl CacheFixture {
        fn new(shape_generation: usize, quad_generation: usize) -> Self {
            let config = ConfigHandle::default_config();
            Self {
                shapes: RefCell::new(LfuCache::new(
                    "test.shapes.hit",
                    "test.shapes.miss",
                    |config| config.shape_cache_size,
                    &config,
                )),
                lines: RefCell::new(LfuCache::new(
                    "test.lines.hit",
                    "test.lines.miss",
                    |config| config.line_to_ele_shape_cache_size,
                    &config,
                )),
                quads: RefCell::new(LfuCache::new(
                    "test.quads.hit",
                    "test.quads.miss",
                    |config| config.line_quad_cache_size,
                    &config,
                )),
                shape_generation,
                quad_generation,
            }
        }

        fn invalidate(&mut self, causes: impl Into<RenderInvalidationSet>) -> CacheRebuild {
            RenderCaches {
                shapes: &self.shapes,
                lines: &self.lines,
                quads: &self.quads,
            }
            .invalidate(
                causes.into(),
                &mut self.shape_generation,
                &mut self.quad_generation,
            )
        }

        fn seed(&self) {
            self.shapes
                .borrow_mut()
                .put(shape_key(), Rc::new(CachedShape::new(Vec::new())));
            self.lines.borrow_mut().put(
                line_shape_key(self.shape_generation, 0),
                empty_line_shape_item(),
            );
            self.quads.borrow_mut().put(
                quad_key(self.shape_generation, self.quad_generation),
                LineQuadCacheValue {
                    expires: None,
                    layers: HeapQuadAllocator::default(),
                    current_highlight: None,
                    invalidate_on_hover_change: false,
                    hyperlinks: Vec::new(),
                },
            );
        }

        fn survivors(&self) -> (bool, bool, bool) {
            (
                !self.shapes.borrow().is_empty(),
                !self.lines.borrow().is_empty(),
                !self.quads.borrow().is_empty(),
            )
        }
    }

    fn shape_key() -> ShapeCacheKey {
        let clusters = Line::from_text("AVfi", &CellAttributes::default(), 0, None).cluster(None);
        BorrowedShapeCacheKey::new(&TextStyle::default(), 0, &clusters[0], None).to_owned()
    }

    fn quad_key(shape_generation: usize, quad_generation: usize) -> LineQuadCacheKey {
        LineQuadCacheKey {
            config_generation: 0,
            shape_generation,
            quad_generation,
            composing: None,
            selection: 0..0,
            shape_hash: [0; 16],
            top_pixel_y: NotNan::new(0.0).unwrap(),
            left_pixel_x: NotNan::new(0.0).unwrap(),
            pixel_width: NotNan::new(640.0).unwrap(),
            phys_line_idx: 0,
            pane_id: 1,
            pane_is_active: true,
            cursor: None,
            reverse_video: false,
            password_input: false,
        }
    }

    #[test]
    fn line_quad_cache_separates_pixel_origin_and_clipping_width() {
        let fixture = CacheFixture::new(41, 29);
        fixture.seed();
        let original = quad_key(41, 29);
        assert!(fixture.quads.borrow_mut().get(&original).is_some());
        let mut shifted = original.clone();
        shifted.left_pixel_x = NotNan::new(100.0).unwrap();
        assert!(fixture.quads.borrow_mut().get(&shifted).is_none());
        let mut narrower = original.clone();
        narrower.pixel_width = NotNan::new(320.0).unwrap();
        assert!(fixture.quads.borrow_mut().get(&narrower).is_none());
        assert!(fixture.quads.borrow_mut().get(&original).is_some());
    }

    #[test]
    fn invalidation_bundles_preserve_exact_production_cache_survival_sets() {
        // Independent expected survival table: HarfBuzz/sprites, colored line
        // elements, coordinate-dependent quads. No simulated renderer is used.
        let cases = [
            (Cause::Content, (true, true, true)),
            (Cause::TerminalGrid, (true, true, false)),
            (Cause::FontMetrics, (false, false, false)),
            (Cause::Palette, (true, false, false)),
            (Cause::Overlay, (true, true, true)),
            (Cause::Cursor, (true, true, true)),
            (Cause::Selection, (true, true, true)),
            (Cause::Ime, (true, true, true)),
            (Cause::Image, (true, true, true)),
            (Cause::SurfaceSize, (true, true, false)),
            (Cause::Projection, (true, true, false)),
            (Cause::DisplayDpi, (false, false, false)),
            (Cause::AtlasResource, (true, false, false)),
            (Cause::FallbackFont, (false, false, false)),
            (Cause::Focus, (true, true, false)),
            (Cause::Viewport, (true, true, true)),
            (Cause::UnknownFull, (false, false, false)),
        ];
        assert_eq!(cases.len(), Cause::ALL.len());
        for (first, left) in cases {
            for (second, right) in cases {
                let causes = RenderInvalidationSet::from(first).with(second).with(first);
                assert_eq!(causes, RenderInvalidationSet::from(second).with(first));
                let mut fixture = CacheFixture::new(41, 29);
                fixture.seed();
                fixture.invalidate(causes);
                assert_eq!(
                    fixture.survivors(),
                    (left.0 && right.0, left.1 && right.1, left.2 && right.2),
                    "coalesced {first:?} + {second:?}"
                );
                // A bundle advances each authority at most once.
                assert!(fixture.shape_generation == 41 || fixture.shape_generation == 42);
                assert!(fixture.quad_generation == 29 || fixture.quad_generation == 30);
                let mut sequential = CacheFixture::new(41, 29);
                sequential.seed();
                sequential.invalidate(first);
                sequential.invalidate(second);
                assert_eq!(fixture.survivors(), sequential.survivors());
            }
        }
    }

    #[test]
    fn unknown_and_recycled_authority_retire_all_stale_zero_generation_entries() {
        for cause in Cause::ALL {
            let expected = match cause {
                Cause::Palette | Cause::FallbackFont => cause,
                _ => Cause::UnknownFull,
            };
            assert_eq!(cause.for_shape_notification(), expected);
        }
        for causes in [
            RenderInvalidationSet(0),
            RenderInvalidationSet(1 << 31),
            RenderInvalidationSet::from(Cause::Palette).with(Cause::UnknownFull),
        ] {
            let mut fixture = CacheFixture::new(0, 0);
            fixture.seed();
            assert_eq!(fixture.invalidate(causes), CacheRebuild::ShapingInputs);
            assert_eq!(fixture.survivors(), (false, false, false));
        }
        for (shape_generation, quad_generation, cause) in [
            (usize::MAX, 9, Cause::AtlasResource),
            (7, usize::MAX, Cause::Palette),
            (7, usize::MAX, Cause::SurfaceSize),
        ] {
            let mut fixture = CacheFixture::new(0, 0);
            fixture.seed();
            // Plant live entries from the old zero epoch before recycling.
            fixture.shape_generation = shape_generation;
            fixture.quad_generation = quad_generation;
            assert_eq!(fixture.invalidate(cause), CacheRebuild::ShapingInputs);
            assert_eq!((fixture.shape_generation, fixture.quad_generation), (0, 0));
            assert!(fixture.shapes.borrow_mut().get(&shape_key()).is_none());
            assert!(
                fixture
                    .lines
                    .borrow_mut()
                    .get(&line_shape_key(0, 0))
                    .is_none()
            );
            assert!(fixture.quads.borrow_mut().get(&quad_key(0, 0)).is_none());
        }
    }

    /// A shape-cache entry for "AVfi" and the sprites resolved for it.
    fn rasterized_shape(
        fonts: &Rc<FontConfiguration>,
        metrics: &RenderMetrics,
    ) -> (Rc<CachedShape>, Rc<Vec<ShapedInfo>>) {
        let style = TextStyle::default();
        let font = fonts.resolve_font(&style).unwrap();
        let infos = font
            .blocking_shape(
                "AVfi",
                None,
                wezterm_bidi::Direction::LeftToRight,
                None,
                None,
            )
            .unwrap();
        assert!(!infos.is_empty());
        assert!(
            infos
                .iter()
                .all(|info| info.glyph_pos != 0 && !info.is_space)
        );
        let mut glyph_cache = GlyphCache::new_in_memory(fonts, 512).unwrap();
        let glyphs: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(index, info)| {
                glyph_cache
                    .cached_glyph(
                        info,
                        &style,
                        infos.get(index + 1).is_some_and(|next| next.is_space),
                        &font,
                        metrics,
                        info.num_cells,
                    )
                    .unwrap()
            })
            .collect();
        let glyphs = Rc::new(ShapedInfo::process(&infos, &glyphs));
        (Rc::new(CachedShape::new(infos)), glyphs)
    }

    fn colored_line(
        glyphs: &Rc<Vec<ShapedInfo>>,
        palette: &ColorPalette,
    ) -> LineToElementShapeItem {
        let glyphs = Rc::clone(glyphs);
        let attrs = CellAttributes::default();
        let config = ConfigHandle::default_config();
        let style = TextStyle::default();
        let fg = resolve_fg_color_attr(&attrs, attrs.foreground(), palette, &config, &style);
        let cluster = Line::from_text("AVfi", &attrs, 0, None)
            .cluster(None)
            .remove(0);
        LineToElementShapeItem {
            expires: None,
            shaped: Rc::new(vec![LineToElementShape {
                underline_tex_rect: TextureRect::zero(),
                fg_color: fg,
                bg_color: palette.resolve_bg(cluster.attrs.background()).to_linear(),
                underline_color: fg,
                x_pos: 0.0,
                pixel_width: glyphs
                    .iter()
                    .map(|glyph| glyph.glyph.x_advance.get() as f32)
                    .sum(),
                glyph_info: glyphs.into(),
                cluster,
            }]),
            current_highlight: None,
            invalidate_on_hover_change: false,
        }
    }

    // Exact CPU subroutine witness: production resolved colors, shaped glyph
    // metrics and sprite-local raster bytes. This is not a GPU/present oracle.
    fn line_witness(line: &LineToElementShapeItem) -> (Vec<u64>, Vec<Vec<u8>>) {
        let mut metrics = Vec::new();
        let mut pixels = Vec::new();
        for element in line.shaped.iter() {
            for color in [element.fg_color, element.bg_color, element.underline_color] {
                let (r, g, b, a) = color.tuple();
                metrics.extend([r, g, b, a].map(|value| u64::from(value.to_bits())));
            }
            for info in element.glyph_info.iter() {
                assert_ne!(info.pos.glyph_idx, 0);
                metrics.extend([
                    u64::from(info.pos.glyph_idx),
                    u64::from(info.pos.num_cells),
                    info.glyph.x_advance.get().to_bits(),
                    info.glyph.x_offset.get().to_bits(),
                    info.glyph.y_offset.get().to_bits(),
                    info.glyph.bearing_x.get().to_bits(),
                    info.glyph.bearing_y.get().to_bits(),
                    info.glyph.scale.to_bits(),
                ]);
                let sprite = info
                    .glyph
                    .texture
                    .as_ref()
                    .expect("non-space fixture glyph bitmap");
                let mut image = Image::new(
                    sprite.coords.size.width as usize,
                    sprite.coords.size.height as usize,
                );
                sprite.texture.read(sprite.coords, &mut image).unwrap();
                let bitmap = image.pixel_data_slice().to_vec();
                assert!(bitmap.chunks_exact(4).any(|pixel| pixel[3] != 0));
                pixels.push(bitmap);
            }
        }
        (metrics, pixels)
    }

    #[test]
    fn palette_retains_real_glyphs_rebuilds_colors_and_rejects_stale_line_plant() {
        config::use_test_configuration();
        let fonts = Rc::new(FontConfiguration::new(None, 96).unwrap());
        assert_eq!(
            fonts.config().font_locator,
            config::FontLocatorSelection::ConfigDirsOnly
        );
        let metrics = RenderMetrics::new(&fonts).unwrap();
        let (shape, sprites) = rasterized_shape(&fonts, &metrics);
        let (_, reference) = rasterized_shape(&fonts, &metrics);
        let old_palette = ColorPalette::default();
        let mut new_palette = old_palette.clone();
        new_palette.foreground = (0x12, 0xe4, 0x76).into();
        new_palette.background = (0x31, 0x14, 0x88).into();
        let expected = line_witness(&colored_line(&reference, &new_palette));
        let old = line_witness(&colored_line(&sprites, &old_palette));
        assert_ne!(
            old.0, expected.0,
            "negative control must actually change colors"
        );
        assert_eq!(old.1, expected.1, "palette-independent raster bytes");

        let mut fixture = CacheFixture::new(41, 29);
        fixture.seed();
        fixture
            .shapes
            .borrow_mut()
            .put(shape_key(), Rc::clone(&shape));
        fixture
            .lines
            .borrow_mut()
            .put(line_shape_key(41, 0), colored_line(&sprites, &old_palette));
        assert_eq!(
            fixture.invalidate(Cause::Palette),
            CacheRebuild::ColoredLines
        );
        assert_eq!(
            (fixture.shape_generation, fixture.quad_generation),
            (41, 30)
        );
        assert_eq!(fixture.survivors(), (true, false, false));
        let cached = Rc::clone(fixture.shapes.borrow_mut().get(&shape_key()).unwrap());
        assert!(Rc::ptr_eq(&cached, &shape), "no HarfBuzz cache rebuild");
        // The sprite binding lives in the glyph cache, which a palette change
        // never touches, so the same sprites recolor.
        let rebuilt = colored_line(&sprites, &new_palette);
        assert_eq!(line_witness(&rebuilt), expected);
        fixture
            .lines
            .borrow_mut()
            .put(line_shape_key(41, 0), rebuilt);
        assert_eq!(
            line_witness(
                fixture
                    .lines
                    .borrow_mut()
                    .get(&line_shape_key(41, 0))
                    .unwrap()
            ),
            expected
        );

        // Reintroducing a formerly valid color-bearing entry under the current
        // key must fail the unchanged positive oracle, even though its glyphs
        // are exactly the same. This catches an omitted colored-line clear.
        fixture
            .lines
            .borrow_mut()
            .put(line_shape_key(41, 0), colored_line(&sprites, &old_palette));
        assert_ne!(
            line_witness(
                fixture
                    .lines
                    .borrow_mut()
                    .get(&line_shape_key(41, 0))
                    .unwrap()
            ),
            expected
        );

        assert_eq!(
            fixture.invalidate(Cause::FallbackFont),
            CacheRebuild::ShapingInputs
        );
        assert_eq!(fixture.survivors(), (false, false, false));
        assert_eq!(fixture.shape_generation, 42);
        let (reshaped, reshaped_sprites) = rasterized_shape(&fonts, &metrics);
        assert_ne!(
            reshaped.id(),
            shape.id(),
            "a re-shape never reuses a binding"
        );
        assert_eq!(
            line_witness(&colored_line(&reshaped_sprites, &new_palette)),
            expected
        );
    }

    const LEDGER_ATLAS_SIDE: usize = 256;

    fn private_ledger() -> &'static GpuResourceLedger {
        Box::leak(Box::new(GpuResourceLedger::new()))
    }

    /// An in-memory atlas surface registered through the production
    /// `LedgeredTexture`, exactly as `allocate_texture_atlas` registers GPU ones.
    fn ledgered_atlas_surface(ledger: &'static GpuResourceLedger) -> Rc<dyn Texture2d> {
        Rc::new(LedgeredTexture::new(
            ImageTexture::new(LEDGER_ATLAS_SIDE, LEDGER_ATLAS_SIDE),
            GpuTexturePurpose::Atlas,
            ledger,
        ))
    }

    /// Resolve sprites for `infos` against the CURRENT glyph cache, as
    /// `TermWindow::glyph_infos_to_glyphs` does.
    fn resolve_sprites(
        glyph_cache: &RefCell<GlyphCache>,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        infos: &[GlyphInfo],
    ) -> Rc<Vec<ShapedInfo>> {
        let style = TextStyle::default();
        let mut glyph_cache = glyph_cache.borrow_mut();
        let glyphs: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(index, info)| {
                glyph_cache
                    .cached_glyph(
                        info,
                        &style,
                        infos.get(index + 1).is_some_and(|next| next.is_space),
                        font,
                        metrics,
                        info.num_cells,
                    )
                    .unwrap()
            })
            .collect();
        Rc::new(ShapedInfo::process(infos, &glyphs))
    }

    /// Look `text` up in the shape cache the way `cached_cluster_shape` does:
    /// shape on a miss, then take the sprites the current glyph cache has
    /// bound to the entry, resolving them from its HarfBuzz output if none.
    fn shape_through_cache(
        fixture: &CacheFixture,
        glyph_cache: &RefCell<GlyphCache>,
        font: &Rc<LoadedFont>,
        metrics: &RenderMetrics,
        text: &str,
    ) -> (Rc<CachedShape>, Rc<Vec<ShapedInfo>>) {
        let clusters = Line::from_text(text, &CellAttributes::default(), 0, None).cluster(None);
        let joined =
            termwiz::cellcluster::CellCluster::concat(&clusters.iter().collect::<Vec<_>>())
                .unwrap();
        let key =
            BorrowedShapeCacheKey::new(&TextStyle::default(), font.id(), &joined, None).to_owned();
        let cached = fixture.shapes.borrow_mut().get(&key).cloned();
        let shape = cached.unwrap_or_else(|| {
            let infos = font
                .blocking_shape(text, None, wezterm_bidi::Direction::LeftToRight, None, None)
                .unwrap();
            let shape = Rc::new(CachedShape::new(infos));
            fixture.shapes.borrow_mut().put(key, Rc::clone(&shape));
            shape
        });
        let bound = glyph_cache.borrow_mut().shape_binding(shape.id());
        let sprites = bound.unwrap_or_else(|| {
            let sprites = resolve_sprites(glyph_cache, font, metrics, shape.infos());
            glyph_cache
                .borrow_mut()
                .bind_shape(shape.id(), Rc::clone(&sprites));
            sprites
        });
        assert!(
            sprites.iter().any(|info| info.glyph.texture.is_some()),
            "{text:?} must rasterize into the current atlas"
        );
        (shape, sprites)
    }

    /// ft-yccm0.2.5 acceptance: 1,000 atlas rebuilds with a populated shape
    /// cache keep live atlas-texture bytes within 2x the (fixed) atlas size,
    /// read off live ledger counters rather than inferred from the code.
    ///
    /// Every generation shapes a hot key that is reused each time, plus a cold
    /// key that is never looked up again. The cold keys are the 0.15.2 leak: an
    /// entry that is not reused was never refreshed, so its glyph `Rc`s pinned
    /// that generation's atlas texture until LFU eviction, and with 1,000
    /// rebuilds the default-sized cache never fills up to evict anything. Since
    /// ft-yccm0.4.3.4 the entries hold no sprites; their bindings live in the
    /// glyph cache that each rebuild replaces. The line cache also holds the hot
    /// shape's sprites, as `render_screen_line` does. The rebuild is the
    /// production pair: the `AtlasResource` invalidation followed by
    /// `replace_glyph_cache_atlas`.
    #[test]
    fn thousand_atlas_rebuilds_keep_live_atlas_bytes_within_twice_the_atlas_size() {
        const REBUILDS: u64 = 1_000;
        config::use_test_configuration();
        let fonts = Rc::new(FontConfiguration::new(None, 96).unwrap());
        let metrics = RenderMetrics::new(&fonts).unwrap();
        let font = fonts.resolve_font(&TextStyle::default()).unwrap();
        let palette = ColorPalette::default();
        let ledger = private_ledger();
        let atlas_bytes = texture_bytes(LEDGER_ATLAS_SIDE as u64, LEDGER_ATLAS_SIDE as u64, 4);
        let bound = 2 * atlas_bytes;

        let glyph_cache = RefCell::new(
            GlyphCache::with_atlas_surface(&fonts, ledgered_atlas_surface(ledger)).unwrap(),
        );
        // Held across each rebuild like `RenderState::util_sprites`: the old
        // utility sprites keep the old atlas alive until they are replaced.
        let mut util_sprites = UtilSprites::new(&mut glyph_cache.borrow_mut(), &metrics).unwrap();
        assert_eq!(util_sprites.white_space.texture.width(), LEDGER_ATLAS_SIDE);
        let mut fixture = CacheFixture::new(0, 0);
        assert!(
            ConfigHandle::default_config().shape_cache_size as u64 > REBUILDS + 1,
            "the shape cache must not evict during the run, or eviction could mask a leak"
        );

        for rebuild in 0..REBUILDS {
            let generation = fixture.shape_generation;
            let (_, hot) = shape_through_cache(&fixture, &glyph_cache, &font, &metrics, "AVfi");
            shape_through_cache(
                &fixture,
                &glyph_cache,
                &font,
                &metrics,
                &format!("cold {rebuild}"),
            );
            fixture
                .lines
                .borrow_mut()
                .put(line_shape_key(generation, 0), colored_line(&hot, &palette));
            drop(hot);

            assert_eq!(
                fixture.invalidate(Cause::AtlasResource),
                CacheRebuild::AtlasSprites
            );
            util_sprites = replace_glyph_cache_atlas(
                &glyph_cache,
                &fonts,
                &metrics,
                ledgered_atlas_surface(ledger),
                ledger,
            )
            .unwrap();
            assert_eq!(util_sprites.white_space.texture.width(), LEDGER_ATLAS_SIDE);

            let atlas = ledger.texture_counter(GpuTexturePurpose::Atlas);
            assert!(
                atlas.live_bytes <= bound,
                "rebuild {rebuild}: {} live atlas bytes exceed 2x the atlas size ({bound}); \
                 a cache is pinning an old atlas texture",
                atlas.live_bytes
            );
            assert_eq!(
                (atlas.live_count, atlas.live_bytes),
                (1, atlas_bytes),
                "rebuild {rebuild}: only the current atlas may stay alive"
            );
        }

        let snapshot = ledger.snapshot();
        let atlas = snapshot.textures["atlas"];
        assert_eq!(snapshot.atlas_generations, REBUILDS);
        assert_eq!(
            atlas.created_total,
            REBUILDS + 1,
            "every rebuild made a new atlas"
        );
        assert_eq!(atlas.released_total, REBUILDS, "every old atlas was freed");
        assert!(atlas.peak_live_bytes <= bound);
        assert_eq!(
            fixture.shapes.borrow().len() as u64,
            REBUILDS + 1,
            "the shaping output itself must survive every rebuild"
        );
        assert!(fixture.lines.borrow().is_empty());
        assert_eq!(
            glyph_cache.borrow().shape_binding_bytes(),
            0,
            "no binding outlives the atlas it was resolved in"
        );

        // The surviving hot entry re-resolves its sprites into the current
        // atlas without being shaped again.
        let clusters = Line::from_text("AVfi", &CellAttributes::default(), 0, None).cluster(None);
        let hot_key =
            BorrowedShapeCacheKey::new(&TextStyle::default(), font.id(), &clusters[0], None)
                .to_owned();
        let hot = Rc::clone(fixture.shapes.borrow_mut().get(&hot_key).unwrap());
        let (again, sprites) = shape_through_cache(&fixture, &glyph_cache, &font, &metrics, "AVfi");
        assert!(Rc::ptr_eq(&again, &hot), "no re-shape after a rebuild");
        let atlas = ledger.texture_counter(GpuTexturePurpose::Atlas);
        assert_eq!((atlas.live_count, atlas.live_bytes), (1, atlas_bytes));
        drop(sprites);
    }

    /// Negative control for the test above: a retained sprite binding (what
    /// a shape-cache entry held before ft-yccm0.4.3.4) keeps its atlas visible
    /// in the ledger, and the atlas is freed once the binding goes away.
    #[test]
    fn ledger_counts_an_atlas_pinned_by_a_retained_sprite_binding() {
        config::use_test_configuration();
        let fonts = Rc::new(FontConfiguration::new(None, 96).unwrap());
        let metrics = RenderMetrics::new(&fonts).unwrap();
        let font = fonts.resolve_font(&TextStyle::default()).unwrap();
        let ledger = private_ledger();
        let atlas_bytes = texture_bytes(LEDGER_ATLAS_SIDE as u64, LEDGER_ATLAS_SIDE as u64, 4);
        let glyph_cache = RefCell::new(
            GlyphCache::with_atlas_surface(&fonts, ledgered_atlas_surface(ledger)).unwrap(),
        );
        let mut _util_sprites = UtilSprites::new(&mut glyph_cache.borrow_mut(), &metrics).unwrap();
        let mut fixture = CacheFixture::new(0, 0);

        let mut retained = Vec::new();
        for _ in 0..3 {
            let (_, sprites) = shape_through_cache(&fixture, &glyph_cache, &font, &metrics, "AVfi");
            retained.push(sprites);
            fixture.invalidate(Cause::AtlasResource);
            _util_sprites = replace_glyph_cache_atlas(
                &glyph_cache,
                &fonts,
                &metrics,
                ledgered_atlas_surface(ledger),
                ledger,
            )
            .unwrap();
        }
        let pinned = ledger.texture_counter(GpuTexturePurpose::Atlas);
        assert_eq!(
            (pinned.live_count, pinned.live_bytes),
            (4, 4 * atlas_bytes),
            "three retained bindings pin three old atlases next to the current one"
        );
        assert!(
            pinned.live_bytes > 2 * atlas_bytes,
            "the 2x bound detects pinning"
        );

        drop(retained);
        let freed = ledger.texture_counter(GpuTexturePurpose::Atlas);
        assert_eq!((freed.live_count, freed.live_bytes), (1, atlas_bytes));
        assert_eq!(freed.peak_live_bytes, 4 * atlas_bytes);
    }

    fn line_shape_key(shape_generation: usize, index: usize) -> LineToEleShapeCacheKey {
        LineToEleShapeCacheKey {
            // Every supported Rust target has a pointer width no greater than
            // u128, so this widening cast is lossless even at usize::MAX.
            shape_hash: (index as u128).to_le_bytes(),
            composing: None,
            shape_generation,
        }
    }

    fn empty_line_shape_item() -> LineToElementShapeItem {
        LineToElementShapeItem {
            expires: None,
            shaped: Rc::new(Vec::new()),
            current_highlight: None,
            invalidate_on_hover_change: false,
        }
    }

    #[test]
    fn line_shape_key_widens_the_full_usize_domain_without_truncation() {
        assert_eq!(
            line_shape_key(0, usize::MAX).shape_hash,
            (usize::MAX as u128).to_le_bytes(),
        );
    }

    #[test]
    fn scale_change_advances_shape_generation_for_kerning_cache_invalidation() {
        assert_eq!(
            next_cache_generation(0),
            super::CacheGenerationAdvance {
                generation: 1,
                recycled_epoch: false,
            }
        );
        assert_eq!(
            next_cache_generation(41),
            super::CacheGenerationAdvance {
                generation: 42,
                recycled_epoch: false,
            }
        );
    }

    #[test]
    fn shape_generation_recycles_only_with_an_explicit_epoch_fence() {
        assert_eq!(
            next_cache_generation(usize::MAX - 1),
            super::CacheGenerationAdvance {
                generation: usize::MAX,
                recycled_epoch: false,
            }
        );
        assert_eq!(
            next_cache_generation(usize::MAX),
            super::CacheGenerationAdvance {
                generation: 0,
                recycled_epoch: true,
            },
            "generation zero can be reused only after callers retire the prior epoch"
        );
    }

    #[test]
    fn recycled_shape_generation_cannot_reuse_a_stale_zero_generation_line() {
        let config = ConfigHandle::default_config();
        let cache: RefCell<LfuCache<LineToEleShapeCacheKey, LineToElementShapeItem>> =
            RefCell::new(LfuCache::new(
                "test.line_to_ele_shape_cache.hit",
                "test.line_to_ele_shape_cache.miss",
                |config| config.line_to_ele_shape_cache_size,
                &config,
            ));
        let stale_key = line_shape_key(0, 7);
        cache
            .borrow_mut()
            .put(stale_key.clone(), empty_line_shape_item());

        let advance = next_cache_generation(usize::MAX);
        assert!(advance.recycled_epoch);
        clear_generation_keyed_line_shape_cache(&cache);

        assert!(cache.borrow_mut().get(&stale_key).is_none());
        let current_key = line_shape_key(advance.generation, 7);
        cache
            .borrow_mut()
            .put(current_key.clone(), empty_line_shape_item());
        assert!(cache.borrow_mut().get(&current_key).is_some());
    }

    #[test]
    fn shaping_input_change_clears_hot_stale_line_shape_generation() {
        let config = ConfigHandle::default_config();
        let capacity = config.line_to_ele_shape_cache_size;
        assert!(capacity > 1, "test requires a multi-entry line-shape cache");
        let cache: RefCell<LfuCache<LineToEleShapeCacheKey, LineToElementShapeItem>> =
            RefCell::new(LfuCache::new(
                "test.line_to_ele_shape_cache.hit",
                "test.line_to_ele_shape_cache.miss",
                |config| config.line_to_ele_shape_cache_size,
                &config,
            ));
        let old_generation = 41;

        for index in 0..capacity {
            cache.borrow_mut().put(
                line_shape_key(old_generation, index),
                empty_line_shape_item(),
            );
        }
        // Make every stale entry hot. Without a generation-boundary clear,
        // these unreachable entries would beat fresh frequency-zero entries
        // in LFU eviction and repeatedly evict newly shaped lines.
        for _ in 0..4 {
            for index in 0..capacity {
                assert!(
                    cache
                        .borrow_mut()
                        .get(&line_shape_key(old_generation, index))
                        .is_some()
                );
            }
        }

        clear_generation_keyed_line_shape_cache(&cache);
        assert!(cache.borrow().is_empty());

        let new_generation = next_cache_generation(old_generation).generation;
        for index in 0..capacity {
            cache.borrow_mut().put(
                line_shape_key(new_generation, index),
                empty_line_shape_item(),
            );
        }
        assert_eq!(cache.borrow().len(), capacity);
        for index in 0..capacity {
            assert!(
                cache
                    .borrow_mut()
                    .get(&line_shape_key(new_generation, index))
                    .is_some(),
                "new-generation line shape {index} was crowded out by stale entries"
            );
        }
    }

    fn test_terminal_size(rows: usize, cols: usize) -> super::TerminalSize {
        super::TerminalSize {
            rows,
            cols,
            pixel_height: rows * 16,
            pixel_width: cols * 8,
            dpi: 96,
        }
    }

    #[test]
    fn live_resize_throttle_coalesces_active_tab_and_converges_all_tabs_at_gesture_end() {
        let mut throttle = super::LiveResizeMuxThrottle::default();
        let t0 = std::time::Instant::now();
        let s1 = test_terminal_size(24, 80);
        let s2 = test_terminal_size(25, 82);
        let s3 = test_terminal_size(26, 84);
        let s4 = test_terminal_size(27, 86);

        // Leading edge dispatches to the active tab only, deferring inactive tabs.
        assert_eq!(
            throttle.on_grid_size_change(s1, true, t0),
            (super::LiveResizeCommitAction::ActiveTabOnly(s1), None)
        );
        assert!(throttle.has_pending());

        // Second step inside the throttle window schedules one trailing flush.
        let (action, trailing) =
            throttle.on_grid_size_change(s2, true, t0 + std::time::Duration::from_millis(10));
        assert_eq!(action, super::LiveResizeCommitAction::None);
        let (gen1, delay) = trailing.expect("first coalesced step schedules trailing flush");
        assert_eq!(delay, std::time::Duration::from_millis(40));

        // Third step in the same window updates pending size without scheduling a second timer.
        assert_eq!(
            throttle.on_grid_size_change(s3, true, t0 + std::time::Duration::from_millis(25)),
            (super::LiveResizeCommitAction::None, None)
        );

        // Trailing flush dispatches the newest coalesced size to the active tab only.
        assert_eq!(
            throttle.on_trailing_flush(gen1, t0 + std::time::Duration::from_millis(50)),
            super::LiveResizeCommitAction::ActiveTabOnly(s3)
        );
        // Inactive tabs still need convergence when the drag ends.
        assert!(throttle.has_pending());

        // Repeating the same trailing generation is a no-op once dispatched.
        assert_eq!(
            throttle.on_trailing_flush(gen1, t0 + std::time::Duration::from_millis(55)),
            super::LiveResizeCommitAction::None
        );

        // Another step after the interval dispatches immediately to the active tab.
        assert_eq!(
            throttle.on_grid_size_change(s4, true, t0 + std::time::Duration::from_millis(110)),
            (super::LiveResizeCommitAction::ActiveTabOnly(s4), None)
        );

        // Ending the live resize gesture converges all tabs to the final size.
        assert_eq!(
            throttle.finish_gesture(),
            super::LiveResizeCommitAction::AllTabs(s4)
        );
        assert!(!throttle.has_pending());
        assert_eq!(
            throttle.finish_gesture(),
            super::LiveResizeCommitAction::None
        );
    }

    #[test]
    fn live_resize_throttle_invalidates_stale_trailing_flush_after_gesture_end_or_non_live_resize()
    {
        let mut throttle = super::LiveResizeMuxThrottle::default();
        let t0 = std::time::Instant::now();
        let s1 = test_terminal_size(24, 80);
        let s2 = test_terminal_size(25, 81);
        let s3 = test_terminal_size(30, 100);

        assert_eq!(
            throttle.on_grid_size_change(s1, true, t0),
            (super::LiveResizeCommitAction::ActiveTabOnly(s1), None)
        );
        let (_, trailing) =
            throttle.on_grid_size_change(s2, true, t0 + std::time::Duration::from_millis(5));
        let (stale_gen, _) = trailing.expect("trailing flush scheduled");

        // Gesture ends before the trailing timer fires: all tabs converge immediately.
        assert_eq!(
            throttle.finish_gesture(),
            super::LiveResizeCommitAction::AllTabs(s2)
        );
        // Stale trailing callback is ignored.
        assert_eq!(
            throttle.on_trailing_flush(stale_gen, t0 + std::time::Duration::from_millis(50)),
            super::LiveResizeCommitAction::None
        );

        // Non-live resize always dispatches immediately to all tabs and clears state.
        assert_eq!(
            throttle.on_grid_size_change(s3, false, t0 + std::time::Duration::from_millis(60)),
            (super::LiveResizeCommitAction::AllTabs(s3), None)
        );
        assert!(!throttle.has_pending());
    }
}
