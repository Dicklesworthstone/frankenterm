use crate::quad::TripleLayerQuadAllocator;
use crate::termwindow::UIItem;
use crate::termwindow::render::RenderScreenLineParams;
use crate::utilsprites::RenderMetrics;
use config::ConfigHandle;
use mux::renderable::RenderableDimensions;
use wezterm_term::color::{ColorAttribute, ColorPalette};
use window::color::LinearRgba;

impl crate::TermWindow {
    pub fn paint_tab_bar(&mut self, layers: &mut TripleLayerQuadAllocator) -> anyhow::Result<()> {
        if self.config.use_fancy_tab_bar {
            if self.fancy_tab_bar.is_none() {
                let palette = self.palette().clone();
                let tab_bar = self.build_fancy_tab_bar(&palette)?;
                self.fancy_tab_bar.replace(tab_bar);
            }

            self.ui_items.append(&mut self.paint_fancy_tab_bar()?);
            return Ok(());
        }

        let palette = self.palette().clone();
        let mut items = self.paint_retro_tab_bar(layers, &palette)?;
        self.ui_items.append(&mut items);
        Ok(())
    }

    /// The retro tab bar, a line of cells drawn as a screen line into
    /// `layers`, and its hit-test items. The Metal front end draws it with
    /// the same code into its own chrome target (ft-yccm0.4.7.1).
    pub(crate) fn paint_retro_tab_bar(
        &self,
        layers: &mut TripleLayerQuadAllocator,
        palette: &ColorPalette,
    ) -> anyhow::Result<Vec<UIItem>> {
        let border = self.get_os_border();

        let tab_bar_height = self.tab_bar_pixel_height()?;
        let tab_bar_y = if self.config.tab_bar_at_bottom {
            ((self.dimensions.pixel_height as f32) - (tab_bar_height + border.bottom.get() as f32))
                .max(0.)
        } else {
            border.top.get() as f32
        };

        // Register the tab bar location
        let items = self.tab_bar.compute_ui_items(
            tab_bar_y as usize,
            self.render_metrics.cell_size.height as usize,
            self.render_metrics.cell_size.width as usize,
        );

        let window_is_transparent =
            !self.window_background.is_empty() || self.config.window_background_opacity != 1.0;
        let chrome = self.chrome()?;
        let white_space = chrome.util_sprites().white_space.texture_coords();
        let filled_box = chrome.util_sprites().filled_box.texture_coords();
        let default_bg = palette
            .resolve_bg(ColorAttribute::Default)
            .to_linear()
            .mul_alpha(if window_is_transparent {
                0.
            } else {
                self.config.text_background_opacity
            });

        self.render_screen_line(
            RenderScreenLineParams {
                top_pixel_y: tab_bar_y,
                left_pixel_x: 0.,
                pixel_width: self.dimensions.pixel_width as f32,
                stable_line_idx: None,
                line: self.tab_bar.line(),
                selection: 0..0,
                cursor: &Default::default(),
                palette,
                dims: &RenderableDimensions {
                    cols: self.dimensions.pixel_width
                        / (self.render_metrics.cell_size.width as usize).max(1),
                    physical_top: 0,
                    scrollback_rows: 0,
                    scrollback_top: 0,
                    viewport_rows: 1,
                    dpi: self.terminal_size.dpi,
                    pixel_height: self.render_metrics.cell_size.height as usize,
                    pixel_width: self.terminal_size.pixel_width,
                    reverse_video: false,
                },
                config: &self.config,
                cursor_border_color: LinearRgba::default(),
                foreground: palette.foreground.to_linear(),
                pane: None,
                is_active: true,
                selection_fg: LinearRgba::default(),
                selection_bg: LinearRgba::default(),
                cursor_fg: LinearRgba::default(),
                cursor_bg: LinearRgba::default(),
                cursor_is_default_color: true,
                white_space,
                filled_box,
                window_is_transparent,
                default_bg,
                style: None,
                font: None,
                use_pixel_positioning: self.config.experimental_pixel_positioning,
                render_metrics: self.render_metrics,
                shape_key: None,
                password_input: false,
            },
            layers,
        )?;

        Ok(items)
    }

    pub fn tab_bar_pixel_height_impl(
        config: &ConfigHandle,
        fontconfig: &frankenterm_font::FontConfiguration,
        render_metrics: &RenderMetrics,
    ) -> anyhow::Result<f32> {
        if config.use_fancy_tab_bar {
            let font = fontconfig.title_font()?;
            let enforce_macos_integrated_min = cfg!(target_os = "macos")
                && !config.tab_bar_at_bottom
                && config
                    .window_decorations
                    .contains(::window::WindowDecorations::INTEGRATED_BUTTONS)
                && config.integrated_title_button_style
                    == ::window::IntegratedTitleButtonStyle::MacOsNative;
            Ok(fancy_tab_bar_pixel_height(
                font.metrics().cell_height.get() as f32,
                fontconfig.get_dpi() as f32,
                enforce_macos_integrated_min,
            ))
        } else {
            Ok(render_metrics.cell_size.height as f32)
        }
    }

    pub fn tab_bar_pixel_height(&self) -> anyhow::Result<f32> {
        Self::tab_bar_pixel_height_impl(&self.config, &self.fonts, &self.render_metrics)
    }
}

pub(crate) const MACOS_INTEGRATED_FANCY_TAB_BAR_MIN_HEIGHT_PT: f32 = 28.0;

pub(crate) fn fancy_tab_bar_pixel_height(
    title_cell_height_px: f32,
    dpi: f32,
    enforce_macos_integrated_min_height: bool,
) -> f32 {
    let base = (title_cell_height_px * 1.75).ceil();
    if enforce_macos_integrated_min_height && dpi.is_finite() && dpi > 0.0 {
        let min_px = (MACOS_INTEGRATED_FANCY_TAB_BAR_MIN_HEIGHT_PT * (dpi / 72.0)).ceil();
        base.max(min_px)
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_integrated_fancy_tab_bar_enforces_28pt_minimum_height() {
        // Small title font (10px at 1x -> 18px base) clamps to 28px (28pt).
        assert_eq!(fancy_tab_bar_pixel_height(10.0, 72.0, true), 28.0);
        // At 2x Retina (144 dpi), 20px cell -> 35px base clamps to 56px (28pt).
        assert_eq!(fancy_tab_bar_pixel_height(20.0, 144.0, true), 56.0);
        // Larger font exceeds minimum and uses the scaled cell height.
        assert_eq!(fancy_tab_bar_pixel_height(40.0, 144.0, true), 70.0);
        // Non-integrated / non-macOS mode preserves original height.
        assert_eq!(fancy_tab_bar_pixel_height(10.0, 72.0, false), 18.0);
    }
}
