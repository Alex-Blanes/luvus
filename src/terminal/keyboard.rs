//! Luvus-owned keyboard protocol state shared by the VT and input layers.

use bitflags::bitflags;

bitflags! {
    /// Flags negotiated through Kitty's progressive keyboard enhancement protocol.
    ///
    /// Luvus retains every currently defined protocol bit even when its input
    /// event model cannot yet implement that bit's encoding behavior.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct KittyKeyboardFlags: u8 {
        const DISAMBIGUATE_ESCAPE_CODES = 1 << 0;
        const REPORT_EVENT_TYPES = 1 << 1;
        const REPORT_ALTERNATE_KEYS = 1 << 2;
        const REPORT_ALL_KEYS_AS_ESCAPE_CODES = 1 << 3;
        const REPORT_ASSOCIATED_TEXT = 1 << 4;
    }
}

impl KittyKeyboardFlags {
    /// Report-all implies the unambiguous encoding used by the first flag.
    pub fn disambiguates_escape_codes(self) -> bool {
        self.intersects(Self::DISAMBIGUATE_ESCAPE_CODES | Self::REPORT_ALL_KEYS_AS_ESCAPE_CODES)
    }

    pub fn reports_event_types(self) -> bool {
        self.contains(Self::REPORT_EVENT_TYPES)
    }

    #[allow(dead_code)]
    pub fn reports_alternate_keys(self) -> bool {
        self.contains(Self::REPORT_ALTERNATE_KEYS)
    }

    pub fn reports_all_keys(self) -> bool {
        self.contains(Self::REPORT_ALL_KEYS_AS_ESCAPE_CODES)
    }

    #[allow(dead_code)]
    pub fn reports_associated_text(self) -> bool {
        self.contains(Self::REPORT_ASSOCIATED_TEXT)
    }
}

/// Keyboard protocol selected by the application running in a pane.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum KeyboardProtocol {
    #[default]
    Legacy,
    Kitty {
        flags: KittyKeyboardFlags,
    },
}

impl KeyboardProtocol {
    /// Build protocol state from the Kitty bits retained by the VT engine.
    pub fn from_kitty_flags(flags: KittyKeyboardFlags) -> Self {
        if flags.is_empty() {
            Self::Legacy
        } else {
            Self::Kitty { flags }
        }
    }

    pub fn kitty_flags(self) -> KittyKeyboardFlags {
        match self {
            Self::Legacy => KittyKeyboardFlags::empty(),
            Self::Kitty { flags } => flags,
        }
    }

    pub fn disambiguates_escape_codes(self) -> bool {
        self.kitty_flags().disambiguates_escape_codes()
    }

    pub fn reports_event_types(self) -> bool {
        self.kitty_flags().reports_event_types()
    }

    #[allow(dead_code)]
    pub fn reports_alternate_keys(self) -> bool {
        self.kitty_flags().reports_alternate_keys()
    }

    pub fn reports_all_keys(self) -> bool {
        self.kitty_flags().reports_all_keys()
    }

    #[allow(dead_code)]
    pub fn reports_associated_text(self) -> bool {
        self.kitty_flags().reports_associated_text()
    }
}

