use crate::commands::{CommandDef, ExpandedCommand};
use crate::dashboard::{
    LiveDashboardPane, LivePaneDashboard, MAX_LIVE_DASHBOARD_PANES, dashboard_text,
};
use crate::overlay::selector::{matcher_pattern, matcher_score};
use crate::termwindow::box_model::*;
use crate::termwindow::modal::Modal;
use crate::termwindow::render::corners::{
    BOTTOM_LEFT_ROUNDED_CORNER, BOTTOM_RIGHT_ROUNDED_CORNER, TOP_LEFT_ROUNDED_CORNER,
    TOP_RIGHT_ROUNDED_CORNER,
};
use crate::termwindow::{DimensionContext, GuiWin, TermWindow};
use crate::utilsprites::RenderMetrics;
use anyhow::Context;
use config::Dimension;
use config::keyassignment::KeyAssignment;
use frecency::Frecency;
use luahelper::{from_lua_value_dynamic, impl_lua_conversion_dynamic};
use mux::{Mux, PaneRegistrationHandle};
use mux_lua::MuxPane;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use termwiz::nerdfonts::NERD_FONTS;
use wezterm_dynamic::{FromDynamic, ToDynamic};
use wezterm_term::{KeyCode, KeyModifiers, MouseEvent};
use window::Modifiers;
use window::color::LinearRgba;

struct MatchResults {
    selection: String,
    matches: Vec<usize>,
}

