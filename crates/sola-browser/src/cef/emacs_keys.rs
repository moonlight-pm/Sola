//! Emacs-style cursor movement and kill-to-end-of-line inside editable web fields.
//!
//! Linux Chromium does not bind macOS / Emacs `Ctrl+A/E/F/B/N/P/K` shortcuts by
//! default (`Ctrl+A` selects all; the others have no editing action). When a
//! page's focused element is editable (`CefKeyEvent::focus_on_editable_field`),
//! `BrowserKeyboardHandler::on_pre_key_event` intercepts those 7 pure-Control
//! chords and re-dispatches them through Chromium's DevTools `Input.dispatchKeyEvent`
//! with Blink `commands` attached (`RenderWidgetHostImpl::ForwardKeyboardEventWithCommands`).
//!
//! Why this path instead of translating to `Home`/`End`/arrows before JS:
//! - The page still receives the real `keydown` (`ctrlKey: true`, `key: 'k'`, …).
//!   Web apps that own those chords inside a hidden `<textarea>` (e.g. `xterm.js`,
//!   Monaco, CodeMirror, or custom autocomplete popups) call `preventDefault()`
//!   and keep working normally.
//! - If the page does not `preventDefault()`, Blink executes the attached
//!   `EditorCommand` (`WebFrameWidgetImpl::HandleCurrentKeyboardEvent`) *before*
//!   its Linux fallback (`HandleEditingKeyboardEvent`), so `Ctrl+A` moves to the
//!   beginning of the line instead of selecting all, and `<input>`, `<textarea>`,
//!   `contenteditable`, Shadow DOM, and iframes (including OOPIFs) all get native
//!   selection/undo/`beforeinput`/`input` behavior.
//! - Omitting `nativeVirtualKeyCode` in the CDP payload causes Chromium's
//!   `InputHandler::DispatchKeyEvent` to set `skip_if_unhandled = true`, which
//!   skips `PreHandleKeyboardEvent` and guarantees zero re-entry.

use cef::sys::cef_event_flags_t as F;
use cef::{ImplBrowserHost, ImplDictionaryValue, ImplListValue};

/// Chord-forming modifier flags. Non-chord flags (`NUM_LOCK_ON`, `CAPS_LOCK_ON`,
/// `IS_REPEAT`, `IS_LEFT`/`IS_RIGHT`, mouse buttons) are masked out so NumLock
/// (on at session start in Sola) and key repeat never block Emacs chords.
const CHORD_MODIFIER_MASK: u32 = F::EVENTFLAG_CONTROL_DOWN.0
    | F::EVENTFLAG_SHIFT_DOWN.0
    | F::EVENTFLAG_ALT_DOWN.0
    | F::EVENTFLAG_COMMAND_DOWN.0
    | F::EVENTFLAG_ALTGR_DOWN.0;

/// One Emacs editing binding mapped to its Blink `EditorCommand`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmacsBinding {
    pub vk: u32,
    /// XKB (`evdev + 8`) keycode so CEF OSR's `GetLegacyUiKeyEvent` resolves a
    /// distinct `ui::DomCode` instead of `DomCode::NONE`. Keeping it distinct
    /// from `0` stops Chromium's `RenderWidgetHostImpl::suppressed_keys_` from
    /// colliding with `Control`'s `KEYUP` (which has `native_key_code == 0`).
    pub xkb_keycode: i32,
    pub dom_key: &'static str,
    pub dom_code: &'static str,
    pub command: &'static str,
}

const BINDINGS: [EmacsBinding; 7] = [
    EmacsBinding {
        vk: b'A' as u32,
        xkb_keycode: 0x26, // evdev KEY_A (0x1e) + 8 -> DomCode::US_A
        dom_key: "a",
        dom_code: "KeyA",
        command: "MoveToBeginningOfParagraph",
    },
    EmacsBinding {
        vk: b'E' as u32,
        xkb_keycode: 0x1a, // evdev KEY_E (0x12) + 8 -> DomCode::US_E
        dom_key: "e",
        dom_code: "KeyE",
        command: "MoveToEndOfParagraph",
    },
    EmacsBinding {
        vk: b'F' as u32,
        xkb_keycode: 0x29, // evdev KEY_F (0x21) + 8 -> DomCode::US_F
        dom_key: "f",
        dom_code: "KeyF",
        command: "MoveForward",
    },
    EmacsBinding {
        vk: b'B' as u32,
        xkb_keycode: 0x38, // evdev KEY_B (0x30) + 8 -> DomCode::US_B
        dom_key: "b",
        dom_code: "KeyB",
        command: "MoveBackward",
    },
    EmacsBinding {
        vk: b'N' as u32,
        xkb_keycode: 0x39, // evdev KEY_N (0x31) + 8 -> DomCode::US_N
        dom_key: "n",
        dom_code: "KeyN",
        command: "MoveDown",
    },
    EmacsBinding {
        vk: b'P' as u32,
        xkb_keycode: 0x21, // evdev KEY_P (0x19) + 8 -> DomCode::US_P
        dom_key: "p",
        dom_code: "KeyP",
        command: "MoveUp",
    },
    EmacsBinding {
        vk: b'K' as u32,
        xkb_keycode: 0x2d, // evdev KEY_K (0x25) + 8 -> DomCode::US_K
        dom_key: "k",
        dom_code: "KeyK",
        command: "DeleteToEndOfParagraph",
    },
];

