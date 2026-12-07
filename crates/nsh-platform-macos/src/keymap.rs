//! The app's keyboard shortcuts (`nsh/keymap`): the table the engine
//! mounts ([`MountItem::Keymap`](nsh_core::MountItem::Keymap)) and the
//! match of every key against it on the spot.
//!
//! The key is seen before AppKit dispatches it by [`crate::keyboard`]'s
//! monitor, which runs this match first: before menus' key equivalents
//! (which is why the keystrokes of Quit, Hide, Minimize and Full Screen
//! cannot be bound: `Keystroke::reserved`; the dev host's Cmd+R is left
//! alone), before the field editor's key bindings and before the root's
//! own keys (going back, scrolling). A key that fires a binding is
//! consumed (no beep, nothing typed) and reported to JS with the root's
//! `KeyCommand` event; JS runs the handler afterwards. Other keys go on as
//! if there were no table.
//!
//! A surface takes the keys of its window while the keyboard focus is in
//! it (its root, one of its views, a field or hosted view inside it), or
//! nowhere (the window itself).

use std::{cell::RefCell, rc::Rc, sync::Arc};

use nsh_core::{
    EventKind, EventPayload, PayloadValue, ROOT_ID,
    desktop::MenuRole,
    keymap::{Key, Keymap, Keystroke, Modifiers},
    platform::Os,
};
use objc2::{MainThreadMarker, ProtocolType, msg_send, runtime::Sel, sel};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSMenu, NSTextInputClient, NSView, NSWindow,
};
use objc2_foundation::NSObjectProtocol;

use crate::surface::Surface;

/// A surface's table of bindings.
#[derive(Default)]
pub(crate) struct KeymapState {
    table: RefCell<Option<Arc<Keymap>>>,
}

/// `MountItem::Keymap`: replaces the surface's table.
pub(crate) fn set(surface: &Surface, keymap: Arc<Keymap>) {
    let state = &surface.keymap;
    if keymap.is_empty() {
        clear(surface);
        return;
    }
    *state.table.borrow_mut() = Some(keymap);
}

/// Drops the table (the app stopped).
pub(crate) fn clear(surface: &Surface) {
    surface.keymap.table.borrow_mut().take();
}

/// What the monitor does with key-down `event`, for a key given to a
/// window that is not the key window (`nsh test`'s, whose events the
/// application's monitors do not see because the window is handed them
/// directly): whether a binding consumed it (then the window must not get
/// it; a binding passing it through is reported and the window gets it).
#[cfg(feature = "dev")]
pub(crate) fn fires(surface: &Rc<Surface>, event: &NSEvent) -> bool {
    pressed(surface, event)
}

/// Whether key-down `event` is consumed by one of the surface's bindings.
/// A binding it fires is reported to JS, one passing the key through
/// ([`nsh_core::keymap::KeyMatch::Notify`]) without consuming it. Runs in
/// [`crate::keyboard`]'s monitor, before the raw key and the menus.
pub(crate) fn pressed(surface: &Rc<Surface>, event: &NSEvent) -> bool {
    let Some(table) = surface.keymap.table.borrow().clone() else {
        return false;
    };
    // The monitor sees the key before any view: the window it is in (the
    // main one or a window of the app's own) is the one picked in.
    let Some(window) = event.window(surface.mtm) else {
        return false;
    };
    let Some(root) = crate::window::root_in(surface, &window) else {
        return false;
    };
    // Before a binding acts: the focus it moves shows (`focus-visible:`).
    surface.control(|c| c.set_input_modality(nsh_core::platform::InputModality::Keyboard));
    // Return and Space on a focused control fire only the focus' own
    // bindings; else the control takes them (`input::key`).
    let control = || crate::input::control_activation_target(surface, event).is_some();
    let Some((window_root, focus)) = focus_in(surface, &window, root, control) else {
        return false;
    };
    let Some(keystroke) = keystroke(event) else {
        return false;
    };
    // The dev host's Cmd+R reloads, whatever the app binds.
    if cfg!(feature = "dev") && keystroke.reloads(Os::MacOs) {
        return false;
    }
    let found = table.find_with(window_root, keystroke, focus, event.isARepeat());
    // When a consuming Edit menu shortcut fires in one of our text views and
    // the main menu carries that key equivalent, let AppKit dispatch it through
    // the menu bar so the Edit menu highlights as Command+V does; the text
    // view's action routes back into `menu_command`.
    if matches!(found, nsh_core::keymap::KeyMatch::Fire(_))
        && edit_menu_handles(surface.mtm, &window, keystroke)
    {
        return false;
    }
    if let Some(id) = found.fired() {
        surface.event(
            ROOT_ID,
            EventKind::KeyCommand,
            EventPayload::Value(PayloadValue::Number(id as f64)),
        );
    }
    found.consumed()
}