pub struct CommandPalette {
    element: RefCell<Option<Vec<ComputedElement>>>,
    selection: RefCell<String>,
    matches: RefCell<Option<MatchResults>>,
    selected_row: RefCell<usize>,
    top_row: RefCell<usize>,
    max_rows_on_screen: RefCell<usize>,
    commands: Vec<ExpandedCommand>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Recent {
    brief: String,
    frecency: Frecency,
}

fn recent_file_name() -> PathBuf {
    config::DATA_DIR.join(config::DATA_ARTIFACT_RECENT_COMMANDS)
}

fn load_recents() -> anyhow::Result<Vec<Recent>> {
    let file_name = recent_file_name();
    let bytes = config::read_user_owned_file(&file_name)?;
    let mut recents: Vec<Recent> = serde_json::from_slice(&bytes)?;
    recents.sort_by(|a, b| b.frecency.score().total_cmp(&a.frecency.score()));
    Ok(recents)
}

fn save_recent(command: &ExpandedCommand) -> anyhow::Result<()> {
    let mut recents = load_recents().unwrap_or_else(|_| vec![]);
    if let Some(recent_idx) = recents.iter().position(|r| r.brief == command.brief) {
        let recent = recents.get_mut(recent_idx).unwrap();
        recent.frecency.register_access();
    } else {
        let mut frecency = Frecency::new();
        frecency.register_access();
        recents.push(Recent {
            brief: command.brief.to_string(),
            frecency,
        });
    }

    let json = serde_json::to_string(&recents)?;
    let file_name = recent_file_name();
    config::write_user_owned_file(&file_name, json.as_bytes())?;
    Ok(())
}

#[derive(Debug, Clone, FromDynamic, ToDynamic)]
pub struct UserPaletteEntry {
    pub brief: String,
    pub doc: Option<String>,
    pub action: KeyAssignment,
    pub icon: Option<String>,
}
impl_lua_conversion_dynamic!(UserPaletteEntry);

pub(crate) async fn build_commands(
    gui_window: Option<GuiWin>,
    pane: Option<MuxPane>,
    filter_copy_mode: bool,
) -> Vec<ExpandedCommand> {
    let mut commands = CommandDef::actions_for_palette(&config::configuration()).await;

    match config::run_immediate_with_lua_config(|lua| {
        let mut entries: Vec<UserPaletteEntry> = vec![];

        if let (Some(lua), Some(gui_window)) = (lua, gui_window) {
            let result = config::lua::emit_sync_callback(
                &*lua,
                ("augment-command-palette".to_string(), (gui_window, pane)),
            )?;

            if !matches!(&result, mlua::Value::Nil) {
                entries = from_lua_value_dynamic(result)?;
            }
        }

        Ok(entries)
    }) {
        Ok(entries) => {
            for entry in entries {
                commands.push(ExpandedCommand {
                    brief: entry.brief.into(),
                    doc: match entry.doc {
                        Some(doc) => doc.into(),
                        None => "".into(),
                    },
                    action: entry.action,
                    keys: vec![],
                    menubar: &[],
                    icon: entry.icon.map(Cow::Owned),
                });
            }
        }
        Err(err) => {
            log::warn!("augment-command-palette: {err:#}");
        }
    }

    commands.retain(|cmd| {
        if filter_copy_mode {
            !matches!(cmd.action, KeyAssignment::CopyMode(_))
        } else {
            true
        }
    });

    let mut scores: HashMap<&str, f64> = HashMap::new();
    let recents = load_recents();
    if let Ok(recents) = &recents {
        for r in recents {
            scores.insert(&r.brief, r.frecency.score());
        }
    }

    commands.sort_by(|a, b| {
        match (scores.get(&*a.brief), scores.get(&*b.brief)) {
            // Want descending frecency score, so swap a<->b
            // for the compare here
            (Some(a), Some(b)) => match b.partial_cmp(a) {
                Some(Ordering::Equal) | None => {}
                Some(ordering) => return ordering,
            },
            (Some(_), None) => return Ordering::Less,
            (None, Some(_)) => return Ordering::Greater,
            (None, None) => {}
        }

        match a.menubar.cmp(&b.menubar) {
            Ordering::Equal => a.brief.cmp(&b.brief),
            ordering => ordering,
        }
    });

    commands
}

#[derive(Debug)]
struct MatchResult {
    row_idx: usize,
    score: u32,
}

impl MatchResult {
    fn new(row_idx: usize, score: u32, selection: &str, commands: &[ExpandedCommand]) -> Self {
        Self {
            row_idx,
            score: if commands[row_idx].brief == selection {
                // Pump up the score for an exact match, otherwise
                // the order may be undesirable if there are a lot
                // of candidates with the same score
                u32::MAX
            } else {
                score
            },
        }
    }
}

fn compute_matches(selection: &str, commands: &[ExpandedCommand]) -> Vec<usize> {
    if selection.is_empty() {
        commands.iter().enumerate().map(|(idx, _)| idx).collect()
    } else {
        let pattern = matcher_pattern(selection);

        let start = std::time::Instant::now();
        let mut scores: Vec<MatchResult> = commands
            .par_iter()
            .enumerate()
            .filter_map(|(row_idx, entry)| {
                let group = entry.menubar.join(" ");
                let text = format!("{group}: {}. {} {:?}", entry.brief, entry.doc, entry.action);
                matcher_score(&pattern, &text)
                    .map(|score| MatchResult::new(row_idx, score, selection, commands))
            })
            .collect();
        scores.sort_by(|a, b| a.score.cmp(&b.score).reverse());
        log::trace!("matching took {:?}", start.elapsed());

        scores.iter().map(|result| result.row_idx).collect()
    }
}

impl CommandPalette {
    pub fn new(commands: Vec<ExpandedCommand>) -> Self {
        Self {
            element: RefCell::new(None),
            selection: RefCell::new(String::new()),
            commands,
            matches: RefCell::new(None),
            selected_row: RefCell::new(0),
            top_row: RefCell::new(0),
            max_rows_on_screen: RefCell::new(0),
        }
    }