/// Match a pure `Control+<letter>` chord against the supported Emacs bindings.
pub fn lookup(vk: u32, cef_modifiers: u32) -> Option<EmacsBinding> {
    if (cef_modifiers & CHORD_MODIFIER_MASK) != F::EVENTFLAG_CONTROL_DOWN.0 {
        return None;
    }
    by_vk(vk)
}

/// Look up a binding by Windows VK regardless of current modifiers (used on
/// `KEYUP`, where `Control` may already have been released before the letter).
pub fn by_vk(vk: u32) -> Option<EmacsBinding> {
    BINDINGS.iter().copied().find(|b| b.vk == vk)
}

/// Convert CEF `EVENTFLAG_*` modifiers into CDP `Input.dispatchKeyEvent`
/// modifier bits (`Alt = 1, Ctrl = 2, Meta = 4, Shift = 8`).
pub fn cef_modifiers_to_cdp(cef_modifiers: u32) -> i32 {
    let mut out = 0;
    if cef_modifiers & F::EVENTFLAG_ALT_DOWN.0 != 0 {
        out |= 1;
    }
    if cef_modifiers & F::EVENTFLAG_CONTROL_DOWN.0 != 0 {
        out |= 2;
    }
    if cef_modifiers & F::EVENTFLAG_COMMAND_DOWN.0 != 0 {
        out |= 4;
    }
    if cef_modifiers & F::EVENTFLAG_SHIFT_DOWN.0 != 0 {
        out |= 8;
    }
    out
}

/// Dispatch a `rawKeyDown` carrying Blink `commands` via CDP. Returns `true`
/// if CEF accepted the CDP method call.
pub fn dispatch_keydown(
    host: &cef::BrowserHost,
    binding: EmacsBinding,
    cef_modifiers: u32,
) -> bool {
    let Some(mut params) = cef::dictionary_value_create() else {
        return false;
    };
    let Some(mut commands) = cef::list_value_create() else {
        return false;
    };
    let cmd = cef::CefString::from(binding.command);
    if commands.set_string(0, Some(&cmd)) == 0 {
        return false;
    }

    set_str(&mut params, "type", "rawKeyDown");
    set_str(&mut params, "key", binding.dom_key);
    set_str(&mut params, "code", binding.dom_code);
    set_int(&mut params, "windowsVirtualKeyCode", binding.vk as i32);
    set_int(&mut params, "modifiers", cef_modifiers_to_cdp(cef_modifiers));
    if cef_modifiers & F::EVENTFLAG_IS_REPEAT.0 != 0 {
        set_bool(&mut params, "autoRepeat", true);
    }
    let k_commands = cef::CefString::from("commands");
    let _ = params.set_list(Some(&k_commands), Some(&mut commands));

    let method = cef::CefString::from("Input.dispatchKeyEvent");
    host.execute_dev_tools_method(0, Some(&method), Some(&mut params)) > 0
}

fn set_str(d: &mut cef::DictionaryValue, k: &str, v: &str) {
    let key = cef::CefString::from(k);
    let val = cef::CefString::from(v);
    let _ = d.set_string(Some(&key), Some(&val));
}

fn set_int(d: &mut cef::DictionaryValue, k: &str, v: i32) {
    let key = cef::CefString::from(k);
    let _ = d.set_int(Some(&key), v);
}