/// The Edit menu action and key equivalent that our text views route back
/// through [`menu_command`].
fn edit_menu_shortcut(keystroke: Keystroke) -> Option<(Sel, &'static str)> {
    let m = keystroke.modifiers;
    if !m.cmd || m.ctrl || m.alt || m.shift {
        return None;
    }
    match keystroke.key {
        Key::Char('c') => Some((sel!(copy:), "c")),
        Key::Char('x') => Some((sel!(cut:), "x")),
        Key::Char('a') => Some((sel!(selectAll:), "a")),
        _ => None,
    }
}

/// Whether AppKit's main menu can dispatch `keystroke` to `window`'s focused
/// text view so the Edit menu flashes on the menu bar.
fn edit_menu_handles(mtm: MainThreadMarker, window: &NSWindow, keystroke: Keystroke) -> bool {
    let Some((action, key)) = edit_menu_shortcut(keystroke) else {
        return false;
    };
    if !window.isKeyWindow() {
        return false;
    }
    if !window
        .firstResponder()
        .is_some_and(|r| crate::text_input::is_text_view(&r))
    {
        return false;
    }
    let Some(menu) = NSApplication::sharedApplication(mtm).mainMenu() else {
        return false;
    };
    has_menu_shortcut(&menu, action, key, NSEventModifierFlags::Command)
}

/// Whether `menu` (or a submenu) has an item with `action`, `key` and `mask`.
fn has_menu_shortcut(menu: &NSMenu, action: Sel, key: &str, mask: NSEventModifierFlags) -> bool {
    for item in menu.itemArray() {
        if !item.isHidden()
            && item.action() == Some(action)
            && item.keyEquivalent().to_string() == key
            && item.keyEquivalentModifierMask() == mask
        {
            return true;
        }
        if let Some(sub) = item.submenu()
            && has_menu_shortcut(&sub, action, key, mask)
        {
            return true;
        }
    }
    false
}

/// Whether a consuming binding of `role`'s standard shortcut matches where
/// the keyboard focus is in `window`, reporting it when `run` is true.
///
/// Pass-through bindings (`KeyMatch::Notify`) do not claim the menu command:
/// e.g. `RichEditor` lets Command+C pass through when its selection is empty
/// so Copy falls through to text selected around it, or stays disabled.
pub(crate) fn menu_command(
    surface: &Rc<Surface>,
    window: &NSWindow,
    role: MenuRole,
    run: bool,
) -> bool {
    let Some(table) = surface.keymap.table.borrow().clone() else {
        return false;
    };
    let Some(stroke) = menu_keystroke(role) else {
        return false;
    };
    let Some(root) = crate::window::root_in(surface, window) else {
        return false;
    };
    let Some((window_root, focus)) = focus_in(surface, window, root, || false) else {
        return false;
    };
    let found = table.find_with(window_root, stroke, focus, false);
    if !found.consumed() {
        return false;
    }
    if run && let Some(id) = found.fired() {
        surface.event(
            ROOT_ID,
            EventKind::KeyCommand,
            EventPayload::Value(PayloadValue::Number(id as f64)),
        );
    }
    true
}