    fn compute(
        term_window: &mut TermWindow,
        selection: &str,
        commands: &[ExpandedCommand],
        matches: &MatchResults,
        max_rows_on_screen: usize,
        selected_row: usize,
        top_row: usize,
        heading: Option<&str>,
    ) -> anyhow::Result<Vec<ComputedElement>> {
        let font = term_window
            .fonts
            .command_palette_font()
            .context("failed to resolve command palette font")?;
        let metrics = RenderMetrics::with_font_metrics(&font.metrics());

        let top_bar_height = if term_window.show_tab_bar && !term_window.config.tab_bar_at_bottom {
            term_window
                .tab_bar_pixel_height()
                .context("failed to compute tab bar height")?
        } else {
            0.
        };
        let (padding_left, padding_top) = term_window.padding_left_top();
        let border = term_window.get_os_border();
        let top_pixel_y = top_bar_height + padding_top + border.top.get() as f32;

        let mut elements = Vec::new();
        if let Some(heading) = heading {
            for line in heading.lines() {
                elements.push(
                    Element::new(&font, ElementContent::Text(line.to_string()))
                        .display(DisplayType::Block),
                );
            }
        }
        elements.push(
            Element::new(&font, ElementContent::Text(format!("> {selection}_")))
                .colors(ElementColors {
                    border: BorderColor::default(),
                    bg: LinearRgba::TRANSPARENT.into(),
                    text: term_window
                        .config
                        .command_palette_fg_color
                        .to_linear()
                        .into(),
                })
                .display(DisplayType::Block),
        );

        if heading.is_some() && matches.matches.is_empty() {
            elements.push(
                Element::new(&font, ElementContent::Text("No matching panes".into()))
                    .display(DisplayType::Block),
            );
        }

        for (display_idx, command) in matches
            .matches
            .iter()
            .map(|&idx| &commands[idx])
            .enumerate()
            .skip(top_row)
            .take(max_rows_on_screen)
        {
            let group = if command.menubar.is_empty() {
                String::new()
            } else {
                format!("{}: ", command.menubar.join(" | "))
            };

            let icon = match &command.icon {
                Some(nf) => NERD_FONTS.get(nf.as_ref()).unwrap_or_else(|| {
                    log::error!("nerdfont {nf} not found in NERD_FONTS");
                    &'?'
                }),
                None => &' ',
            };

            let solid_bg_color: InheritableColor = term_window
                .config
                .command_palette_bg_color
                .to_linear()
                .into();
            let solid_fg_color: InheritableColor = term_window
                .config
                .command_palette_fg_color
                .to_linear()
                .into();

            let (bg, text) = if display_idx == selected_row {
                (solid_fg_color.clone(), solid_bg_color.clone())
            } else {
                (LinearRgba::TRANSPARENT.into(), solid_fg_color.clone())
            };

            let (label_bg, label_text) = if display_idx == selected_row {
                (solid_fg_color.clone(), solid_bg_color.clone())
            } else {
                (solid_bg_color.clone(), solid_fg_color.clone())
            };

            // DRY if the brief and doc are the same
            let label = if command.doc.is_empty()
                || command.brief.to_ascii_lowercase() == command.doc.to_ascii_lowercase()
            {
                format!("{group}{}", command.brief)
            } else {
                format!("{group}{}. {}", command.brief, command.doc)
            };

            let mut row = vec![
                Element::new(&font, ElementContent::Text(icon.to_string()))
                    .min_width(Some(Dimension::Cells(2.))),
                Element::new(&font, ElementContent::Text(label)),
            ];

            if !command.keys.is_empty() {
                let mut keys = command.keys.clone();

                keys.sort_by(|(a_mods, a_key), (b_mods, b_key)| {
                    fn score_mods(mods: &Modifiers) -> usize {
                        let mut score: usize = mods.bits() as usize;
                        // Prefer keys with CMD on macOS, but not on other systems,
                        // where CMD tends to be reserved by the desktop environment
                        if cfg!(target_os = "macos") && mods.contains(Modifiers::SUPER) {
                            score += 1000;
                        } else if !cfg!(target_os = "macos") && !mods.contains(Modifiers::SUPER) {
                            score += 1000;
                        }
                        score
                    }

                    let a_mods = score_mods(a_mods);
                    let b_mods = score_mods(b_mods);

                    match b_mods.cmp(&a_mods) {
                        Ordering::Equal => {}
                        ordering => return ordering,
                    }

                    a_key.cmp(&b_key)
                });

                let separator = if term_window.config.ui_key_cap_rendering
                    == ::window::UIKeyCapRendering::AppleSymbols
                {
                    " "
                } else {
                    "-"
                };

                let mut keys = keys
                    .into_iter()
                    .map(|(mods, keycode)| {
                        let mut mod_string =
                            mods.to_string_with_separator(::window::ModifierToStringArgs {
                                separator,
                                want_none: false,
                                ui_key_cap_rendering: Some(term_window.config.ui_key_cap_rendering),
                            });
                        if !mod_string.is_empty() {
                            mod_string.push_str(separator);
                        }
                        let keycode = crate::inputmap::ui_key(
                            &keycode,
                            term_window.config.ui_key_cap_rendering,
                        );
                        format!("{mod_string}{keycode}")
                    })
                    .collect::<Vec<_>>();

                keys.dedup();
                keys.truncate(term_window.config.palette_max_key_assigments_for_action);

                let key_label = keys.join(", ");

                row.push(
                    Element::new(&font, ElementContent::Text(key_label))
                        .float(Float::Right)
                        .padding(BoxDimension {
                            left: Dimension::Cells(1.25),
                            right: Dimension::Cells(0.5),
                            top: Dimension::Cells(0.),
                            bottom: Dimension::Cells(0.),
                        })
                        .zindex(10)
                        .colors(ElementColors {
                            border: BorderColor::default(),
                            bg: label_bg.clone(),
                            text: label_text.clone(),
                        }),
                );
            }

            elements.push(
                Element::new(&font, ElementContent::Children(row))
                    .colors(ElementColors {
                        border: BorderColor::default(),
                        bg,
                        text,
                    })
                    .padding(BoxDimension {
                        left: Dimension::Cells(0.25),
                        right: Dimension::Cells(0.25),
                        top: Dimension::Cells(0.),
                        bottom: Dimension::Cells(0.),
                    })
                    .min_width(Some(Dimension::Percent(1.)))
                    .display(DisplayType::Block),
            );
        }

        let dimensions = term_window.dimensions;
        let size = term_window.terminal_size;

        // Avoid covering the entire width
        let desired_width = (size.cols / 3).max(120).min(size.cols);

        // Center it
        let avail_pixel_width =
            size.cols as f32 * term_window.render_metrics.cell_size.width as f32;
        let desired_pixel_width =
            desired_width as f32 * term_window.render_metrics.cell_size.width as f32;

        let element = Element::new(&font, ElementContent::Children(elements))
            .colors(ElementColors {
                border: BorderColor::new(
                    term_window
                        .config
                        .command_palette_bg_color
                        .to_linear()
                        .into(),
                ),
                bg: term_window
                    .config
                    .command_palette_bg_color
                    .to_linear()
                    .into(),
                text: term_window
                    .config
                    .command_palette_fg_color
                    .to_linear()
                    .into(),
            })
            .margin(BoxDimension {
                left: Dimension::Cells(0.25),
                right: Dimension::Cells(0.25),
                top: Dimension::Cells(0.25),
                bottom: Dimension::Cells(0.25),
            })
            .padding(BoxDimension {
                left: Dimension::Cells(0.25),
                right: Dimension::Cells(0.25),
                top: Dimension::Cells(0.25),
                bottom: Dimension::Cells(0.25),
            })
            .border(BoxDimension::new(Dimension::Pixels(1.)))
            .border_corners(Some(Corners {
                top_left: SizedPoly {
                    width: Dimension::Cells(0.25),
                    height: Dimension::Cells(0.25),
                    poly: TOP_LEFT_ROUNDED_CORNER,
                },
                top_right: SizedPoly {
                    width: Dimension::Cells(0.25),
                    height: Dimension::Cells(0.25),
                    poly: TOP_RIGHT_ROUNDED_CORNER,
                },
                bottom_left: SizedPoly {
                    width: Dimension::Cells(0.25),
                    height: Dimension::Cells(0.25),
                    poly: BOTTOM_LEFT_ROUNDED_CORNER,
                },
                bottom_right: SizedPoly {
                    width: Dimension::Cells(0.25),
                    height: Dimension::Cells(0.25),
                    poly: BOTTOM_RIGHT_ROUNDED_CORNER,
                },
            }))
            .min_width(Some(Dimension::Pixels(desired_pixel_width)));

        let x_adjust = ((avail_pixel_width - padding_left) - desired_pixel_width) / 2.;

        let computed = term_window.compute_element(
            &LayoutContext {
                height: DimensionContext {
                    dpi: dimensions.dpi as f32,
                    pixel_max: dimensions.pixel_height as f32,
                    pixel_cell: metrics.cell_size.height as f32,
                },
                width: DimensionContext {
                    dpi: dimensions.dpi as f32,
                    pixel_max: dimensions.pixel_width as f32,
                    pixel_cell: metrics.cell_size.width as f32,
                },
                bounds: euclid::rect(
                    padding_left + x_adjust,
                    top_pixel_y,
                    desired_pixel_width,
                    size.rows as f32 * term_window.render_metrics.cell_size.height as f32,
                ),
                metrics: &metrics,
                chrome: term_window.chrome()?,
                zindex: 100,
            },
            &element,
        )?;

        Ok(vec![computed])
    }