fn set_bool(d: &mut cef::DictionaryValue, k: &str, v: bool) {
    let key = cef::CefString::from(k);
    let _ = d.set_bool(Some(&key), v as _);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn maps_all_seven_emacs_bindings() {
        let ctrl = F::EVENTFLAG_CONTROL_DOWN.0;
        let cases = [
            (b'A' as u32, "a", "KeyA", "MoveToBeginningOfParagraph"),
            (b'E' as u32, "e", "KeyE", "MoveToEndOfParagraph"),
            (b'F' as u32, "f", "KeyF", "MoveForward"),
            (b'B' as u32, "b", "KeyB", "MoveBackward"),
            (b'N' as u32, "n", "KeyN", "MoveDown"),
            (b'P' as u32, "p", "KeyP", "MoveUp"),
            (b'K' as u32, "k", "KeyK", "DeleteToEndOfParagraph"),
        ];
        let mut xkb_codes = HashSet::new();
        for (vk, key, code, cmd) in cases {
            let b = lookup(vk, ctrl).expect("expected binding");
            assert_eq!(b.vk, vk);
            assert_eq!(b.dom_key, key);
            assert_eq!(b.dom_code, code);
            assert_eq!(b.command, cmd);
            assert!(b.xkb_keycode > 0, "xkb keycode must be non-zero");
            assert!(
                xkb_codes.insert(b.xkb_keycode),
                "xkb keycodes must be distinct"
            );
        }
    }

    #[test]
    fn ignores_non_chord_modifier_flags() {
        let mods = F::EVENTFLAG_CONTROL_DOWN.0
            | F::EVENTFLAG_NUM_LOCK_ON.0
            | F::EVENTFLAG_CAPS_LOCK_ON.0
            | F::EVENTFLAG_IS_REPEAT.0
            | F::EVENTFLAG_IS_LEFT.0
            | F::EVENTFLAG_LEFT_MOUSE_BUTTON.0;
        let b = lookup(b'K' as u32, mods).expect("NumLock/repeat must not block Ctrl+K");
        assert_eq!(b.command, "DeleteToEndOfParagraph");
    }

    #[test]
    fn rejects_extra_chord_modifiers_and_unmodified_keys() {
        let ctrl = F::EVENTFLAG_CONTROL_DOWN.0;
        for vk in [b'A', b'E', b'F', b'B', b'N', b'P', b'K'] {
            let vk = vk as u32;
            assert!(lookup(vk, 0).is_none());
            assert!(lookup(vk, ctrl | F::EVENTFLAG_SHIFT_DOWN.0).is_none());
            assert!(lookup(vk, ctrl | F::EVENTFLAG_ALT_DOWN.0).is_none());
            assert!(lookup(vk, ctrl | F::EVENTFLAG_COMMAND_DOWN.0).is_none());
            assert!(lookup(vk, ctrl | F::EVENTFLAG_ALTGR_DOWN.0).is_none());
            assert!(lookup(vk, F::EVENTFLAG_COMMAND_DOWN.0).is_none());
        }
    }

    #[test]
    fn leaves_other_ctrl_shortcuts_alone() {
        let ctrl = F::EVENTFLAG_CONTROL_DOWN.0;
        for vk in [b'C', b'D', b'H', b'L', b'R', b'T', b'U', b'V', b'W', b'X', b'Z'] {
            assert!(lookup(vk as u32, ctrl).is_none());
        }
    }

    #[test]
    fn by_vk_matches_without_ctrl_for_keyup_pairing() {
        assert_eq!(by_vk(b'A' as u32).unwrap().dom_code, "KeyA");
        assert_eq!(by_vk(b'K' as u32).unwrap().dom_code, "KeyK");
        assert!(by_vk(b'C' as u32).is_none());
    }

    #[test]
    fn cdp_modifier_bitmask_matches_protocol() {
        assert_eq!(cef_modifiers_to_cdp(0), 0);
        assert_eq!(cef_modifiers_to_cdp(F::EVENTFLAG_ALT_DOWN.0), 1);
        assert_eq!(cef_modifiers_to_cdp(F::EVENTFLAG_CONTROL_DOWN.0), 2);
        assert_eq!(cef_modifiers_to_cdp(F::EVENTFLAG_COMMAND_DOWN.0), 4);
        assert_eq!(cef_modifiers_to_cdp(F::EVENTFLAG_SHIFT_DOWN.0), 8);
        assert_eq!(
            cef_modifiers_to_cdp(
                F::EVENTFLAG_CONTROL_DOWN.0
                    | F::EVENTFLAG_NUM_LOCK_ON.0
                    | F::EVENTFLAG_IS_REPEAT.0
            ),
            2
        );
    }
}