/// Encode a named key as Win32 input records (`CSI Vk;Sc;Uc;Kd;Cs;Rc _`, DECSET 9001), press
/// then release, or `None` for keys whose legacy bytes ConPTY already maps correctly.
///
/// ConPTY asks its terminal for this mode and only turns *records* into the right input for
/// each child: VT for ordinary apps (honouring DECCKM), records for apps that enabled 9001
/// themselves (dsh-tui). A raw `ESC [ A` reaches such an app as three loose characters.
pub fn win32_input_record(key: &ratatui::crossterm::event::KeyEvent) -> Option<Vec<u8>> {
    use ratatui::crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    const SHIFT: u16 = 0x0010;
    const LEFT_CTRL: u16 = 0x0008;
    const LEFT_ALT: u16 = 0x0002;
    const ENHANCED: u16 = 0x0100;
    if key.kind == KeyEventKind::Release {
        return None;
    }
    // (virtual key, scan code, unicode char, enhanced key)
    let (vk, sc, uc, enhanced): (u16, u16, u16, bool) = match key.code {
        KeyCode::Up => (0x26, 0x48, 0, true),
        KeyCode::Down => (0x28, 0x50, 0, true),
        KeyCode::Left => (0x25, 0x4b, 0, true),
        KeyCode::Right => (0x27, 0x4d, 0, true),
        KeyCode::Home => (0x24, 0x47, 0, true),
        KeyCode::End => (0x23, 0x4f, 0, true),
        KeyCode::PageUp => (0x21, 0x49, 0, true),
        KeyCode::PageDown => (0x22, 0x51, 0, true),
        KeyCode::Insert => (0x2d, 0x52, 0, true),
        KeyCode::Delete => (0x2e, 0x53, 0, true),
        KeyCode::Esc => (0x1b, 0x01, 0x1b, false),
        KeyCode::BackTab => (0x09, 0x0f, 0x09, false),
        KeyCode::F(n @ 1..=10) => (0x6f + u16::from(n), 0x3a + u16::from(n), 0, false),
        KeyCode::F(11) => (0x7a, 0x57, 0, false),
        KeyCode::F(12) => (0x7b, 0x58, 0, false),
        _ => return None,
    };
    let mut state = if enhanced { ENHANCED } else { 0 };
    if key.modifiers.contains(KeyModifiers::SHIFT) || key.code == KeyCode::BackTab {
        state |= SHIFT;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        state |= LEFT_CTRL;
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        state |= LEFT_ALT;
    }
    let record = |down: u8| format!("\x1b[{vk};{sc};{uc};{down};{state};1_");
    Some(format!("{}{}", record(1), record(0)).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::{win32_input_record, KeyboardProtocol, KittyKeyboardFlags};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    #[test]
    fn zero_kitty_flags_are_legacy() {
        assert_eq!(
            KeyboardProtocol::from_kitty_flags(KittyKeyboardFlags::empty()),
            KeyboardProtocol::Legacy
        );
    }

    #[test]
    fn semantic_helpers_preserve_disambiguate_and_report_all_behavior() {
        let disambiguate =
            KeyboardProtocol::from_kitty_flags(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES);
        assert!(disambiguate.disambiguates_escape_codes());
        assert!(!disambiguate.reports_event_types());
        assert!(!disambiguate.reports_alternate_keys());
        assert!(!disambiguate.reports_all_keys());
        assert!(!disambiguate.reports_associated_text());

        let report_all =
            KeyboardProtocol::from_kitty_flags(KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
        assert!(report_all.disambiguates_escape_codes());
        assert!(!report_all.reports_event_types());
        assert!(!report_all.reports_alternate_keys());
        assert!(report_all.reports_all_keys());
        assert!(!report_all.reports_associated_text());
    }

    #[test]
    fn raw_unknown_kitty_bits_are_retained_by_the_typed_value() {
        let flags = KittyKeyboardFlags::from_bits_retain(0b1000_0000);
        assert_eq!(
            KeyboardProtocol::from_kitty_flags(flags)
                .kitty_flags()
                .bits(),
            0b1000_0000
        );
    }

    #[test]
    fn win32_records_carry_press_release_modifiers_and_scan_codes() {
        let rec = |code, modifiers| {
            String::from_utf8(win32_input_record(&KeyEvent::new(code, modifiers)).unwrap()).unwrap()
        };
        // Measured on Windows 11 ConPTY: these records come back as ESC[A / ESC OA / ESC[1;5A.
        assert_eq!(
            rec(KeyCode::Up, KeyModifiers::NONE),
            "\x1b[38;72;0;1;256;1_\x1b[38;72;0;0;256;1_"
        );
        assert_eq!(
            rec(KeyCode::Up, KeyModifiers::CONTROL),
            "\x1b[38;72;0;1;264;1_\x1b[38;72;0;0;264;1_"
        );
        assert_eq!(
            rec(KeyCode::Esc, KeyModifiers::NONE),
            "\x1b[27;1;27;1;0;1_\x1b[27;1;27;0;0;1_"
        );
        assert_eq!(
            rec(KeyCode::BackTab, KeyModifiers::SHIFT),
            "\x1b[9;15;9;1;16;1_\x1b[9;15;9;0;16;1_"
        );
        assert_eq!(
            rec(KeyCode::F(5), KeyModifiers::NONE),
            "\x1b[116;63;0;1;0;1_\x1b[116;63;0;0;0;1_"
        );
        assert_eq!(
            rec(KeyCode::F(12), KeyModifiers::NONE),
            "\x1b[123;88;0;1;0;1_\x1b[123;88;0;0;0;1_"
        );
    }

    #[test]
    fn win32_records_leave_text_keys_and_releases_to_the_legacy_bytes() {
        for code in [
            KeyCode::Char('a'),
            KeyCode::Char(' '),
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::Backspace,
        ] {
            assert_eq!(
                win32_input_record(&KeyEvent::new(code, KeyModifiers::NONE)),
                None
            );
        }
        let release =
            KeyEvent::new_with_kind(KeyCode::Up, KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(win32_input_record(&release), None);
    }
}