    fn updated_input(&self) {
        *self.selected_row.borrow_mut() = 0;
        *self.top_row.borrow_mut() = 0;
    }

    fn move_up(&self) {
        let mut row = self.selected_row.borrow_mut();
        *row = row.saturating_sub(1);

        let mut top_row = self.top_row.borrow_mut();
        if *row < *top_row {
            *top_row = *row;
        }
    }

    fn move_down(&self) {
        let max_rows_on_screen = *self.max_rows_on_screen.borrow();
        let limit = self
            .matches
            .borrow()
            .as_ref()
            .map(|m| m.matches.len())
            .unwrap_or_else(|| self.commands.len())
            .saturating_sub(1);
        let mut row = self.selected_row.borrow_mut();
        *row = row.saturating_add(1).min(limit);
        let mut top_row = self.top_row.borrow_mut();
        if *row > *top_row + max_rows_on_screen - 1 {
            *top_row = row.saturating_sub(max_rows_on_screen - 1);
        }
    }
}

impl Modal for CommandPalette {
    fn perform_assignment(
        &self,
        _assignment: &KeyAssignment,
        _term_window: &mut TermWindow,
    ) -> bool {
        false
    }

    fn mouse_event(&self, _event: MouseEvent, _term_window: &mut TermWindow) -> anyhow::Result<()> {
        Ok(())
    }

