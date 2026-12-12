//! Triggers: the XDG shortcuts notation an app sends (`CTRL+ALT+a`, `LOGO+F5`) and the pair
//! `(keysym, modifiers)` that `xx-hotkey-v1` binds.
//!
//! The notation is the one of the freedesktop.org shortcuts specification: modifiers `CTRL`,
//! `ALT`, `SHIFT`, `NUM` and `LOGO` joined with `+`, then one key named like an xkbcommon keysym
//! (`xkb_keysym_from_name`). Differences that matter:
//!
//! - `NUM` and `CAPS` are lock modifiers. `xx-hotkey-v1` never matches on them, so they are
//!   accepted and dropped.
//! - `xx-hotkey-v1` wants the keysym unshifted and Shift in the mask. `CTRL+A` therefore means
//!   `CTRL+SHIFT+a`. Only ASCII and Latin-1 letters are folded: other scripts keep the keysym they
//!   were given.
//! - Pointer buttons have no notation here, so a button cannot be bound through this portal.

use std::fmt;

use xkbcommon::xkb;

/// The modifier bits of `xx_hotkey_manager_v1.modifiers`.
pub const SHIFT: u32 = 1;
pub const CTRL: u32 = 2;
pub const ALT: u32 = 4;
pub const SUPER: u32 = 8;

/// What `xx_hotkey_v1.set_key_trigger` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    /// Unshifted keysym, never 0.
    pub keysym: u32,
    pub mods: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TriggerError {
    Empty,
    /// `CTRL++a`, a trailing `+`, ...
    EmptyPart,
    UnknownModifier(String),
    UnknownKey(String),
}

impl fmt::Display for TriggerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty trigger"),
            Self::EmptyPart => write!(f, "empty part between `+`"),
            Self::UnknownModifier(m) => write!(f, "unknown modifier `{m}`"),
            Self::UnknownKey(k) => write!(f, "unknown key `{k}`"),
        }
    }
}

/// `a` for `A`, `agrave` for `Agrave`: the unshifted form of a letter keysym, `None` when `sym` is
/// not an upper-case ASCII or Latin-1 letter.
fn unshifted(sym: u32) -> Option<u32> {
    match sym {
        0x41..=0x5a | 0xc0..=0xd6 | 0xd8..=0xde => Some(sym + 0x20),
        _ => None,
    }
}

fn modifier_bit(name: &str) -> Result<Option<u32>, TriggerError> {
    Ok(match name.to_ascii_uppercase().as_str() {
        "CTRL" | "CONTROL" => Some(CTRL),
        "ALT" => Some(ALT),
        "SHIFT" => Some(SHIFT),
        "LOGO" | "SUPER" => Some(SUPER),
        // Locks: never part of a binding.
        "NUM" | "CAPS" => None,
        _ => return Err(TriggerError::UnknownModifier(name.to_string())),
    })
}

/// A trigger in the XDG notation as the pair `xx-hotkey-v1` binds.
pub fn parse(text: &str) -> Result<Spec, TriggerError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(TriggerError::Empty);
    }
    let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(TriggerError::EmptyPart);
    }
    let key = parts.pop().expect("split gives at least one part");

    let mut mods = 0;
    for part in parts {
        if let Some(bit) = modifier_bit(part)? {
            mods |= bit;
        }
    }

    // The name is case sensitive (`a` and `A` differ), the lenient lookup is the fallback for
    // `return` against `Return`.
    let mut sym = xkb::keysym_from_name(key, xkb::KEYSYM_NO_FLAGS).raw();
    if sym == 0 {
        sym = xkb::keysym_from_name(key, xkb::KEYSYM_CASE_INSENSITIVE).raw();
    }
    if sym == 0 {
        return Err(TriggerError::UnknownKey(key.to_string()));
    }
    if let Some(lower) = unshifted(sym) {
        sym = lower;
        mods |= SHIFT;
    }
    Ok(Spec { keysym: sym, mods })
}

/// The trigger as a person reads it: `Ctrl+Alt+Shift+Super+a`.
pub fn describe(spec: &Spec) -> String {
    let mut text = String::new();
    for (bit, name) in [
        (CTRL, "Ctrl"),
        (ALT, "Alt"),
        (SHIFT, "Shift"),
        (SUPER, "Super"),
    ] {
        if spec.mods & bit != 0 {
            text.push_str(name);
            text.push('+');
        }
    }
    text.push_str(&xkb::keysym_get_name(xkb::Keysym::new(spec.keysym)));
    text
}