/// The keystroke of a menu role's standard shortcut on macOS.
fn menu_keystroke(role: MenuRole) -> Option<Keystroke> {
    let shortcut = role.shortcut(true)?;
    let nsh_core::desktop::Key::Char(c) = shortcut.key else {
        return None;
    };
    Some(Keystroke {
        modifiers: Modifiers {
            ctrl: shortcut.ctrl,
            alt: shortcut.alt,
            shift: shortcut.shift,
            cmd: shortcut.meta,
            alt_graph: false,
        },
        key: Key::Char(c),
    })
}

/// The window root and focus state for matching bindings in `window`.
fn focus_in(
    surface: &Rc<Surface>,
    window: &NSWindow,
    root: crate::view::NshView,
    control: impl FnOnce() -> bool,
) -> Option<(nsh_core::NodeId, nsh_core::keymap::KeyFocus)> {
    let own = root.ns() != surface.root.ns();
    let window_root = root.id();
    if crate::window::blocked(surface, own.then_some(&root)) {
        return None;
    }
    crate::input::enter(surface, own.then_some(root));
    let editing = editing(surface, window)?;
    if composing(window) {
        return None;
    }
    let mut focus = nsh_core::keymap::KeyFocus::default();
    focus.editing = editing;
    focus.control = control();
    focus.covered = crate::input::focus_covered(surface);
    Some((window_root, focus))
}

/// Whether an input method is composing in the focused input client (it has
/// marked text: pinyin, kana). Every key is then the input method's:
/// Backspace deletes a letter of the composition, Return and Space
/// commit it, arrows move through its candidates. A binding taking one
/// first would leave the composition stuck.
fn composing(window: &NSWindow) -> bool {
    window.firstResponder().is_some_and(|responder| {
        // Hosted inputs can implement the text input protocol without
        // inheriting from NSTextView (a terminal, for example).
        if !responder.conformsToProtocol(
            <dyn NSTextInputClient>::protocol().expect("AppKit's text input protocol"),
        ) {
            return false;
        }
        // SAFETY: The responder conforms to NSTextInputClient, whose required
        // hasMarkedText method is called on the main thread.
        unsafe { msg_send![&*responder, hasMarkedText] }
    })
}

/// Where the keyboard focus is: `Some(true)` in a text input or hosted
/// view of the surface (an AppKit view of its own), `Some(false)` on one
/// of nsh's views or nowhere, `None` in another surface's views.
fn editing(surface: &Surface, window: &NSWindow) -> Option<bool> {
    let Some(responder) = window.firstResponder() else {
        return Some(false);
    };
    // The window itself: nothing has the focus.
    let Some(view) = responder.downcast_ref::<NSView>() else {
        return Some(false);
    };
    let root = crate::input::event_root(surface);
    let root = root.ns();
    if !view.isDescendantOf(root) {
        return None;
    }
    Some(!crate::view::is_ours(view))
}

/// The keystroke of `event`, by its key on the US layout: the shortcut
/// vocabulary [`crate::keyboard`] matches capture rules with too.
pub(crate) fn keystroke(event: &NSEvent) -> Option<Keystroke> {
    let flags = event.modifierFlags();
    let modifiers = Modifiers {
        ctrl: flags.contains(NSEventModifierFlags::Control),
        alt: flags.contains(NSEventModifierFlags::Option),
        shift: flags.contains(NSEventModifierFlags::Shift),
        cmd: flags.contains(NSEventModifierFlags::Command),
        alt_graph: false,
    };
    // The virtual key codes (`kVK_*`) of keys that type no character.
    let code = event.keyCode();
    let key = match code {
        53 => Key::Escape,
        36 | 76 => Key::Enter,
        48 => Key::Tab,
        49 => Key::Char(' '),
        51 => Key::Backspace,
        117 => Key::Delete,
        // Help, where PC keyboards have Insert.
        114 => Key::Insert,
        123 => Key::Left,
        124 => Key::Right,
        125 => Key::Down,
        126 => Key::Up,
        115 => Key::Home,
        119 => Key::End,
        116 => Key::PageUp,
        121 => Key::PageDown,
        _ => match function_key(code) {
            Some(n) => Key::F(n),
            None => Key::Char(character(event, modifiers)?),
        },
    };
    Some(Keystroke { modifiers, key })
}