    fn key_down(
        &self,
        key: KeyCode,
        mods: KeyModifiers,
        term_window: &mut TermWindow,
    ) -> anyhow::Result<bool> {
        match (key, mods) {
            (KeyCode::Escape, KeyModifiers::NONE) | (KeyCode::Char('g'), KeyModifiers::CTRL) => {
                term_window.cancel_modal();
            }
            (KeyCode::UpArrow, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CTRL) => {
                self.move_up();
            }
            (KeyCode::DownArrow, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CTRL) => {
                self.move_down();
            }
            (KeyCode::Char(c), KeyModifiers::NONE) | (KeyCode::Char(c), KeyModifiers::SHIFT) => {
                // Type to add to the selection
                let mut selection = self.selection.borrow_mut();
                selection.push(c);
                self.updated_input();
            }
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                // Backspace to edit the selection
                let mut selection = self.selection.borrow_mut();
                selection.pop();
                self.updated_input();
            }
            (KeyCode::Char('u'), KeyModifiers::CTRL) => {
                // CTRL-u to clear the selection
                let mut selection = self.selection.borrow_mut();
                selection.clear();
                self.updated_input();
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                // Enter the selected character to the current pane
                let selected_idx = *self.selected_row.borrow();
                let alias_idx = match self.matches.borrow().as_ref() {
                    None => return Ok(true),
                    Some(results) => match results.matches.get(selected_idx) {
                        Some(i) => *i,
                        None => return Ok(true),
                    },
                };
                let item = &self.commands[alias_idx];
                if let Err(err) = save_recent(item) {
                    log::error!("Error while saving recents: {err:#}");
                }
                term_window.cancel_modal();

                if let Some(pane) = term_window.get_active_pane_or_overlay() {
                    if let Err(err) = term_window.perform_key_assignment(&pane, &item.action) {
                        log::error!("Error while performing {item:?}: {err:#}");
                    }
                }
                return Ok(true);
            }
            _ => return Ok(false),
        }
        term_window.invalidate_modal();
        Ok(true)
    }

