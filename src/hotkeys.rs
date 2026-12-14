//! Hotkey string parsing and Win32 registration.

use crate::config::HotkeysConfig;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};

const F13_VK: u32 = 0x7C;
const F24_VK: u32 = 0x87;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub modifiers: u32,
    pub vk: u32,
    pub raw: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    BrightnessUp,
    BrightnessDown,
    Preset(u8),
    ToggleSchedule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub id: i32,
    pub spec: HotkeySpec,
    pub action: HotkeyAction,
}

fn parse_key(token: &str) -> Option<u32> {
    let bytes = token.as_bytes();
    if bytes.len() == 1 {
        if bytes[0].is_ascii_lowercase() {
            return Some(u32::from(bytes[0] - b'a') + 0x41);
        }
        if bytes[0].is_ascii_digit() {
            return Some(u32::from(bytes[0] - b'0') + 0x30);
        }
    }
    if let Some(number) = token.strip_prefix('f')
        && let Ok(n) = number.parse::<u32>()
        && (1..=24).contains(&n)
    {
        return Some(0x70 + n - 1);
    }
    if let Some(number) = token.strip_prefix("numpad")
        && let Ok(digit) = number.parse::<u32>()
        && digit <= 9
    {
        return Some(0x60 + digit);
    }
    Some(match token {
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "plus" | "add" | "equals" => 0xBB,
        "minus" | "subtract" => 0xBD,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "space" => 0x20,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "numpadadd" => 0x6B,
        "numpadsub" => 0x6D,
        _ => return None,
    })
}

pub fn parse_hotkey(input: &str) -> Result<HotkeySpec, String> {
    let mut modifiers = 0u32;
    let mut vk = None;
    for part in input.split('+') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("invalid hotkey '{input}': empty token"));
        }
        let lower = token.to_ascii_lowercase();
        let bit = match lower.as_str() {
            "ctrl" | "control" => MOD_CONTROL.0,
            "alt" => MOD_ALT.0,
            "shift" => MOD_SHIFT.0,
            "win" | "super" | "meta" => MOD_WIN.0,
            _ => 0,
        };
        if bit != 0 {
            if modifiers & bit != 0 {
                return Err(format!(
                    "invalid hotkey '{input}': duplicate modifier '{token}'"
                ));
            }
            modifiers |= bit;
            continue;
        }
        if let Some(code) = parse_key(&lower) {
            if vk.is_some() {
                return Err(format!("invalid hotkey '{input}': more than one key"));
            }
            vk = Some(code);
            continue;
        }
        return Err(format!("invalid hotkey '{input}': unknown token '{token}'"));
    }

    let vk = vk.ok_or_else(|| format!("invalid hotkey '{input}': missing key"))?;
    if modifiers == 0 && !(F13_VK..=F24_VK).contains(&vk) {
        return Err(format!(
            "invalid hotkey '{input}': requires a modifier (except F13..=F24)"
        ));
    }
    Ok(HotkeySpec {
        modifiers,
        vk,
        raw: input.to_string(),
    })
}

fn push_binding(
    raw: Option<&str>,
    action: HotkeyAction,
    next_id: &mut i32,
    bindings: &mut Vec<HotkeyBinding>,
    errors: &mut Vec<String>,
) {
    let Some(raw) = raw else { return };
    if raw.trim().is_empty() {
        return;
    }
    match parse_hotkey(raw) {
        Ok(spec) => {
            bindings.push(HotkeyBinding {
                id: *next_id,
                spec,
                action,
            });
            *next_id += 1;
        }
        Err(e) => errors.push(format!("invalid hotkey '{raw}': {e}")),
    }
}

pub fn build_bindings(cfg: &HotkeysConfig) -> (Vec<HotkeyBinding>, Vec<String>) {
    let mut bindings = Vec::new();
    let mut errors = Vec::new();
    let mut next_id = 1;
    push_binding(
        cfg.brightness_up.as_deref(),
        HotkeyAction::BrightnessUp,
        &mut next_id,
        &mut bindings,
        &mut errors,
    );
    push_binding(
        cfg.brightness_down.as_deref(),
        HotkeyAction::BrightnessDown,
        &mut next_id,
        &mut bindings,
        &mut errors,
    );
    push_binding(
        cfg.toggle_schedule.as_deref(),
        HotkeyAction::ToggleSchedule,
        &mut next_id,
        &mut bindings,
        &mut errors,
    );
    for (key, brightness) in &cfg.presets {
        push_binding(
            Some(key),
            HotkeyAction::Preset(*brightness),
            &mut next_id,
            &mut bindings,
            &mut errors,
        );
    }
    (bindings, errors)
}

#[derive(Default)]
pub struct HotkeyManager {
    registered: Vec<HotkeyBinding>,
}

impl HotkeyManager {
    pub fn register_all(hwnd: HWND, cfg: &HotkeysConfig) -> (Self, Vec<String>) {
        let (bindings, mut errors) = build_bindings(cfg);
        let mut registered = Vec::new();
        for binding in bindings {
            let mut modifiers = binding.spec.modifiers;
            if matches!(
                binding.action,
                HotkeyAction::ToggleSchedule | HotkeyAction::Preset(_)
            ) {
                modifiers |= MOD_NOREPEAT.0;
            }
            match unsafe {
                RegisterHotKey(
                    hwnd,
                    binding.id,
                    HOT_KEY_MODIFIERS(modifiers),
                    binding.spec.vk,
                )
            } {
                Ok(()) => registered.push(binding),
                Err(e) => errors.push(format!(
                    "failed to register hotkey '{}': {e}",
                    binding.spec.raw
                )),
            }
        }
        (Self { registered }, errors)
    }

