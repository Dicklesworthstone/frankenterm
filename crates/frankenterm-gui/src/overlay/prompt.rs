use crate::scripting::guiwin::GuiWin;
use config::keyassignment::{KeyAssignment, PromptInputLine};
use mux::Mux;
use mux::tab::{Tab, TabId};
use mux::termwiztermtab::TermWizTerminal;
use mux_lua::MuxPane;
use std::rc::Rc;
use termwiz::cell::AttributeChange;
use termwiz::input::{InputEvent, KeyCode, KeyEvent, Modifiers};
use termwiz::lineedit::*;
use termwiz::surface::Change;
use termwiz::terminal::Terminal;

struct PromptHost {
    history: BasicHistory,
}

impl PromptHost {
    fn new() -> Self {
        Self {
            history: BasicHistory::default(),
        }
    }
}

impl LineEditorHost for PromptHost {
    fn history(&mut self) -> &mut dyn History {
        &mut self.history
    }

    fn resolve_action(
        &mut self,
        event: &InputEvent,
        editor: &mut LineEditor<'_>,
    ) -> Option<Action> {
        let (line, _cursor) = editor.get_line_and_cursor();
        if line.is_empty()
            && matches!(
                event,
                InputEvent::Key(KeyEvent {
                    key: KeyCode::Escape,
                    ..
                })
            )
        {
            Some(Action::Cancel)
        } else {
            None
        }
    }
}

pub fn show_line_prompt_overlay(
    mut term: TermWizTerminal,
    args: PromptInputLine,
    window: GuiWin,
    pane: MuxPane,
) -> anyhow::Result<()> {
    let name = match *args.action {
        KeyAssignment::EmitEvent(id) => id,
        _ => anyhow::bail!(
            "PromptInputLine requires action to be defined by wezterm.action_callback"
        ),
    };

    term.no_grab_mouse_in_raw_mode();
    let mut text = args.description.replace("\r\n", "\n").replace("\n", "\r\n");
    text.push_str("\r\n");
    term.render(&[Change::Text(text)])?;

    let mut host = PromptHost::new();
    let mut editor = LineEditor::new(&mut term);
    editor.set_prompt(&args.prompt);
    let line =
        editor.read_line_with_optional_initial_value(&mut host, args.initial_value.as_deref())?;

    let estimated_bytes = super::OVERLAY_MAIN_THREAD_ESTIMATED_BYTES
        .saturating_add(line.as_ref().map_or(0, String::len));
    super::reserve_overlay_main_thread(
        promise::spawn::MainThreadServiceClass::Input,
        estimated_bytes,
        "prompt action",
    )?
    .spawn(async move {
        trampoline(name, window, pane, line);
        anyhow::Result::<()>::Ok(())
    })
    .detach();

    Ok(())
}

fn trampoline(name: String, window: GuiWin, pane: MuxPane, line: Option<String>) {
    if let Ok(reservation) = super::reserve_overlay_main_thread(
        promise::spawn::MainThreadServiceClass::Input,
        super::OVERLAY_MAIN_THREAD_ESTIMATED_BYTES,
        "prompt callback",
    ) {
        reservation
            .spawn_local(async move {
                config::with_lua_config_on_main_thread(move |lua| {
                    do_event(lua, name, window, pane, line)
                })
                .await
            })
            .detach();
    }
}

async fn do_event(
    lua: Option<Rc<mlua::Lua>>,
    name: String,
    window: GuiWin,
    pane: MuxPane,
    line: Option<String>,
) -> anyhow::Result<()> {
    if let Some(lua) = lua {
        let args = lua.pack_multi((window, pane, line))?;

        if let Err(err) = config::lua::emit_event(lua.as_ref().clone(), (name.clone(), args)).await
        {
            log::error!("while processing {} event: {:#}", name, err);
        }
    }

    Ok(())
}

/// Resolve the pre-filled title shown when opening the tab rename prompt:
/// use the tab's explicit title when set, otherwise fall back to its active
/// pane's current title.
pub(crate) fn resolve_initial_rename_title(
    explicit_tab_title: &str,
    active_pane_title: Option<&str>,
) -> String {
    if !explicit_tab_title.is_empty() {
        explicit_tab_title.to_string()
    } else {
        active_pane_title.unwrap_or_default().to_string()
    }
}