    fn computed_element(
        &self,
        term_window: &mut TermWindow,
    ) -> anyhow::Result<Ref<'_, [ComputedElement]>> {
        let selection = self.selection.borrow();
        let selection = selection.as_str();

        let mut results = self.matches.borrow_mut();

        let font = term_window
            .fonts
            .command_palette_font()
            .context("failed to resolve command palette font")?;
        let metrics = RenderMetrics::with_font_metrics(&font.metrics());

        let mut max_rows_on_screen = ((term_window.dimensions.pixel_height * 8 / 10)
            / (metrics.cell_size.height as usize).max(1))
        .saturating_sub(2);
        if let Some(size) = term_window.config.command_palette_rows {
            max_rows_on_screen = max_rows_on_screen.min(size);
        }
        *self.max_rows_on_screen.borrow_mut() = max_rows_on_screen;

        let rebuild_matches = results
            .as_ref()
            .map(|m| m.selection != selection)
            .unwrap_or(true);
        if rebuild_matches {
            results.replace(MatchResults {
                selection: selection.to_string(),
                matches: compute_matches(selection, &self.commands),
            });
        };
        let matches = results.as_ref().unwrap();

        if self.element.borrow().is_none() {
            let element = Self::compute(
                term_window,
                selection,
                &self.commands,
                matches,
                max_rows_on_screen,
                *self.selected_row.borrow(),
                *self.top_row.borrow(),
                None,
            )?;
            self.element.borrow_mut().replace(element);
        }
        Ok(Ref::map(self.element.borrow(), |v| {
            v.as_ref().unwrap().as_slice()
        }))
    }

    fn reconfigure(&self, _term_window: &mut TermWindow) {
        self.element.borrow_mut().take();
    }
}

/// Read-only pane dashboard. Rows come from the current window's mux topology;
/// only an explicit selection performs a focus transaction. The retained
/// handles are weak, exact registration capabilities, not cached pane IDs.
pub struct PaneDashboard {
    element: RefCell<Option<Vec<ComputedElement>>>,
    model: RefCell<LivePaneDashboard>,
    targets: RefCell<HashMap<[u8; 16], PaneRegistrationHandle>>,
    last_refresh: Cell<Option<Instant>>,
    notice: RefCell<Option<&'static str>>,
}

impl PaneDashboard {
    pub fn new() -> Self {
        Self {
            element: RefCell::new(None),
            model: RefCell::new(LivePaneDashboard::default()),
            targets: RefCell::new(HashMap::new()),
            last_refresh: Cell::new(None),
            notice: RefCell::new(None),
        }
    }

    pub fn attention() -> Self {
        let dashboard = Self::new();
        dashboard.model.borrow_mut().set_attention_only(true);
        dashboard
    }

