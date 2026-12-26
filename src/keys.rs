//! Keyboard shortcuts: every action has a list of key chords, editable in the settings.
//!
//! `shortcuts.txt` in `%APPDATA%\YannSee`, one line per action, chords separated by spaces:
//! `zoom_in = NumpadAdd + =`, `basket = Ctrl+B`. A missing action keeps its defaults; an empty
//! list means no shortcut.
//!
//! Keys are named by what they type (`S`, `+`), so they follow the keyboard layout (AZERTY…),
//! except the numeric keypad, which has its own names (`NumpadAdd`).

use winit::event::KeyEvent;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

const FILE: &str = "shortcuts.txt";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Next,
    Previous,
    First,
    Last,
    ZoomIn,
    ZoomOut,
    ZoomActual,
    ZoomFit,
    Windowed,
    RotateLeft,
    RotateRight,
    Basket,
    Spectrum,
    Negative,
    ExposureUp,
    ExposureDown,
    ExposureReset,
    Hud,
    Quit,
}

/// Action, name in the file, label in the settings, default chords.
type Row = (Action, &'static str, &'static str, &'static str);

const ACTIONS: &[Row] = &[
    (Action::Next, "next", "Image suivante", "ArrowRight PageDown"),
    (Action::Previous, "previous", "Image précédente", "ArrowLeft PageUp"),
    (Action::First, "first", "Première image", "Home"),
    (Action::Last, "last", "Dernière image", "End"),
    (Action::ZoomIn, "zoom_in", "Zoom avant", "NumpadAdd + ="),
    (Action::ZoomOut, "zoom_out", "Zoom arrière", "NumpadSubtract -"),
    (Action::ZoomActual, "zoom_actual", "Zoom 100 %", "NumpadDivide / 1 Numpad1"),
    (Action::ZoomFit, "zoom_fit", "Ajuster à l'écran", "NumpadMultiply * 0 Numpad0"),
    (Action::Windowed, "windowed", "Plein écran / fenêtre", "Enter NumpadEnter"),
    (Action::RotateLeft, "rotate_left", "Rotation JPEG à gauche", "Alt+ArrowLeft"),
    (Action::RotateRight, "rotate_right", "Rotation JPEG à droite", "Alt+ArrowRight"),
    (Action::Basket, "basket", "Ajouter / retirer du Basket", "Ctrl+B"),
    (Action::Spectrum, "spectrum", "Mode spectre", "S"),
    (Action::Negative, "negative", "Mode négatif", "I"),
    (Action::ExposureUp, "exposure_up", "Exposition + (HDR, EXR, RAW)", "Ctrl+NumpadAdd Ctrl++ Ctrl+="),
    (Action::ExposureDown, "exposure_down", "Exposition − (HDR, EXR, RAW)", "Ctrl+NumpadSubtract Ctrl+-"),
    (Action::ExposureReset, "exposure_reset", "Exposition d'origine", "Ctrl+Numpad0 Ctrl+0"),
    (Action::Hud, "hud", "Informations (HUD)", "Tab"),
    (Action::Quit, "quit", "Quitter", "Escape"),
];

impl Action {
    pub fn all() -> impl Iterator<Item = Action> {
        ACTIONS.iter().map(|r| r.0)
    }

    fn row(self) -> &'static Row {
        ACTIONS.iter().find(|r| r.0 == self).expect("every action has a row")
    }

    pub fn label(self) -> &'static str {
        self.row().2
    }

    /// On / off actions: holding the key down must not flip them repeatedly.
    pub fn is_toggle(self) -> bool {
        use Action::*;
        matches!(self, Windowed | Basket | Spectrum | Negative | Hud | Quit)
    }
}

/// A key and its modifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chord {
    ctrl: bool,
    alt: bool,
    shift: bool,
    key: String,
}

impl Chord {
    /// The chord of a key press; `None` for a modifier alone or an unidentified key.
    pub fn from_event(ev: &KeyEvent, mods: ModifiersState) -> Option<Self> {
        Self::from_keys(&ev.logical_key, ev.physical_key, mods)
    }

    fn from_keys(logical: &Key, physical: PhysicalKey, mods: ModifiersState) -> Option<Self> {
        let mut shift = mods.shift_key();
        let numpad = match physical {
            PhysicalKey::Code(c) => numpad_name(c, matches!(logical, Key::Character(_))),
            _ => None,
        };
        let key = match (numpad, logical) {
            (Some(name), _) => name,
            (None, Key::Named(n)) => match n {
                NamedKey::Control
                | NamedKey::Shift
                | NamedKey::Alt
                | NamedKey::AltGraph
                | NamedKey::Super
                | NamedKey::CapsLock
                | NamedKey::NumLock => return None,
                n => format!("{n:?}"),
            },
            (None, Key::Character(c)) => {
                let c = c.trim();
                if c.is_empty() {
                    return None;
                }
                // Shift is already in the character typed (`+` may be Shift and `=`).
                shift &= c.chars().all(char::is_alphabetic);
                c.to_uppercase()
            }
            (None, Key::Dead(Some(c))) => {
                shift = false;
                c.to_string()
            }
            _ => return None,
        };
        Some(Self { ctrl: mods.control_key(), alt: mods.alt_key(), shift, key })
    }