/// A trigger written back in the XDG notation, the form the state file keeps.
pub fn to_xdg(spec: &Spec) -> String {
    let mut text = String::new();
    for (bit, name) in [
        (CTRL, "CTRL"),
        (ALT, "ALT"),
        (SHIFT, "SHIFT"),
        (SUPER, "LOGO"),
    ] {
        if spec.mods & bit != 0 {
            text.push_str(name);
            text.push('+');
        }
    }
    text.push_str(&xkb::keysym_get_name(xkb::Keysym::new(spec.keysym)));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: u32 = 0x61;
    const KEY_F5: u32 = 0xffc2;
    const KEY_RETURN: u32 = 0xff0d;

    #[test]
    fn a_key_with_modifiers() {
        assert_eq!(
            parse("CTRL+ALT+a"),
            Ok(Spec {
                keysym: KEY_A,
                mods: CTRL | ALT
            })
        );
        assert_eq!(
            parse("LOGO+F5"),
            Ok(Spec {
                keysym: KEY_F5,
                mods: SUPER
            })
        );
    }

    #[test]
    fn a_lone_key() {
        assert_eq!(
            parse("F5"),
            Ok(Spec {
                keysym: KEY_F5,
                mods: 0
            })
        );
    }

    #[test]
    fn an_upper_case_letter_means_shift() {
        let shifted = Spec {
            keysym: KEY_A,
            mods: CTRL | SHIFT,
        };
        assert_eq!(parse("CTRL+A"), Ok(shifted));
        assert_eq!(parse("CTRL+SHIFT+a"), Ok(shifted));
        // Shift given twice is still one Shift.
        assert_eq!(parse("CTRL+SHIFT+A"), Ok(shifted));
    }

    #[test]
    fn latin_1_letters_are_folded_too() {
        // Agrave 0xc0 -> agrave 0xe0, but multiplication (0xd7) is not a letter.
        assert_eq!(unshifted(0xc0), Some(0xe0));
        assert_eq!(unshifted(0xd7), None);
        assert_eq!(unshifted(0xdf), None);
    }

    #[test]
    fn lock_modifiers_are_dropped() {
        assert_eq!(parse("NUM+CTRL+a"), parse("CTRL+a"));
        assert_eq!(parse("CAPS+a"), parse("a"));
    }

    #[test]
    fn modifier_names_are_lenient_key_names_are_exact_first() {
        assert_eq!(parse("ctrl+Return").unwrap().keysym, KEY_RETURN);
        assert_eq!(parse("super+a"), parse("LOGO+a"));
        // Not the exact name, still found.
        assert_eq!(parse("CTRL+return").unwrap().keysym, KEY_RETURN);
    }

    #[test]
    fn bad_triggers() {
        assert_eq!(parse(""), Err(TriggerError::Empty));
        assert_eq!(parse("   "), Err(TriggerError::Empty));
        assert_eq!(parse("CTRL+"), Err(TriggerError::EmptyPart));
        assert_eq!(parse("+a"), Err(TriggerError::EmptyPart));
        assert_eq!(parse("CTRL++a"), Err(TriggerError::EmptyPart));
        assert_eq!(
            parse("HYPER+a"),
            Err(TriggerError::UnknownModifier("HYPER".into()))
        );
        assert_eq!(
            parse("CTRL+NotAKey"),
            Err(TriggerError::UnknownKey("NotAKey".into()))
        );
        // A modifier name is not a key: a tap on a modifier key is spelled with its keysym.
        assert_eq!(parse("CTRL"), Err(TriggerError::UnknownKey("CTRL".into())));
        assert_eq!(
            parse("Super_L"),
            Ok(Spec {
                keysym: 0xffeb,
                mods: 0
            })
        );
    }

    #[test]
    fn describe_and_round_trip() {
        let spec = parse("LOGO+CTRL+SHIFT+F5").unwrap();
        assert_eq!(describe(&spec), "Ctrl+Shift+Super+F5");
        assert_eq!(to_xdg(&spec), "CTRL+SHIFT+LOGO+F5");
        assert_eq!(parse(&to_xdg(&spec)), Ok(spec));
    }
}