    fn refresh(&self, term_window: &mut TermWindow) {
        term_window.refresh_agent_activity();
        term_window.refresh_watcher_activity();
        let mut rows = Vec::new();
        let mut targets = HashMap::new();
        let mut truncated = false;
        let mut remaining = MAX_LIVE_DASHBOARD_PANES;
        if let Some(mux) = Mux::try_get() {
            // Never invoke pane callbacks while holding the window registry.
            let tabs: Vec<_> = mux
                .get_window(term_window.mux_window_id)
                .map(|window| {
                    truncated = window.iter().count() > MAX_LIVE_DASHBOARD_PANES;
                    window
                        .iter()
                        .take(MAX_LIVE_DASHBOARD_PANES)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let focused = mux
                .get_active_tab_for_window(term_window.mux_window_id)
                .and_then(|tab| tab.get_active_pane());
            'tabs: for (tab_position, tab) in tabs.iter().enumerate() {
                for pane in tab.iter_all_panes() {
                    if remaining == 0 {
                        truncated = true;
                        break 'tabs;
                    }
                    remaining -= 1;
                    let Some(registration) = mux.capture_pane_registration(&pane) else {
                        continue;
                    };
                    let Some(title) = registration.try_with_current(|current| {
                        // Published facts are nonblocking. Missing metadata is
                        // visible; the dashboard never reaches into terminal
                        // history or waits on the parser for a title.
                        current
                            .coherent_render_facts()
                            .map(|facts| dashboard_text(&facts.title))
                            .unwrap_or_else(|| "Title unavailable".into())
                    }) else {
                        continue;
                    };
                    let domain = mux
                        .get_domain(pane.domain_id())
                        .map(|domain| dashboard_text(domain.domain_name()))
                        .unwrap_or_else(|| "Domain unavailable".into());
                    let identity = registration.wire_identity();
                    rows.push(LiveDashboardPane {
                        watcher_state: term_window.watcher_state_for(&pane),
                        pane_id: registration.pane_id(),
                        registration: identity,
                        tab_id: tab.tab_id(),
                        tab_position,
                        domain,
                        title,
                        is_focused: focused
                            .as_ref()
                            .is_some_and(|focused| Arc::ptr_eq(focused, &pane)),
                        activity: term_window.agent_activity_hint(registration.pane_id(), identity),
                    });
                    targets.insert(identity, registration);
                }
            }
        }
        self.model.borrow_mut().replace_panes(rows, truncated);
        self.targets.replace(targets);
        self.last_refresh.set(Some(Instant::now()));
        self.element.borrow_mut().take();
    }

    fn focus_selection(&self, term_window: &mut TermWindow) -> anyhow::Result<()> {
        let selected = self.model.borrow().selected_registration();
        let target = selected.and_then(|identity| self.targets.borrow().get(&identity).cloned());
        let Some(target) = target else {
            return Ok(());
        };
        let focused = (|| {
            let mux = Mux::try_get().context("dashboard mux is unavailable")?;
            let target = target
                .operation_guard(&mux)
                .context("dashboard pane registration has retired")?;
            let (_, window_id, _) = target.exact_location_ids()?;
            anyhow::ensure!(
                window_id == term_window.mux_window_id,
                "dashboard pane moved to another window"
            );
            target.with_current_pane(|pane| pane.focus_pane_and_containing_tab())
        })();
        match focused {
            Ok(()) => term_window.cancel_modal(),
            Err(_) => {
                self.notice
                    .replace(Some("Pane closed or moved; choose a pane again."));
                self.refresh(term_window);
                term_window.invalidate_modal();
            }
        }
        Ok(())
    }
}

impl Modal for PaneDashboard {
    fn perform_assignment(&self, assignment: &KeyAssignment, term_window: &mut TermWindow) -> bool {
        if matches!(assignment, KeyAssignment::ToggleDashboard) {
            term_window.cancel_modal();
            true
        } else {
            false
        }
    }

    fn mouse_event(&self, _event: MouseEvent, _term_window: &mut TermWindow) -> anyhow::Result<()> {
        Ok(())
    }