/// Whether `event` is the dev host's reload (Cmd+R): the raw keys leave it
/// to the reload monitor, as the keymap does.
pub(crate) fn reloads(event: &NSEvent) -> bool {
    keystroke(event).is_some_and(|keystroke| keystroke.reloads(Os::MacOs))
}

/// The character `event`'s key types without modifiers (Shift included:
/// Shift+/ is `shift+/`), in lower case; on a layout that types no ASCII
/// there, the US layout's character of the key, as menus match it. With
/// Command or Control, a number row key is its US digit, as menus match it
/// too: Czech types `+` on the 1 key and AZERTY `&` (#3859).
fn character(event: &NSEvent, modifiers: Modifiers) -> Option<char> {
    if let Some(digit) = shortcut_digit(event.keyCode(), modifiers) {
        return Some(digit);
    }
    let shift = modifiers.shift;
    // A letter is the same key with Shift or without: the event's own
    // letter, as without Shift. Applying no modifiers translates the key
    // code again through the current layout, which for a key code from
    // another layout (QWERTZ swaps Z and Y) is another letter.
    if let Some(c) = event
        .charactersIgnoringModifiers()
        .and_then(|s| letter(&s.to_string()))
    {
        return Some(c);
    }
    let typed = if shift {
        event.charactersByApplyingModifiers(NSEventModifierFlags::empty())
    } else {
        event.charactersIgnoringModifiers()
    };
    match typed.and_then(|s| s.to_string().chars().next()) {
        Some(c) if c.is_ascii_graphic() => Some(c.to_ascii_lowercase()),
        _ => crate::input::us_key(event.keyCode()),
    }
}

/// The US digit of the number row key `code` when `modifiers` make the key
/// a shortcut (Command or Control): none for another key or without them.
fn shortcut_digit(code: u16, modifiers: Modifiers) -> Option<char> {
    if !(modifiers.cmd || modifiers.ctrl) {
        return None;
    }
    crate::input::us_key(code).filter(char::is_ascii_digit)
}

/// The letter, in lower case, that `typed` (an event's characters) starts
/// with: none for any other character.
fn letter(typed: &str) -> Option<char> {
    typed
        .chars()
        .next()
        .filter(char::is_ascii_alphabetic)
        .map(|c| c.to_ascii_lowercase())
}

/// The virtual key codes of F1 to F20.
const FUNCTION_KEYS: [u16; 20] = [
    122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111, 105, 107, 113, 106, 64, 79, 80, 90,
];

/// F1 to F20, by virtual key code.
pub(crate) fn function_key(code: u16) -> Option<u8> {
    FUNCTION_KEYS
        .iter()
        .position(|&k| k == code)
        .map(|i| i as u8 + 1)
}

/// The virtual key code of F`n` (macOS's keyboards end at F20).
pub(crate) fn function_key_code(n: u8) -> Option<u16> {
    FUNCTION_KEYS.get(usize::from(n).checked_sub(1)?).copied()
}