    pub fn unregister_all(&mut self, hwnd: HWND) {
        for binding in &self.registered {
            let _ = unsafe { UnregisterHotKey(hwnd, binding.id) };
        }
        self.registered.clear();
    }

    pub fn action_for_id(&self, id: i32) -> Option<HotkeyAction> {
        self.registered
            .iter()
            .find(|binding| binding.id == id)
            .map(|binding| binding.action)
    }

    pub fn registered_count(&self) -> usize {
        self.registered.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_hotkeys() {
        let up = parse_hotkey("Ctrl+Alt+Up").unwrap();
        assert_eq!(up.modifiers, MOD_CONTROL.0 | MOD_ALT.0);
        assert_eq!(up.vk, 0x26);
        assert_eq!(up.raw, "Ctrl+Alt+Up");

        let down = parse_hotkey("ctrl + alt + down").unwrap();
        assert_eq!(down.modifiers, MOD_CONTROL.0 | MOD_ALT.0);
        assert_eq!(down.vk, 0x28);

        let f12 = parse_hotkey("Shift+Win+F12").unwrap();
        assert_eq!(f12.modifiers, MOD_SHIFT.0 | MOD_WIN.0);
        assert_eq!(f12.vk, 0x7B);

        let preset = parse_hotkey("Ctrl+Alt+1").unwrap();
        assert_eq!(preset.vk, 0x31);

        let f14 = parse_hotkey("F14").unwrap();
        assert_eq!(f14.modifiers, 0);
        assert_eq!(f14.vk, 0x7D);

        let numpad = parse_hotkey("Alt+NumpadAdd").unwrap();
        assert_eq!(numpad.modifiers, MOD_ALT.0);
        assert_eq!(numpad.vk, 0x6B);

        assert_eq!(parse_hotkey("Super+A").unwrap().modifiers, MOD_WIN.0);
        assert_eq!(parse_hotkey("Meta+Escape").unwrap().vk, 0x1B);
        assert_eq!(parse_hotkey("Ctrl+Equals").unwrap().vk, 0xBB);
        assert_eq!(parse_hotkey("Ctrl+PgDn").unwrap().vk, 0x22);
        assert_eq!(parse_hotkey("Ctrl+Numpad9").unwrap().vk, 0x69);
    }

    #[test]
    fn parse_invalid_hotkeys() {
        for bad in [
            "",
            "Ctrl+Alt",
            "A",
            "Ctrl+A+B",
            "Ctrl+UnknownKey",
            "Ctrl+Ctrl+Up",
            "Ctrl++Up",
            "F25",
        ] {
            assert!(parse_hotkey(bad).is_err(), "'{bad}' should be rejected");
        }
    }

    #[test]
    fn build_bindings_default_and_custom() {
        let (bindings, errors) = build_bindings(&HotkeysConfig::default());
        assert!(errors.is_empty());
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].id, 1);
        assert_eq!(bindings[0].action, HotkeyAction::BrightnessUp);
        assert_eq!(bindings[1].id, 2);
        assert_eq!(bindings[1].action, HotkeyAction::BrightnessDown);

        let mut cfg = HotkeysConfig {
            brightness_up: None,
            toggle_schedule: Some("F13".to_string()),
            ..HotkeysConfig::default()
        };
        cfg.presets.insert("Ctrl+Alt+1".to_string(), 100);
        let (bindings, errors) = build_bindings(&cfg);
        assert!(errors.is_empty());
        assert_eq!(bindings.len(), 3);
        assert_eq!(bindings[0].action, HotkeyAction::BrightnessDown);
        assert_eq!(bindings[1].action, HotkeyAction::ToggleSchedule);
        assert_eq!(bindings[2].action, HotkeyAction::Preset(100));
        assert_eq!(bindings[2].id, 3);
    }

    #[test]
    fn build_bindings_collects_errors_without_losing_valid_entries() {
        let mut cfg = HotkeysConfig {
            brightness_up: Some("nope".to_string()),
            toggle_schedule: Some("F13".to_string()),
            ..HotkeysConfig::default()
        };
        cfg.presets.insert("Ctrl+Alt+1".to_string(), 100);
        cfg.presets.insert("bad".to_string(), 50);
        let (bindings, errors) = build_bindings(&cfg);
        assert_eq!(errors.len(), 2);
        assert_eq!(bindings.len(), 3);
        assert_eq!(bindings[0].action, HotkeyAction::BrightnessDown);
        assert_eq!(bindings[1].action, HotkeyAction::ToggleSchedule);
        assert_eq!(bindings[2].action, HotkeyAction::Preset(100));
    }

    #[test]
    fn manager_lookup_without_registration() {
        let mut manager = HotkeyManager::default();
        assert_eq!(manager.registered_count(), 0);
        assert_eq!(manager.action_for_id(1), None);
        let (bindings, _) = build_bindings(&HotkeysConfig::default());
        manager.registered = bindings;
        assert_eq!(manager.registered_count(), 2);
        assert_eq!(manager.action_for_id(2), Some(HotkeyAction::BrightnessDown));
        assert_eq!(manager.action_for_id(3), None);
    }
}