    fn key_down(
        &self,
        key: KeyCode,
        mods: KeyModifiers,
        term_window: &mut TermWindow,
    ) -> anyhow::Result<bool> {
        match (key, mods) {
            (KeyCode::Escape, KeyModifiers::NONE) | (KeyCode::Char('g'), KeyModifiers::CTRL) => {
                term_window.cancel_modal();
                return Ok(true);
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                self.focus_selection(term_window)?;
                return Ok(true);
            }
            (KeyCode::UpArrow, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CTRL) => {
                self.model.borrow_mut().move_selection(false);
            }
            (KeyCode::DownArrow, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CTRL) => {
                self.model.borrow_mut().move_selection(true);
            }
            (KeyCode::Char('r'), KeyModifiers::CTRL) => self.refresh(term_window),
            (KeyCode::Char('u'), KeyModifiers::CTRL) => {
                self.model.borrow_mut().set_query(String::new());
            }
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                let mut model = self.model.borrow_mut();
                let mut query = model.query().to_string();
                query.pop();
                model.set_query(query);
            }
            (KeyCode::Char(ch), KeyModifiers::NONE) | (KeyCode::Char(ch), KeyModifiers::SHIFT) => {
                let mut model = self.model.borrow_mut();
                let mut query = model.query().to_string();
                query.push(ch);
                model.set_query(query);
            }
            // Let configured shortcuts (including ToggleDashboard) reach the
            // assignment dispatcher. Its final modal dispatch still consumes
            // unbound keys before they can reach the underlying shell.
            _ => return Ok(false),
        }
        term_window.invalidate_modal();
        Ok(true)
    }

    fn computed_element(
        &self,
        term_window: &mut TermWindow,
    ) -> anyhow::Result<Ref<'_, [ComputedElement]>> {
        if self
            .last_refresh
            .get()
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(1))
        {
            self.refresh(term_window);
        }
        // Data refresh is operational rather than a cosmetic animation. Keep
        // quiet panes and closed tabs fresh even when their terminal contents
        // no longer cause repaints, including when reduce-motion is enabled.
        if term_window.focused.is_some() {
            if let Some(last_refresh) = self.last_refresh.get() {
                term_window.schedule_animation_wake(last_refresh + Duration::from_secs(1));
            }
        }
        if self.element.borrow().is_none() {
            let model = self.model.borrow();
            let matches = MatchResults {
                selection: model.query().to_string(),
                matches: model.matching_indices(),
            };
            let commands: Vec<_> = model
                .panes()
                .iter()
                .map(|pane| ExpandedCommand {
                    brief: pane.label().into(),
                    doc: "".into(),
                    action: KeyAssignment::Nop,
                    keys: vec![],
                    menubar: &[],
                    icon: None,
                })
                .collect();
            let font = term_window.fonts.command_palette_font()?;
            let metrics = RenderMetrics::with_font_metrics(&font.metrics());
            let available = ((term_window.dimensions.pixel_height * 8 / 10)
                / (metrics.cell_size.height as usize).max(1))
            .saturating_sub(4)
            .max(1);
            let visible_rows = term_window
                .config
                .command_palette_rows
                .unwrap_or(available)
                .max(1)
                .min(available);
            let selected = model.selected_row(&matches.matches);
            let top = selected.unwrap_or(0).saturating_sub(visible_rows - 1);
            let status = self.notice.borrow();
            let title = if model.attention_only() {
                "Quiet agent hints"
            } else {
                "Pane dashboard"
            };
            let activity_status = if !term_window.config.agent_detection_enabled {
                "Activity hints disabled"
            } else if model.attention_only() {
                "No output after local input; silence is not an error diagnosis"
            } else {
                "Provider? is a title hint; activity is observed, ownership unverified"
            };
            let heading = format!(
                "{title} · {}/{}{} panes · {activity_status}\n{}",
                matches.matches.len(),
                model.panes().len(),
                if model.truncated { "+" } else { "" },
                status.unwrap_or(
                    "Type to filter; ↑/↓ select; Enter focus; Ctrl+R refresh; Esc close"
                ),
            );
            self.element.replace(Some(CommandPalette::compute(
                term_window,
                model.query(),
                &commands,
                &matches,
                visible_rows,
                selected.unwrap_or(usize::MAX),
                top,
                Some(&heading),
            )?));
        }
        Ok(Ref::map(self.element.borrow(), |elements| {
            elements.as_ref().unwrap().as_slice()
        }))
    }

    fn reconfigure(&self, _term_window: &mut TermWindow) {
        self.element.borrow_mut().take();
    }
}