    fn parse(text: &str) -> Option<Self> {
        let mut c = Self { ctrl: false, alt: false, shift: false, key: String::new() };
        let mut rest = text;
        loop {
            if let Some(r) = rest.strip_prefix("Ctrl+").filter(|r| !r.is_empty()) {
                (c.ctrl, rest) = (true, r);
            } else if let Some(r) = rest.strip_prefix("Alt+").filter(|r| !r.is_empty()) {
                (c.alt, rest) = (true, r);
            } else if let Some(r) = rest.strip_prefix("Shift+").filter(|r| !r.is_empty()) {
                (c.shift, rest) = (true, r);
            } else {
                break;
            }
        }
        c.key = rest.to_string();
        (!rest.is_empty()).then_some(c)
    }

    fn to_text(&self, key: &str) -> String {
        let m = |on: bool, s: &'static str| if on { s } else { "" };
        format!("{}{}{}{key}", m(self.ctrl, "Ctrl+"), m(self.alt, "Alt+"), m(self.shift, "Shift+"))
    }

    /// Readable name, for the settings and the menu.
    pub fn label(&self) -> String {
        let key = match self.key.as_str() {
            "ArrowRight" => "Flèche droite",
            "ArrowLeft" => "Flèche gauche",
            "ArrowUp" => "Flèche haut",
            "ArrowDown" => "Flèche bas",
            "PageDown" => "Page suiv.",
            "PageUp" => "Page préc.",
            "Home" => "Début",
            "End" => "Fin",
            "Enter" => "Entrée",
            "Escape" => "Échap",
            "Space" => "Espace",
            "Delete" => "Suppr",
            "Insert" => "Inser",
            "Backspace" => "Retour arr.",
            "NumpadAdd" => "Pavé +",
            "NumpadSubtract" => "Pavé −",
            "NumpadMultiply" => "Pavé *",
            "NumpadDivide" => "Pavé /",
            "NumpadEnter" => "Pavé Entrée",
            "NumpadDecimal" => "Pavé .",
            k => return self.to_text(&k.replace("Numpad", "Pavé ")),
        };
        self.to_text(key)
    }
}

/// Keypad keys with their own name. The digits only count as such with NumLock on (`types`);
/// off, they are arrows, Home, End…
fn numpad_name(code: KeyCode, types: bool) -> Option<String> {
    use KeyCode::*;
    let digit = matches!(
        code,
        Numpad0
            | Numpad1
            | Numpad2
            | Numpad3
            | Numpad4
            | Numpad5
            | Numpad6
            | Numpad7
            | Numpad8
            | Numpad9
            | NumpadDecimal
    );
    let operator = matches!(code, NumpadAdd | NumpadSubtract | NumpadMultiply | NumpadDivide | NumpadEnter);
    (operator || (digit && types)).then(|| format!("{code:?}"))
}

/// All shortcuts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keymap {
    chords: Vec<(Action, Vec<Chord>)>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self { chords: ACTIONS.iter().map(|r| (r.0, parse_list(r.3))).collect() }
    }
}

fn parse_list(text: &str) -> Vec<Chord> {
    text.split_whitespace().filter_map(Chord::parse).collect()
}

impl Keymap {
    /// Reads `shortcuts.txt` (a few hundred bytes); defaults if missing.
    pub fn load() -> Self {
        Self::parse(&crate::platform::read_user_file(FILE).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let mut map = Self::default();
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            // The first `=` separates; the ones after are keys.
            let Some((name, list)) = line.split_once('=') else { continue };
            if let Some(row) = ACTIONS.iter().find(|r| r.1 == name.trim()) {
                *map.list_mut(row.0) = parse_list(list);
            }
        }
        // An action added by a new version must not steal a key the user already assigned.
        for row in ACTIONS {
            if !text.lines().any(|l| l.split_once('=').is_some_and(|(n, _)| n.trim() == row.1)) {
                let taken: Vec<Chord> =
                    map.chords.iter().filter(|(a, _)| *a != row.0).flat_map(|(_, l)| l.clone()).collect();
                map.list_mut(row.0).retain(|c| !taken.contains(c));
            }
        }
        map
    }