#[cfg(test)]
mod tests {
    #[test]
    fn menu_role_keystrokes_match_parsed_bindings() {
        use nsh_core::{desktop::MenuRole, keymap::Keystroke, platform::Os};
        for (role, keys) in [
            (MenuRole::Copy, "mod+c"),
            (MenuRole::Cut, "mod+x"),
            (MenuRole::Paste, "mod+v"),
            (MenuRole::SelectAll, "mod+a"),
            (MenuRole::Undo, "mod+z"),
            (MenuRole::Redo, "mod+shift+z"),
        ] {
            let bound = Keystroke::parse(keys, Os::MacOs).unwrap();
            assert_eq!(super::menu_keystroke(role), Some(bound), "{role:?}");
        }
        assert_eq!(super::menu_keystroke(MenuRole::About), None);
    }

    #[test]
    fn edit_menu_shortcuts_match_only_plain_command_copy_cut_select_all() {
        use nsh_core::{keymap::Keystroke, platform::Os};
        use objc2::sel;

        let parse = |s| Keystroke::parse(s, Os::MacOs).unwrap();
        assert_eq!(
            super::edit_menu_shortcut(parse("cmd+c")),
            Some((sel!(copy:), "c"))
        );
        assert_eq!(
            super::edit_menu_shortcut(parse("cmd+x")),
            Some((sel!(cut:), "x"))
        );
        assert_eq!(
            super::edit_menu_shortcut(parse("cmd+a")),
            Some((sel!(selectAll:), "a"))
        );
        assert_eq!(super::edit_menu_shortcut(parse("cmd+v")), None);
        assert_eq!(super::edit_menu_shortcut(parse("cmd+shift+c")), None);
        assert_eq!(super::edit_menu_shortcut(parse("ctrl+c")), None);
    }

    #[test]
    fn function_keys() {
        assert_eq!(super::function_key(122), Some(1));
        assert_eq!(super::function_key(96), Some(5));
        assert_eq!(super::function_key(90), Some(20));
        assert_eq!(super::function_key(0), None);
        assert_eq!(super::function_key_code(1), Some(122));
        assert_eq!(super::function_key_code(20), Some(90));
        assert_eq!(super::function_key_code(0), None);
        assert_eq!(super::function_key_code(21), None);
    }

    /// A key event's letter is its own, with Shift as without: not the
    /// letter its key code types on the current layout (QWERTZ's Z is the
    /// US layout's Y, #3245).
    #[test]
    fn a_letter_is_the_events_own_with_shift() {
        assert_eq!(super::letter("Z"), Some('z'));
        assert_eq!(super::letter("z"), Some('z'));
        assert_eq!(super::letter("Y"), Some('y'));
        // Not a letter: the key's character without Shift decides.
        assert_eq!(super::letter("?"), None);
        assert_eq!(super::letter("1"), None);
        assert_eq!(super::letter("é"), None);
        assert_eq!(super::letter(""), None);
    }

    /// With Command or Control, a number row key is its US digit whatever
    /// the layout types there (Czech `+` on 1, #3859); without them, the
    /// layout's own character decides.
    #[test]
    fn a_number_row_shortcut_is_its_us_digit() {
        use nsh_core::keymap::Modifiers;
        let cmd = Modifiers {
            cmd: true,
            ..Modifiers::default()
        };
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        let cmd_shift = Modifiers { shift: true, ..cmd };
        // kVK_ANSI_1, kVK_ANSI_2, kVK_ANSI_0.
        assert_eq!(super::shortcut_digit(18, cmd), Some('1'));
        assert_eq!(super::shortcut_digit(19, ctrl), Some('2'));
        assert_eq!(super::shortcut_digit(29, cmd_shift), Some('0'));
        // Not the number row: kVK_ANSI_A, kVK_ANSI_Equal.
        assert_eq!(super::shortcut_digit(0, cmd), None);
        assert_eq!(super::shortcut_digit(24, cmd), None);
        // No shortcut modifier.
        assert_eq!(super::shortcut_digit(18, Modifiers::default()), None);
        let alt_shift = Modifiers {
            alt: true,
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(super::shortcut_digit(18, alt_shift), None);
    }
}