/// Apply the result of the native tab rename prompt directly to `tab` without
/// requiring Lua.
///
/// - `Some(non_empty)` sets the explicit tab title.
/// - `Some("")` clears the explicit tab title so the tab reverts to its
///   automatic active-pane title.
/// - `None` (cancelled via Esc / Ctrl+C) leaves the tab title unchanged.
pub(crate) fn apply_rename_tab_title(tab: &Tab, new_title: Option<&str>) -> bool {
    let Some(title) = new_title else {
        return false;
    };
    tab.set_title(title);
    true
}

fn apply_rename_tab_for_mux(mux: &Mux, tab_id: TabId, line: Option<String>) -> bool {
    let Some(new_title) = line else {
        return false;
    };
    let Some(tab) = mux.get_tab(tab_id) else {
        return false;
    };
    apply_rename_tab_title(&tab, Some(&new_title))
}

fn is_modifier_only_key(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::Shift
            | KeyCode::LeftShift
            | KeyCode::RightShift
            | KeyCode::Control
            | KeyCode::LeftControl
            | KeyCode::RightControl
            | KeyCode::Alt
            | KeyCode::LeftAlt
            | KeyCode::RightAlt
            | KeyCode::Super
            | KeyCode::Hyper
            | KeyCode::Meta
            | KeyCode::CapsLock
    )
}

struct RenameTabPromptHost {
    history: BasicHistory,
    initial_selected: bool,
}

impl RenameTabPromptHost {
    fn new(initial_selected: bool) -> Self {
        Self {
            history: BasicHistory::default(),
            initial_selected,
        }
    }
}

impl LineEditorHost for RenameTabPromptHost {
    fn history(&mut self) -> &mut dyn History {
        &mut self.history
    }

    fn highlight_line(&self, line: &str, cursor_position: usize) -> (Vec<OutputElement>, usize) {
        let mut prefix_end = cursor_position.min(line.len());
        while !line.is_char_boundary(prefix_end) {
            prefix_end -= 1;
        }
        let cursor_x_pos =
            termwiz::cell::unicode_column_width(line.get(..prefix_end).unwrap_or(""), None);
        if self.initial_selected && !line.is_empty() {
            (
                vec![
                    OutputElement::Attribute(AttributeChange::Reverse(true)),
                    OutputElement::Text(line.to_owned()),
                    OutputElement::Attribute(AttributeChange::Reverse(false)),
                ],
                cursor_x_pos,
            )
        } else {
            (vec![OutputElement::Text(line.to_owned())], cursor_x_pos)
        }
    }

    fn resolve_action(
        &mut self,
        event: &InputEvent,
        editor: &mut LineEditor<'_>,
    ) -> Option<Action> {
        match event {
            InputEvent::Key(KeyEvent {
                key: KeyCode::Escape,
                ..
            }) => {
                self.initial_selected = false;
                return Some(Action::Cancel);
            }
            InputEvent::Key(KeyEvent {
                key: KeyCode::Char('c' | 'C'),
                modifiers,
            }) if *modifiers == Modifiers::CTRL => {
                self.initial_selected = false;
                return Some(Action::Cancel);
            }
            InputEvent::Key(KeyEvent {
                key: KeyCode::Char('u' | 'U'),
                modifiers,
            }) if *modifiers == Modifiers::CTRL => {
                self.initial_selected = false;
                editor.set_line_and_cursor("", 0);
                return Some(Action::NoAction);
            }
            InputEvent::Key(KeyEvent { key, .. }) if is_modifier_only_key(*key) => {
                return None;
            }
            InputEvent::Key(KeyEvent {
                key: KeyCode::Enter,
                ..
            }) => {
                self.initial_selected = false;
                return None;
            }
            InputEvent::Key(KeyEvent {
                key: KeyCode::Char('j' | 'J' | 'm' | 'M'),
                modifiers,
            }) if *modifiers == Modifiers::CTRL => {
                self.initial_selected = false;
                return None;
            }
            _ => {}
        }

        if !self.initial_selected {
            return None;
        }

        match event {
            InputEvent::Key(KeyEvent {
                key: KeyCode::Char(c),
                modifiers,
            }) if *modifiers == Modifiers::NONE || *modifiers == Modifiers::SHIFT => {
                self.initial_selected = false;
                editor.set_line_and_cursor("", 0);
                Some(Action::InsertChar(1, *c))
            }
            InputEvent::Paste(text) => {
                self.initial_selected = false;
                editor.set_line_and_cursor("", 0);
                Some(Action::InsertText(1, text.clone()))
            }
            InputEvent::Key(KeyEvent {
                key: KeyCode::Backspace | KeyCode::Delete,
                modifiers,
            }) if *modifiers == Modifiers::NONE => {
                self.initial_selected = false;
                editor.set_line_and_cursor("", 0);
                Some(Action::NoAction)
            }
            InputEvent::Key(KeyEvent {
                key: KeyCode::Char('h' | 'H'),
                modifiers,
            }) if *modifiers == Modifiers::CTRL => {
                self.initial_selected = false;
                editor.set_line_and_cursor("", 0);
                Some(Action::NoAction)
            }
            InputEvent::Key(_) => {
                self.initial_selected = false;
                None
            }
            // Ignore mouse release / resize / wake events so releasing the
            // double-click button does not prematurely clear initial selection.
            _ => None,
        }
    }
}