    fn to_text(&self) -> String {
        let mut s = String::from(
            "# YannSee : raccourcis clavier (Réglages > Raccourcis clavier). Touches séparées par des espaces.\n",
        );
        for row in ACTIONS {
            let list: Vec<String> = self.list(row.0).iter().map(|c| c.to_text(&c.key)).collect();
            s.push_str(&format!("{} = {}\n", row.1, list.join(" ")));
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        crate::platform::write_user_file(FILE, &self.to_text()).map(|_| ())
    }

    pub fn list(&self, action: Action) -> &[Chord] {
        self.chords.iter().find(|(a, _)| *a == action).map_or(&[], |(_, l)| l)
    }

    fn list_mut(&mut self, action: Action) -> &mut Vec<Chord> {
        &mut self.chords.iter_mut().find(|(a, _)| *a == action).expect("every action is in the map").1
    }

    pub fn action(&self, chord: &Chord) -> Option<Action> {
        self.chords.iter().find(|(_, l)| l.contains(chord)).map(|(a, _)| *a)
    }

    /// Gives `chord` to `action`, replacing its `slot`-th chord or adding one. Returns the action
    /// the chord was taken from, if any.
    pub fn assign(&mut self, action: Action, slot: Option<usize>, chord: Chord) -> Option<Action> {
        let from = self.action(&chord).filter(|a| *a != action);
        if let Some(a) = from {
            self.list_mut(a).retain(|c| *c != chord);
        }
        let list = self.list_mut(action);
        if list.contains(&chord) {
            return None;
        }
        match slot.and_then(|i| list.get_mut(i)) {
            Some(c) => *c = chord,
            None => list.push(chord),
        }
        from
    }

    pub fn remove(&mut self, action: Action, slot: usize) {
        let list = self.list_mut(action);
        if slot < list.len() {
            list.remove(slot);
        }
    }

    /// Suffix for a menu entry: `   (Ctrl+B)`, or nothing without a shortcut.
    pub fn hint(&self, action: Action) -> String {
        self.list(action).first().map(|c| format!("   ({})", c.label())).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(logical: Key, code: KeyCode, mods: ModifiersState) -> Option<Action> {
        Keymap::default().action(&Chord::from_keys(&logical, PhysicalKey::Code(code), mods)?)
    }
    fn ch(s: &str) -> Key {
        Key::Character(s.into())
    }

    #[test]
    fn default_keys() {
        let (none, ctrl, alt) = (ModifiersState::empty(), ModifiersState::CONTROL, ModifiersState::ALT);
        assert_eq!(press(ch("+"), KeyCode::NumpadAdd, none), Some(Action::ZoomIn));
        assert_eq!(press(ch("+"), KeyCode::NumpadAdd, ctrl), Some(Action::ExposureUp));
        // AZERTY: `+` is Shift and the `=` key.
        assert_eq!(press(ch("+"), KeyCode::Equal, ModifiersState::SHIFT), Some(Action::ZoomIn));
        assert_eq!(press(ch("+"), KeyCode::Equal, ctrl | ModifiersState::SHIFT), Some(Action::ExposureUp));
        assert_eq!(press(ch("-"), KeyCode::Digit6, ctrl), Some(Action::ExposureDown));
        assert_eq!(press(ch("s"), KeyCode::KeyS, none), Some(Action::Spectrum));
        assert_eq!(press(ch("b"), KeyCode::KeyB, ctrl), Some(Action::Basket));
        assert_eq!(press(Key::Named(NamedKey::ArrowLeft), KeyCode::ArrowLeft, alt), Some(Action::RotateLeft));
        assert_eq!(press(Key::Named(NamedKey::ArrowLeft), KeyCode::ArrowLeft, none), Some(Action::Previous));
        // Keypad with NumLock off: an arrow.
        assert_eq!(press(Key::Named(NamedKey::ArrowRight), KeyCode::Numpad6, none), Some(Action::Next));
        assert_eq!(press(ch("0"), KeyCode::Numpad0, none), Some(Action::ZoomFit));
        assert_eq!(press(Key::Named(NamedKey::Enter), KeyCode::NumpadEnter, none), Some(Action::Windowed));
        assert_eq!(press(Key::Named(NamedKey::Control), KeyCode::ControlLeft, ctrl), None);
    }

    #[test]
    fn no_default_conflict_and_file_roundtrip() {
        let map = Keymap::default();
        let all: Vec<&Chord> = map.chords.iter().flat_map(|(_, l)| l).collect();
        for (i, c) in all.iter().enumerate() {
            assert!(!all[..i].contains(c), "{c:?} twice");
        }
        assert_eq!(Keymap::parse(&map.to_text()), map); // `+`, `=`, `Ctrl++` included
        assert_eq!(Keymap::parse(""), map);
    }

    #[test]
    fn reassigning() {
        let mut map = Keymap::default();
        let s = Chord::parse("S").unwrap();
        assert_eq!(map.assign(Action::Negative, Some(0), s.clone()), Some(Action::Spectrum));
        assert_eq!(map.action(&s), Some(Action::Negative));
        assert!(map.list(Action::Spectrum).is_empty());
        assert_eq!(Keymap::parse(&map.to_text()), map); // empty list kept
        map.remove(Action::Negative, 0);
        assert_eq!(map.action(&s), None);
        // File written before exposure existed, with Ctrl++ given to the zoom: not stolen.
        let old = Keymap::parse("zoom_in = Ctrl++\n");
        assert_eq!(old.action(&Chord::parse("Ctrl++").unwrap()), Some(Action::ZoomIn));
        assert_eq!(old.action(&Chord::parse("Ctrl+=").unwrap()), Some(Action::ExposureUp));
    }
}