fn read_rename_tab_input(
    term: &mut dyn Terminal,
    initial_title: &str,
) -> anyhow::Result<Option<String>> {
    term.render(&[Change::Text(
        "Rename tab (Enter to confirm, Esc to cancel, empty to reset to automatic title)\r\n"
            .to_string(),
    )])?;

    let mut host = RenameTabPromptHost::new(!initial_title.is_empty());
    let mut editor = LineEditor::new(term);
    editor.set_prompt("Tab title: ");
    let initial_value = (!initial_title.is_empty()).then_some(initial_title);
    Ok(editor.read_line_with_optional_initial_value(&mut host, initial_value)?)
}

pub fn show_rename_tab_overlay(
    mut term: TermWizTerminal,
    tab_id: TabId,
    initial_title: String,
) -> anyhow::Result<()> {
    term.no_grab_mouse_in_raw_mode();
    let line = read_rename_tab_input(&mut term, &initial_title)?;
    let Some(new_title) = line else {
        return Ok(());
    };

    let estimated_bytes =
        super::OVERLAY_MAIN_THREAD_ESTIMATED_BYTES.saturating_add(new_title.len());
    super::reserve_overlay_main_thread(
        promise::spawn::MainThreadServiceClass::Input,
        estimated_bytes,
        "rename tab action",
    )?
    .spawn(async move {
        if let Some(mux) = Mux::try_get() {
            apply_rename_tab_for_mux(&mux, tab_id, Some(new_title));
        }
        anyhow::Result::<()>::Ok(())
    })
    .detach();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::Duration;
    use termwiz::input::{MouseButtons, MouseEvent};
    use termwiz::terminal::{ScreenSize, TerminalWaker};

    #[derive(Default)]
    struct ScriptedPromptTerminal {
        input: VecDeque<InputEvent>,
        rendered: Vec<Change>,
    }

    impl ScriptedPromptTerminal {
        fn with_events(events: impl IntoIterator<Item = InputEvent>) -> Self {
            Self {
                input: events.into_iter().collect(),
                rendered: Vec::new(),
            }
        }
    }

    impl Terminal for ScriptedPromptTerminal {
        fn set_raw_mode(&mut self) -> termwiz::Result<()> {
            Ok(())
        }

        fn set_cooked_mode(&mut self) -> termwiz::Result<()> {
            Ok(())
        }

        fn enter_alternate_screen(&mut self) -> termwiz::Result<()> {
            Ok(())
        }

        fn exit_alternate_screen(&mut self) -> termwiz::Result<()> {
            Ok(())
        }

        fn get_screen_size(&mut self) -> termwiz::Result<ScreenSize> {
            Ok(ScreenSize {
                rows: 24,
                cols: 80,
                xpixel: 0,
                ypixel: 0,
            })
        }

        fn set_screen_size(&mut self, _size: ScreenSize) -> termwiz::Result<()> {
            Ok(())
        }

        fn render(&mut self, changes: &[Change]) -> termwiz::Result<()> {
            self.rendered.extend(changes.iter().cloned());
            Ok(())
        }

        fn flush(&mut self) -> termwiz::Result<()> {
            Ok(())
        }

        fn poll_input(&mut self, _wait: Option<Duration>) -> termwiz::Result<Option<InputEvent>> {
            Ok(self.input.pop_front())
        }

        fn waker(&self) -> TerminalWaker {
            TerminalWaker::noop()
        }
    }

    fn key(code: KeyCode) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: code,
            modifiers: Modifiers::NONE,
        })
    }

    fn key_mods(code: KeyCode, modifiers: Modifiers) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: code,
            modifiers,
        })
    }

    #[test]
    fn resolve_initial_rename_title_prefers_explicit_then_active_pane() {
        assert_eq!(
            resolve_initial_rename_title("billing-refactor", Some("zsh")),
            "billing-refactor"
        );
        assert_eq!(resolve_initial_rename_title("", Some("zsh")), "zsh");
        assert_eq!(resolve_initial_rename_title("", None), "");
    }

    #[test]
    fn apply_rename_tab_title_sets_clears_and_preserves_on_cancel() {
        let mux = Arc::new(Mux::new(None));
        let tab = Arc::new(Tab::new(&Default::default()));
        mux.add_tab_no_panes(&tab).expect("register tab");
        assert_eq!(tab.get_title(), "");

        // Non-empty confirmation sets custom title.
        assert!(apply_rename_tab_for_mux(
            &mux,
            tab.tab_id(),
            Some("billing-refactor".to_string())
        ));
        assert_eq!(tab.get_title(), "billing-refactor");

        // Esc / cancel (None) leaves title untouched.
        assert!(!apply_rename_tab_for_mux(&mux, tab.tab_id(), None));
        assert_eq!(tab.get_title(), "billing-refactor");

        // Enter on empty input clears explicit title back to automatic.
        assert!(apply_rename_tab_for_mux(
            &mux,
            tab.tab_id(),
            Some(String::new())
        ));
        assert_eq!(tab.get_title(), "");

        // Missing tab id fails cleanly without panicking.
        assert!(!apply_rename_tab_for_mux(
            &mux,
            tab.tab_id().saturating_add(999),
            Some("ghost".to_string())
        ));
    }

    #[test]
    fn rename_prompt_typing_replaces_selected_initial_title_even_after_mouse_release() {
        let mut term = ScriptedPromptTerminal::with_events([
            // Releasing the double-click mouse button or pressing Shift must
            // not clear the pre-selected initial title.
            InputEvent::Mouse(MouseEvent {
                x: 4,
                y: 0,
                mouse_buttons: MouseButtons::NONE,
                modifiers: Modifiers::NONE,
            }),
            key(KeyCode::LeftShift),
            key_mods(KeyCode::Char('D'), Modifiers::SHIFT),
            key(KeyCode::Char('e')),
            key(KeyCode::Char('p')),
            key(KeyCode::Char('l')),
            key(KeyCode::Char('o')),
            key(KeyCode::Char('y')),
            key(KeyCode::Enter),
        ]);

        let result = read_rename_tab_input(&mut term, "old-title").expect("read input");
        assert_eq!(result.as_deref(), Some("Deploy"));
        // Initial render highlighted the pre-filled title with reverse video.
        assert!(
            term.rendered
                .iter()
                .any(|change| matches!(change, Change::Attribute(AttributeChange::Reverse(true)))),
            "initial pre-filled title should render selected"
        );
    }

    #[test]
    fn rename_prompt_escape_cancels_even_with_prefilled_nonempty_title() {
        let mut term = ScriptedPromptTerminal::with_events([key(KeyCode::Escape)]);
        let result = read_rename_tab_input(&mut term, "existing-title").expect("read input");
        assert_eq!(result, None);
    }

    #[test]
    fn rename_prompt_backspace_then_enter_clears_selected_title_to_empty() {
        let mut term =
            ScriptedPromptTerminal::with_events([key(KeyCode::Backspace), key(KeyCode::Enter)]);
        let result = read_rename_tab_input(&mut term, "custom-title").expect("read input");
        assert_eq!(result.as_deref(), Some(""));
    }

    #[test]
    fn rename_prompt_arrow_deselects_for_in_place_editing_and_ctrl_u_clears() {
        let mut edit_term = ScriptedPromptTerminal::with_events([
            key(KeyCode::RightArrow),
            key(KeyCode::Char('-')),
            key(KeyCode::Char('2')),
            key(KeyCode::Enter),
        ]);
        let edited = read_rename_tab_input(&mut edit_term, "codex").expect("edit in place");
        assert_eq!(edited.as_deref(), Some("codex-2"));

        let mut clear_term = ScriptedPromptTerminal::with_events([
            key(KeyCode::RightArrow),
            key_mods(KeyCode::Char('u'), Modifiers::CTRL),
            key(KeyCode::Enter),
        ]);
        let cleared = read_rename_tab_input(&mut clear_term, "codex").expect("ctrl-u clear");
        assert_eq!(cleared.as_deref(), Some(""));
    }
}
