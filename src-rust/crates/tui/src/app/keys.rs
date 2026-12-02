//! Keyboard input: normalization and key-event dispatch.

use claurst_core::config::Settings;
use claurst_core::keybindings::{KeyContext, KeybindingResult, ParsedKeystroke};
use crate::agents_view::AgentsRoute;
use crate::diff_viewer::DiffPane;
use crate::export_dialog::ExportFormat;
use crate::notifications::NotificationKind;
use crate::overlays::HistorySearchOverlay;
use crate::prompt_input::VimMode;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use super::App;
use super::types::{FocusTarget, HistorySearch};

/// Map a character to its QWERTY Latin keyboard-position equivalent.
///
/// When a modifier key (Ctrl, Alt) is held together with a non-ASCII character
/// (e.g. Cyrillic С on a Ukrainian/Russian layout), the char produced by
/// crossterm is the non-Latin glyph rather than the Latin letter that occupies
/// the same physical key.  Keybinding strings are always written as Latin
/// letters (`ctrl+c`, `alt+b`, …), so the lookup fails.
///
/// This function converts the reported character to the Latin letter that sits
/// at the same physical QWERTY position, covering the standard Russian JCUKEN
/// and Ukrainian layouts which share the same physical-key→Latin mapping.
/// For characters outside any known mapping the original (lowercased) char is
/// returned unchanged — this is always safe since unrecognised chars just
/// produce no keybinding match.
pub(super) fn layout_to_latin(c: char) -> String {
    // Standard Russian/Ukrainian JCUKEN → QWERTY position mapping.
    // Both upper- and lower-case Cyrillic variants are covered by
    // converting to lowercase first.
    let lower = c.to_lowercase().next().unwrap_or(c);
    let mapped: Option<char> = match lower {
        // Row 1
        'й' => Some('q'), 'ц' => Some('w'), 'у' => Some('e'),
        'к' => Some('r'), 'е' => Some('t'), 'н' => Some('y'),
        'г' => Some('u'), 'ш' => Some('i'), 'щ' => Some('o'),
        'з' => Some('p'),
        // Row 2
        'ф' => Some('a'), 'ы' => Some('s'), 'в' => Some('d'),
        'а' => Some('f'), 'п' => Some('g'), 'р' => Some('h'),
        'о' => Some('j'), 'л' => Some('k'), 'д' => Some('l'),
        // Row 3
        'я' => Some('z'), 'ч' => Some('x'), 'с' => Some('c'),
        'м' => Some('v'), 'и' => Some('b'), 'т' => Some('n'),
        'ь' => Some('m'),
        // Ukrainian-specific letters on standard positions
        'і' => Some('s'), 'ї' => Some(']'), 'є' => Some('\''),
        _ => None,
    };
    mapped.unwrap_or(lower).to_string()
}

/// Apply shift transformation to a character based on standard US QWERTY layout.
/// Handles both ASCII lowercase letters and number/symbol keys.
///
/// **Why this exists**: Terminals that support the kitty keyboard protocol send
/// unshifted characters with modifier flags instead of pre-shifted characters
/// (e.g., Shift+1 arrives as '1' + SHIFT instead of '!'). This function normalizes
/// them to the expected shifted characters.
///
/// **Keyboard layout limitation**: This only works correctly for US QWERTY keyboards.
/// Other layouts (AZERTY, QWERTZ, etc.) have different shift mappings. For non-US
/// layouts, we rely on the terminal to send the correctly shifted character, which
/// most modern terminals do (especially with kitty protocol enabled).
pub(super) fn normalize_char_with_shift(c: char, modifiers: KeyModifiers) -> char {
    if !modifiers.contains(KeyModifiers::SHIFT) {
        return c;
    }

    if c.is_ascii_lowercase() {
        return c.to_ascii_uppercase();
    }

    // Map unshifted number/symbol keys to their shifted equivalents (US QWERTY)
    match c {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        '\\' => '|',
        '`' => '~',
        _ => c,
    }
}

pub(super) fn key_event_to_keystroke(key: &KeyEvent) -> Option<ParsedKeystroke> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt  = key.modifiers.contains(KeyModifiers::ALT);

    let normalized_key = match key.code {
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete    => "delete".to_string(),
        KeyCode::Down      => "down".to_string(),
        KeyCode::End       => "end".to_string(),
        KeyCode::Enter     => "enter".to_string(),
        KeyCode::Esc       => "escape".to_string(),
        KeyCode::Home      => "home".to_string(),
        KeyCode::Insert    => "insert".to_string(),
        KeyCode::Left      => "left".to_string(),
        KeyCode::PageDown  => "pagedown".to_string(),
        KeyCode::PageUp    => "pageup".to_string(),
        KeyCode::Right     => "right".to_string(),
        KeyCode::Tab       => "tab".to_string(),
        KeyCode::Up        => "up".to_string(),
        KeyCode::BackTab   => "tab".to_string(),
        KeyCode::Char(' ') => "space".to_string(),
        KeyCode::Char(c) => {
            // For modifier-key combos (Ctrl/Alt + letter), normalize to the
            // ASCII Latin key at the same physical QWERTY position.  This
            // makes shortcuts like Ctrl+C work regardless of the active
            // keyboard layout (Ukrainian, Russian, Greek, …).
            if (ctrl || alt) && !c.is_ascii() {
                layout_to_latin(c)
            } else {
                c.to_lowercase().to_string()
            }
        }
        _ => return None,
    };

    Some(ParsedKeystroke {
        key: normalized_key,
        ctrl,
        alt,
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
        meta: key.modifiers.contains(KeyModifiers::SUPER),
    })
}

/// Rewrite a Ctrl-modified keystroke that carries a non-ASCII character to the
/// Latin letter at the same physical QWERTY position.
///
/// A few core shortcuts — most importantly Ctrl+C (interrupt / exit) and Ctrl+D
/// (exit) — are matched directly against `KeyEvent::code` in `handle_key_event`
/// rather than going through the keybinding table (they are intentionally absent
/// from `default_bindings`, see `NON_REBINDABLE`). On a non-Latin layout
/// (Ukrainian / Russian JCUKEN, …) the reported character is the Cyrillic glyph
/// at that physical key — e.g. Ctrl+С arrives as `Char('с')` — so the literal
/// `KeyCode::Char('c')` arms never fire and the shortcut is dead.
///
/// Normalizing once at the top of `handle_key_event` lets every downstream
/// `key.code` comparison (and the keybinding layer, idempotently) see the Latin
/// letter, mirroring what `key_event_to_keystroke` already does for bound keys.
///
/// Restricted to **pure Ctrl (Ctrl without Alt)** on purpose: Ctrl+<letter>
/// never produces literal text, so rewriting it cannot corrupt text entry,
/// whereas Alt / AltGr (reported as Ctrl+Alt) is used to compose characters on
/// some layouts and must be left untouched. Characters with no known
/// position mapping (or that map to a non-ASCII result) are returned unchanged.
pub(super) fn normalize_layout_shortcut_key(key: KeyEvent) -> KeyEvent {
    if let KeyCode::Char(c) = key.code {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && !alt && !c.is_ascii() {
            if let Some(latin) = layout_to_latin(c).chars().next() {
                if latin.is_ascii() {
                    return KeyEvent {
                        code: KeyCode::Char(latin),
                        ..key
                    };
                }
            }
        }
    }
    key
}

impl App {
    /// Resolve the character to insert for a printable key press, applying the
    /// US-QWERTY shift map only when the kitty keyboard protocol is active.
    ///
    /// On terminals that do NOT speak the kitty protocol (Windows conhost / CMD
    /// / legacy PowerShell and most default terminals) the character is already
    /// final and layout-correct — Shift has been applied by the OS — so we pass
    /// it through untouched. Re-shifting it here would double-shift and corrupt
    /// input, e.g. turning a literal `/` (typed via Shift on many non-US
    /// layouts) into `?` (issue #183).
    pub(super) fn shift_normalize(&self, c: char, modifiers: KeyModifiers) -> char {
        if self.kitty_keyboard_active {
            normalize_char_with_shift(c, modifiers)
        } else {
            c
        }
    }

    /// Process a keyboard event. Returns `true` when the input should be
    /// submitted (Enter pressed with no blocking dialog).
    pub fn handle_key_event(&mut self, key: KeyEvent) -> bool {
        if self.kb_select_mode && self.kb_terminal_width != self.last_terminal_width.get() {
            self.handle_terminal_resize(self.last_terminal_width.get());
            return false;
        }
        // Make Ctrl shortcuts layout-independent before any handler runs: on
        // non-Latin layouts (Ukrainian / Russian, …) a Ctrl combo reports the
        // Cyrillic glyph at the physical key, which would otherwise miss the
        // literal `KeyCode::Char(..)` arms below — including Ctrl+C / Ctrl+D,
        // which are matched here rather than via the keybinding table (issue #47).
        let key = normalize_layout_shortcut_key(key);

        // Dismiss error modal with Esc
        if key.code == KeyCode::Esc && self.notifications.current_is_error() {
            self.dismiss_error_notifications();
            return false;
        }


        if self.global_search.visible {
            return self.handle_global_search_key(key);
        }

        // ---- Context menu handling (highest priority for menu navigation) ----
        if self.context_menu_state.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.dismiss_context_menu();
                    return false;
                }
                KeyCode::Up | KeyCode::Down => {
                    self.navigate_context_menu(key.code);
                    return false;
                }
                KeyCode::Enter => {
                    self.execute_context_menu_item();
                    return false;
                }
                _ => {}
            }
        }

        // Bypass-permissions dialog: highest-priority gate — user must accept or the
        // session exits immediately. Mirrors TS BypassPermissionsModeDialog.tsx.
        // Accepting is remembered in settings.json (skipDangerousModePermissionPrompt)
        // so the warning is shown once, not on every launch.
        if self.bypass_permissions_dialog.visible {
            // When the dialog was opened by `/yolo` at runtime, acceptance
            // activates YOLO mode and declining cancels the toggle (no exit).
            let yolo_runtime = self.yolo_pending;
            let accepted = match key.code {
                // "No, exit"
                KeyCode::Char('1') | KeyCode::Esc => Some(false),
                // "Yes, I accept"
                KeyCode::Char('2') => Some(true),
                KeyCode::Enter => Some(self.bypass_permissions_dialog.is_accept_selected()),
                KeyCode::Up | KeyCode::Char('k') => {
                    self.bypass_permissions_dialog.select_prev();
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.bypass_permissions_dialog.select_next();
                    None
                }
                _ => None,
            };
            match accepted {
                Some(true) => {
                    self.bypass_permissions_dialog.dismiss();
                    if yolo_runtime {
                        // Runtime `/yolo` is session-only: never write settings.json.
                        self.yolo_pending = false;
                        self.config.permission_mode =
                            claurst_core::PermissionMode::BypassPermissions;
                        self.status_message = Some(
                            "YOLO mode on. All permission prompts bypassed.".to_string(),
                        );
                    } else {
                        let _ = Self::persist_bypass_permissions_accepted();
                    }
                }
                Some(false) => {
                    // For the startup gate, quit immediately. For `/yolo`,
                    // just cancel the toggle (and hide the dialog).
                    if yolo_runtime {
                        self.yolo_pending = false;
                        self.yolo_previous_mode = None;
                        self.bypass_permissions_dialog.dismiss();
                        self.status_message = Some("YOLO mode cancelled.".to_string());
                    } else {
                        self.should_exit = true;
                    }
                }
                None => {}
            }
            return false;
        }

        // File injection dialog: shown when oversized files are detected in @refs.
        if self.file_injection_dialog.visible {
            let is_directory_only = self.file_injection_dialog.is_directory_only();
            match key.code {
                KeyCode::Enter => {
                    if is_directory_only {
                        // Directories can't be injected; Enter = abort, restore input.
                        if let Some(input) = self.file_injection_dialog.pending_input.clone() {
                            self.set_prompt_text(input);
                        }
                        self.file_injection_dialog.dismiss();
                    } else {
                        // Enter = inject (Allow).
                        self.file_injection_dialog.selected = 0;
                        self.file_injection_dialog.confirm();
                    }
                }
                KeyCode::Esc => {
                    // Esc = abort, restore input.
                    if let Some(input) = self.file_injection_dialog.pending_input.clone() {
                        self.set_prompt_text(input);
                    }
                    self.file_injection_dialog.dismiss();
                }
                _ => {}
            }
            return false;
        }

        // Onboarding dialog: shown on first launch, dismissed with Enter/→/Esc.
        if self.onboarding_dialog.visible {
            match key.code {
                KeyCode::Esc => {
                    self.onboarding_dialog.dismiss();
                }
                KeyCode::Enter | KeyCode::Right => {
                    if self.onboarding_dialog.next_page() {
                        self.onboarding_dialog.dismiss();
                        // Persist that onboarding is complete (best-effort).
                        let _ = Self::persist_onboarding_complete();
                    }
                }
                KeyCode::Left => {
                    self.onboarding_dialog.prev_page();
                }
                _ => {}
            }
            return false;
        }

        // Effort picker dialog (/effort). The selector is horizontal
        // (Faster ← → Smarter), so ←/→ (and vi h/l) move the selection.
        if self.effort_picker.visible {
            match key.code {
                KeyCode::Esc => self.effort_picker.close(),
                KeyCode::Left | KeyCode::Char('h') => self.effort_picker.select_prev(),
                KeyCode::Right | KeyCode::Char('l') => self.effort_picker.select_next(),
                KeyCode::Enter => {
                    // Applying `Ultracode` here is equivalent to typing the
                    // `ultracode` keyword: it sets the effort to the top level.
                    let chosen = self.effort_picker.current();
                    self.effort_level = chosen;
                    self.effort_picker.close();
                    self.status_message = Some(format!(
                        "Effort set to {} {}.",
                        chosen.symbol(),
                        chosen.label()
                    ));
                }
                _ => {}
            }
            return false;
        }

        // Device code / browser auth dialog (GitHub Copilot, Anthropic OAuth)
        if self.device_auth_dialog.visible {
            match key.code {
                KeyCode::Esc => {
                    self.device_auth_dialog.close();
                    self.device_auth_pending = None;
                }
                _ if matches!(self.device_auth_dialog.status, crate::device_auth_dialog::DeviceAuthStatus::Success(_)) => {
                    // Any key after success -> store credential and close
                    if let crate::device_auth_dialog::DeviceAuthStatus::Success(ref token) = self.device_auth_dialog.status {
                        let provider_id = self.device_auth_dialog.provider_id.clone();
                        let provider_name = self.device_auth_dialog.provider_name.clone();
                        let token = token.clone();
                        if provider_id == "anthropic-oauth" {
                            // The claude.ai OAuth flow already persisted the Bearer
                            // tokens via save_and_register; the anthropic provider
                            // reads them directly. Switch to the real "anthropic"
                            // provider without re-storing the token as an API key.
                            self.device_auth_pending = None;
                            self.device_auth_dialog.close();
                            self.activate_provider(
                                "anthropic".to_string(),
                                "Anthropic".to_string(),
                                "Connected to",
                            );
                            // The live client was built at startup with no
                            // credential; ask the main loop to re-resolve the
                            // freshly-saved Bearer and swap in a working client.
                            self.pending_provider_reload = true;
                            return false;
                        }
                        let credential = if provider_id == "github-copilot" {
                            claurst_core::StoredCredential::OAuthToken {
                                access: token.clone(),
                                refresh: token,
                                expires: 0,
                            }
                        } else {
                            claurst_core::StoredCredential::ApiKey { key: token }
                        };
                        self.auth_store.set(
                            &provider_id,
                            credential,
                        );
                        self.device_auth_pending = None;
                        self.device_auth_dialog.close();
                        self.activate_provider(provider_id, provider_name, "Connected to");
                        return false;
                    }
                }
                _ if matches!(self.device_auth_dialog.status, crate::device_auth_dialog::DeviceAuthStatus::Error(_)) => {
                    // Any key after error -> close
                    self.device_auth_dialog.close();
                    self.device_auth_pending = None;
                }
                _ => {} // Ignore other keys while waiting
            }
            return false;
        }

        // API key input dialog (opened from /connect for key-based providers)
        // Ask-user question dialog (AskUserQuestion tool)
        if self.ask_user_dialog.visible {
            match key.code {
                KeyCode::Esc => {
                    self.ask_user_dialog.dismiss();
                }
                KeyCode::Enter => {
                    self.ask_user_dialog.confirm();
                }
                KeyCode::Up | KeyCode::BackTab => {
                    self.ask_user_dialog.select_prev();
                }
                KeyCode::Down | KeyCode::Tab => {
                    self.ask_user_dialog.select_next();
                }
                KeyCode::Char(c)
                    if c.is_ascii_digit()
                        && self.ask_user_dialog.options.is_some()
                        && !self.ask_user_dialog.in_custom_input =>
                {
                    // Digit keys select an option by number ONLY when the user
                    // is not already typing a custom answer.  Once in custom
                    // mode, digits flow through to push_char like any other char.
                    let n = (c as u8 - b'0') as usize;
                    if n >= 1 {
                        self.ask_user_dialog.select_by_number(n);
                    }
                }
                KeyCode::Char(c) => {
                    let c = self.shift_normalize(c, key.modifiers);
                    self.ask_user_dialog.push_char(c);
                }
                KeyCode::Backspace => {
                    self.ask_user_dialog.pop_char();
                }
                _ => {}
            }
            return false;
        }

        if self.key_input_dialog.visible {
            match key.code {
                KeyCode::Esc => {
                    self.key_input_dialog.close();
                }
                KeyCode::Enter => {
                    let provider_id = self.key_input_dialog.provider_id.clone();
                    let provider_name = self.key_input_dialog.provider_name.clone();
                    let api_key = self.key_input_dialog.take_key();
                    if !api_key.is_empty() {
                        self.auth_store.set(
                            &provider_id,
                            claurst_core::StoredCredential::ApiKey { key: api_key },
                        );
                        self.activate_provider(provider_id, provider_name, "Connected to");
                    }
                }
                KeyCode::Backspace => {
                    self.key_input_dialog.backspace();
                }
                KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) || key.modifiers.contains(KeyModifiers::SUPER) => {
                    if let Some(text) = crate::image_paste::read_clipboard_text() {
                        if text.is_empty() {
                            self.push_notification(NotificationKind::Warning, "Clipboard is empty".to_string(), Some(2));
                        } else {
                            for ch in text.chars() {
                                self.key_input_dialog.insert_char(ch);
                            }
                        }
                    } else {
                        self.push_notification(NotificationKind::Warning, "Could not read clipboard".to_string(), Some(2));
                    }
                }
                KeyCode::Char(c) => {
                    let c = self.shift_normalize(c, key.modifiers);
                    self.key_input_dialog.insert_char(c);
                }
                _ => {}
            }
            return false;
        }

        // "Free" composite-provider setup dialog (collects any subset of the
        // free-tier upstream keys; min 1 to enable, more = better).
        if self.free_mode_dialog.visible {
            match key.code {
                KeyCode::Esc => {
                    self.free_mode_dialog.close();
                }
                KeyCode::Tab | KeyCode::Down => {
                    self.free_mode_dialog.move_next();
                }
                KeyCode::BackTab | KeyCode::Up => {
                    self.free_mode_dialog.move_prev();
                }
                KeyCode::Enter => {
                    if self.free_mode_dialog.can_submit() {
                        let values = self.free_mode_dialog.take_values();
                        for (provider_id, key) in values {
                            self.auth_store.set(
                                provider_id,
                                claurst_core::StoredCredential::ApiKey { key },
                            );
                        }
                        self.activate_provider(
                            "free".to_string(),
                            "Free Mode".to_string(),
                            "Connected to",
                        );
                    } else {
                        self.free_mode_dialog.move_next();
                    }
                }
                KeyCode::Backspace => {
                    self.free_mode_dialog.backspace();
                }
                KeyCode::Char(c) => {
                    let c = self.shift_normalize(c, key.modifiers);
                    self.free_mode_dialog.insert_char(c);
                }
                _ => {}
            }
            return false;
        }

        // Custom provider dialog (URL + API key for OpenAI-compatible providers)
        if self.custom_provider_dialog.visible {
            match key.code {
                KeyCode::Esc => {
                    self.custom_provider_dialog.close();
                }
                KeyCode::Tab | KeyCode::Down => {
                    self.custom_provider_dialog.move_next_field();
                }
                KeyCode::Up => {
                    self.custom_provider_dialog.move_prev_field();
                }
                KeyCode::Enter => {
                    if self.custom_provider_dialog.can_submit() {
                        let provider_id = self.custom_provider_dialog.provider_id.clone();
                        let provider_name = self.custom_provider_dialog.provider_name.clone();
                        let (base_url, api_key) = self.custom_provider_dialog.take_values();
                        self.persist_custom_provider_base_url(&base_url);
                        self.auth_store.set(
                            &provider_id,
                            claurst_core::StoredCredential::ApiKey { key: api_key },
                        );
                        self.activate_provider(provider_id, provider_name, "Connected to");
                    } else {
                        self.custom_provider_dialog.move_next_field();
                    }
                }
                KeyCode::Backspace => {
                    self.custom_provider_dialog.backspace();
                }
                KeyCode::Char(c) => {
                    let c = self.shift_normalize(c, key.modifiers);
                    self.custom_provider_dialog.insert_char(c);
                }
                _ => {}
            }
            return false;
        }

        // Connect-a-provider dialog (/connect command)
        if self.connect_dialog.visible {
            match key.code {
                KeyCode::Esc => { self.connect_dialog.close(); }
                KeyCode::Home => { self.connect_dialog.move_home(); }
                KeyCode::End => { self.connect_dialog.move_end(); }
                KeyCode::Up => { self.connect_dialog.move_up(); }
                KeyCode::Down => { self.connect_dialog.move_down(); }
                KeyCode::PageUp => { self.connect_dialog.page_up(); }
                KeyCode::PageDown => { self.connect_dialog.page_down(); }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => { self.connect_dialog.move_up(); }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => { self.connect_dialog.move_down(); }
                KeyCode::Enter => {
                    if let Some(selected) = self.connect_dialog.selected().cloned() {
                        self.connect_dialog.close();

                        match selected.id.as_str() {
                            // Local providers — activate immediately, no key needed
                            "ollama" | "lmstudio" | "llamacpp" => {
                                self.activate_provider(selected.id.clone(), selected.title.clone(), "Switched to");
                            }
                            // "Free" composite mode — collects any subset of the
                            // free-tier upstreams (min 1; more = better availability).
                            "free" => {
                                let existing: Vec<(&'static str, String)> = claurst_api::FREE_CATALOG
                                    .iter()
                                    .filter_map(|upstream| {
                                        let key = match upstream.id {
                                            "opencode-zen" => self
                                                .auth_store
                                                .api_key_for(claurst_core::ProviderId::OPENCODE_ZEN)
                                                .or_else(|| {
                                                    self.auth_store.api_key_for(
                                                        claurst_core::ProviderId::OPENCODE_GO,
                                                    )
                                                }),
                                            other => self.auth_store.api_key_for(other),
                                        };
                                        key.filter(|k| !k.is_empty())
                                            .map(|k| (upstream.id, k))
                                    })
                                    .collect();
                                self.free_mode_dialog.open(&existing);
                            }
                            "anthropic" => {
                                // Anthropic: API key from console.anthropic.com.
                                self.key_input_dialog.open(selected.id.clone(), selected.title.clone());
                            }
                            "anthropic-oauth" => {
                                // Claude Pro/Max subscription: claude.ai OAuth via
                                // the browser (loopback capture), spawned by the
                                // main loop. Note: usage draws from the account's
                                // extra-usage pool, not subscription quota.
                                self.device_auth_dialog.open(selected.id.clone(), selected.title.clone());
                                self.device_auth_pending = Some("anthropic-oauth".to_string());
                            }
                            "custom-openai" => {
                                let current_url = Settings::load_sync()
                                    .ok()
                                    .and_then(|settings| settings.providers.get("custom-openai").and_then(|p| p.api_base.clone()));
                                self.custom_provider_dialog
                                    .open(selected.id.clone(), selected.title.clone(), current_url);
                            }
                            "github-copilot" => {
                                // GitHub Copilot: device code flow
                                self.device_auth_dialog.open(selected.id.clone(), selected.title.clone());
                                self.device_auth_pending = Some("github-copilot".to_string());
                            }
                            "codex" | "openai-codex" => {
                                // OpenAI Codex: browser OAuth flow (spawned by main loop)
                                self.device_auth_dialog.open("openai-codex".into(), "OpenAI Codex".into());
                                self.device_auth_pending = Some("openai-codex".to_string());
                            }
                            // AWS Bedrock — accept a bearer token via key input dialog
                            "amazon-bedrock" => {
                                self.key_input_dialog
                                    .open(selected.id.clone(), selected.title.clone());
                            }
                            // All other providers — open API key input dialog
                            _ => {
                                self.key_input_dialog
                                    .open(selected.id.clone(), selected.title.clone());
                            }
                        }
                    }
                }
                KeyCode::Backspace => { self.connect_dialog.filter_pop(); }
                KeyCode::Char(c) => { self.connect_dialog.filter_push(c); }
                _ => {}
            }
            return false;
        }

        // Import-config source picker
        if self.import_config_picker.visible {
            match key.code {
                KeyCode::Esc => { self.import_config_picker.close(); }
                KeyCode::Home => { self.import_config_picker.move_home(); }
                KeyCode::End => { self.import_config_picker.move_end(); }
                KeyCode::Up => { self.import_config_picker.move_up(); }
                KeyCode::Down => { self.import_config_picker.move_down(); }
                KeyCode::PageUp => { self.import_config_picker.page_up(); }
                KeyCode::PageDown => { self.import_config_picker.page_down(); }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => { self.import_config_picker.move_up(); }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => { self.import_config_picker.move_down(); }
                KeyCode::Enter => {
                    if let Some(selected) = self.import_config_picker.selected().cloned() {
                        self.import_config_picker.close();
                        if let Some(selection) = Self::import_selection_from_picker(&selected.id) {
                            self.open_import_config_preview(selection);
                        }
                    }
                }
                KeyCode::Backspace => { self.import_config_picker.filter_pop(); }
                KeyCode::Char(c) => { self.import_config_picker.filter_push(c); }
                _ => {}
            }
            return false;
        }

        // Import-config preview dialog
        if self.import_config_dialog.visible {
            match key.code {
                KeyCode::Esc => self.import_config_dialog.close(),
                KeyCode::Enter => self.perform_import_config(),
                _ => {}
            }
            return false;
        }

        // Command palette (Ctrl+K)
        if self.command_palette.visible {
            match key.code {
                KeyCode::Esc => { self.command_palette.close(); }
                KeyCode::Home => { self.command_palette.move_home(); }
                KeyCode::End => { self.command_palette.move_end(); }
                KeyCode::Up => { self.command_palette.move_up(); }
                KeyCode::Down => { self.command_palette.move_down(); }
                KeyCode::PageUp => { self.command_palette.page_up(); }
                KeyCode::PageDown => { self.command_palette.page_down(); }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => { self.command_palette.move_up(); }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => { self.command_palette.move_down(); }
                KeyCode::Enter => {
                    if let Some(selected) = self.command_palette.selected().cloned() {
                        self.command_palette.close();
                        // Put the command in the input and signal for execution
                        self.prompt_input.replace_text(selected.id.clone());
                        return true; // signal to submit this as input
                    }
                }
                KeyCode::Backspace => { self.command_palette.filter_pop(); }
                KeyCode::Char(c) => { self.command_palette.filter_push(c); }
                _ => {}
            }
            return false;
        }

        // Invalid-config dialog intercepts Enter/Esc to dismiss
        if self.invalid_config_dialog.visible {
            match key.code {
                KeyCode::Enter | KeyCode::Esc => self.invalid_config_dialog.dismiss(),
                KeyCode::Up => self.invalid_config_dialog.scroll_up(),
                KeyCode::Down => self.invalid_config_dialog.scroll_down(20),
                _ => {}
            }
            return false;
        }

        // Model picker intercepts navigation and Esc
        if self.model_picker.visible {
            match key.code {
                KeyCode::Esc => self.model_picker.close(),
                KeyCode::Home => self.model_picker.select_first(),
                KeyCode::End => self.model_picker.select_last(),
                KeyCode::Up => self.model_picker.select_prev(),
                KeyCode::Down => self.model_picker.select_next(),
                KeyCode::Left => self.model_picker.effort_prev(),
                KeyCode::Right => self.model_picker.effort_next(),
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => self.model_picker.select_prev(),
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => self.model_picker.select_next(),
                KeyCode::Enter => {
                    if let Some((model_id, effort)) = self.model_picker.confirm() {
                        // If user picked a model other than the fast-mode model
                        // while fast mode was active, turn fast mode off.
                        if self.fast_mode && !self.model_picker.is_selected_fast_mode_model(&model_id) {
                            self.fast_mode = false;
                        }
                        if let Some(e) = effort {
                            self.effort_level = e;
                        }
                        // Store explicit selections in the canonical
                        // "provider/model" form for non-Anthropic providers.
                        // The "free" composite's picker entries already carry
                        // a routing prefix (`free/…`, `zen/…`, `openrouter/…`)
                        // so re-prefixing would produce nonsense like
                        // `free/free/auto`.
                        let provider = self.config.provider.as_deref().unwrap_or("anthropic");
                        let full_model = if provider == "anthropic" || provider == "free" {
                            model_id.clone()
                        } else {
                            format!("{}/{}", provider, model_id)
                        };
                        self.set_model(full_model.clone());
                        self.persist_provider_and_model();
                        let effort_hint = effort.map(|e| format!(" [{}]", e.label())).unwrap_or_default();
                        self.status_message = Some(format!("Model: {}{}", full_model, effort_hint));
                    }
                }
                KeyCode::Backspace => self.model_picker.pop_filter_char(),
                KeyCode::Char(c) => self.model_picker.push_filter_char(c),
                _ => {}
            }
            return false;
        }

        // Session branching overlay intercepts navigation and Esc
        if self.session_branching.visible {
            use crate::session_branching::BranchBrowserMode;
            match self.session_branching.mode {
                BranchBrowserMode::Browse => {
                    match key.code {
                        KeyCode::Esc => self.session_branching.cancel(),
                        KeyCode::Up => self.session_branching.select_prev(),
                        KeyCode::Down => self.session_branching.select_next(),
                        KeyCode::Char('n') => self.session_branching.start_create_new(),
                        KeyCode::Char('d') => self.session_branching.start_delete_confirm(),
                        KeyCode::Enter => {
                            if let Some(branch) = self.session_branching.selected_branch() {
                                self.status_message = Some(format!("Switched to branch: {}", branch.name));
                                self.session_branching.close();
                            }
                        }
                        _ => {}
                    }
                }
                BranchBrowserMode::CreateNew => {
                    match key.code {
                        KeyCode::Esc => self.session_branching.cancel(),
                        KeyCode::Enter => {
                            if let Some((name, at_msg)) = self.session_branching.confirm_create_new() {
                                self.status_message = Some(format!("Created branch: {} at message {}", name, at_msg));
                                self.session_branching.close();
                            }
                        }
                        KeyCode::Backspace => self.session_branching.pop_create_char(),
                        KeyCode::Char(c) => self.session_branching.push_create_char(c),
                        _ => {}
                    }
                }
                BranchBrowserMode::ConfirmDelete => {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('n') => self.session_branching.cancel(),
                        KeyCode::Enter | KeyCode::Char('y') => {
                            if let Some(branch_id) = self.session_branching.confirm_delete() {
                                self.status_message = Some(format!("Deleted branch: {}", branch_id));
                            }
                        }
                        _ => {}
                    }
                }
            }
            return false;
        }

        // Session browser: Rename and Confirm modes intercept raw character
        // input here. Browse mode routes every key through the keybinding
        // resolver in SessionBrowser context: matched keys run their action,
        // unmatched keys are swallowed so they never leak into the prompt
        // editor (issue #407 review).
        if self.session_browser.visible {
            use crate::session_browser::SessionBrowserMode;
            match self.session_browser.mode {
                SessionBrowserMode::Browse => {
                    // The generic resolver at the bottom of this function
                    // never runs while an overlay owns the screen, so resolve
                    // here, in this overlay's context. Chord state stays
                    // coherent because both call sites share one resolver.
                    if let Some(keystroke) = key_event_to_keystroke(&key) {
                        match self
                            .keybindings
                            .process(keystroke, &KeyContext::SessionBrowser)
                        {
                            KeybindingResult::Action(action) => {
                                self.handle_keybinding_action(&action);
                            }
                            KeybindingResult::Pending
                            | KeybindingResult::NoMatch
                            | KeybindingResult::Unbound => {}
                        }
                    } else {
                        self.keybindings.cancel_chord();
                    }
                    return false;
                }
                SessionBrowserMode::Search => {
                    if let Some(keystroke) = key_event_to_keystroke(&key) {
                        match self.keybindings.process(keystroke, &KeyContext::SessionFilter) {
                            KeybindingResult::Action(action) => { self.handle_keybinding_action(&action); }
                            KeybindingResult::NoMatch => {
                                if let KeyCode::Char(c) = key.code {
                                    if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                                        let c = self.shift_normalize(c, key.modifiers);
                                        self.session_browser.push_filter_char(c);
                                    }
                                }
                            }
                            KeybindingResult::Pending | KeybindingResult::Unbound => {}
                        }
                    }
                }
                SessionBrowserMode::Rename => {
                    match key.code {
                        KeyCode::Esc => self.session_browser.cancel(),
                        KeyCode::Enter => {
                            if let Some((id, name)) = self.session_browser.confirm_rename() {
                                self.session_rename_pending = Some((id, name));
                                self.status_message = Some("Saving session name...".to_string());
                            }
                        }
                        KeyCode::Backspace => self.session_browser.pop_rename_char(),
                        KeyCode::Char(c) => self.session_browser.push_rename_char(c),
                        _ => {}
                    }
                }
                SessionBrowserMode::Confirm => {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('n') => self.session_browser.cancel(),
                        KeyCode::Enter | KeyCode::Char('y') => {
                            self.session_browser.close();
                        }
                        _ => {}
                    }
                }
            }
            return false;
        }

        // `/tasks` agent list: Up/Down, Enter (open transcript), x, Esc.
        if self.handle_agent_tasks_key(key) {
            return false;
        }

        // Tasks overlay intercepts navigation and Esc
        if self.tasks_overlay.visible {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.tasks_overlay.close(),
                KeyCode::Up => self.tasks_overlay.select_prev(),
                KeyCode::Down => self.tasks_overlay.select_next(),
                KeyCode::Enter => match self.tasks_overlay.cycle_and_persist_status() {
                    Ok(Some((task_id, new_status))) => {
                        self.status_message = Some(format!("Task {} → {}", task_id, new_status));
                    }
                    Ok(None) => {}
                    // A blocked task cannot be started: say why.
                    // Shown inside the list: toasts are hidden while it is open.
                    Err(reason) => {
                        self.tasks_overlay.message = Some((reason, std::time::Instant::now()));
                    }
                },
                // Ctrl+T closes the list again.
                KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.tasks_overlay.close()
                }
                _ => {}
            }
            return false;
        }

        // Export dialog key handling
        if self.export_dialog.visible {
            match key.code {
                KeyCode::Esc => {
                    self.export_dialog.dismiss();
                }
                KeyCode::Enter => {
                    if let Some(path) = self.perform_export() {
                        self.push_notification(
                            NotificationKind::Info,
                            format!("Exported to {}", path),
                            Some(4),
                        );
                    } else {
                        self.push_notification(
                            NotificationKind::Warning,
                            "Export failed: could not write file.".to_string(),
                            Some(4),
                        );
                    }
                }
                KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
                    self.export_dialog.toggle();
                }
                KeyCode::Char('1') => {
                    self.export_dialog.selected = ExportFormat::Json;
                }
                KeyCode::Char('2') => {
                    self.export_dialog.selected = ExportFormat::Markdown;
                }
                _ => {}
            }
            return false;
        }

        // Context visualization overlay key handling
        if self.context_viz.visible {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    self.context_viz.close();
                }
                _ => {}
            }
            return false;
        }

        // MCP approval dialog
        if self.mcp_approval.visible {
            if let Some(choice) = crate::dialogs::handle_mcp_approval_key(&mut self.mcp_approval, key) {
                self.handle_mcp_approval_decision(choice);
            }
            return false;
        }

        // Feedback survey intercepts digit keys and Esc
        if self.feedback_survey.visible {
            if key.code == KeyCode::Esc {
                self.feedback_survey.close();
                return false;
            }
            if let KeyCode::Char(c) = key.code {
                if let Some(d) = c.to_digit(10) {
                    self.feedback_survey.handle_digit(d as u8);
                    return false;
                }
            }
            return false;
        }

        // Memory file selector intercepts navigation and Esc
        if self.memory_file_selector.visible {
            match key.code {
                KeyCode::Esc => self.memory_file_selector.close(),
                KeyCode::Up => self.memory_file_selector.select_prev(),
                KeyCode::Down => self.memory_file_selector.select_next(),
                KeyCode::Enter => {
                    // Selection acknowledged — consumer can read selected_path()
                    self.memory_file_selector.close();
                }
                _ => {}
            }
            return false;
        }

        // Hooks config menu intercepts navigation and Esc
        if self.hooks_config_menu.visible {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.hooks_config_menu.back(),
                KeyCode::Enter => self.hooks_config_menu.enter(),
                KeyCode::Up | KeyCode::Char('k') => self.hooks_config_menu.select_prev(),
                KeyCode::Down | KeyCode::Char('j') => self.hooks_config_menu.select_next(),
                _ => {}
            }
            return false;
        }

        if self.paste_viewer.visible {
            self.handle_paste_viewer_key(key);
            return false;
        }

        if self.diff_viewer.visible {
            self.handle_diff_viewer_key(key);
            return false;
        }

        if self.agents_menu.visible {
            self.handle_agents_menu_key(key);
            return false;
        }

        if self.mcp_view.visible {
            return self.handle_mcp_view_key(key);
        }

        if self.stats_dialog.visible {
            self.handle_stats_dialog_key(key);
            return false;
        }

        // Settings screen intercepts keys
        if self.settings_screen.visible {
            crate::settings_screen::handle_settings_key(
                &mut self.settings_screen,
                &mut self.config,
                key,
            );
            return false;
        }

        // Theme picker intercepts keys
        if self.theme_screen.visible {
            if let Some(theme_name) =
                crate::theme_screen::handle_theme_key(&mut self.theme_screen, key)
            {
                self.apply_theme(&theme_name);
            }
            return false;
        }

        // Privacy screen intercepts keys
        // Rewind flow overlay intercepts keys first
        if self.rewind_flow.visible {
            return self.handle_rewind_flow_key(key);
        }

        // Help overlay intercepts keys next
        if self.help_overlay.visible {
            return self.handle_help_overlay_key(key);
        }

        // New history-search overlay
        if self.history_search_overlay.visible {
            return self.handle_history_search_overlay_key(key);
        }

        if self.global_search.visible {
            return self.handle_global_search_key(key);
        }

        // Legacy history-search mode intercepts most keys
        if self.history_search.is_some() {
            return self.handle_history_search_key(key);
        }

        // Permission dialog mode intercepts most keys
        if self.permission_request.is_some() {
            self.handle_permission_key(key);
            return false;
        }

        // Live agent panel: Down from an empty prompt focuses it; while
        // focused it takes Up/Down/Enter/x/Esc (see agents_panel.rs).
        if self.handle_agents_panel_key(key) {
            return false;
        }

        // Live agent view: Enter / Ctrl+Enter message the agent, Esc
        // interrupts its turn (never the main session's) or leaves, Left on
        // an empty prompt leaves (see agent_view.rs).
        if self.handle_agent_view_key(key) {
            return false;
        }

        // Notification dismiss
        if key.code == KeyCode::Esc && !self.notifications.is_empty() {
            self.notifications.dismiss_current();
            return false;
        }

        // Plugin hint dismiss
        if key.code == KeyCode::Esc {
            if let Some(hint) = self.plugin_hints.iter_mut().find(|h| h.is_visible()) {
                hint.dismiss();
                return false;
            }
        }

        // Overage upsell dismiss
        if key.code == KeyCode::Esc && self.overage_upsell.visible {
            self.overage_upsell.dismiss();
            return false;
        }

        // Voice mode notice dismiss
        if key.code == KeyCode::Esc && self.voice_mode_notice.visible {
            self.voice_mode_notice.dismiss();
            return false;
        }

        // Cancel an active voice recording with Esc.
        if key.code == KeyCode::Esc && self.voice_recording {
            self.voice_recording = false;
            self.voice_event_rx = None;
            if let Some(ref recorder_arc) = self.voice_recorder {
                let recorder = recorder_arc.clone();
                tokio::task::spawn_blocking(move || {
                    if let Ok(mut r) = recorder.lock() {
                        tokio::runtime::Handle::current()
                            .block_on(r.stop_recording())
                            .ok();
                    }
                });
            }
            self.status_message = Some("Recording cancelled.".to_string());
            return false;
        }

        // Desktop upsell startup dialog
        if self.desktop_upsell.visible {
            match key.code {
                KeyCode::Up | KeyCode::BackTab => {
                    self.desktop_upsell.select_prev();
                    return false;
                }
                KeyCode::Down | KeyCode::Tab => {
                    self.desktop_upsell.select_next();
                    return false;
                }
                KeyCode::Enter => {
                    self.desktop_upsell.confirm();
                    return false;
                }
                KeyCode::Esc => {
                    self.desktop_upsell.dismiss_temporarily();
                    return false;
                }
                _ => return false,
            }
        }

        // Memory update notification dismiss
        if key.code == KeyCode::Esc && self.memory_update_notification.visible {
            self.memory_update_notification.dismiss();
            return false;
        }

        // MCP elicitation dialog — highest priority modal
        if self.elicitation.visible {
            match key.code {
                KeyCode::Esc => {
                    self.elicitation.cancel();
                    return false;
                }
                KeyCode::Enter => {
                    self.elicitation.submit();
                    return false;
                }
                KeyCode::Tab | KeyCode::Down => {
                    if let crossterm::event::KeyModifiers::SHIFT = key.modifiers {
                        self.elicitation.prev_field();
                    } else {
                        self.elicitation.next_field();
                    }
                    return false;
                }
                KeyCode::BackTab | KeyCode::Up => {
                    self.elicitation.prev_field();
                    return false;
                }
                KeyCode::Left => {
                    self.elicitation.cycle_enum_prev();
                    return false;
                }
                KeyCode::Right => {
                    self.elicitation.cycle_enum_next();
                    return false;
                }
                KeyCode::Char(' ') => {
                    self.elicitation.toggle_active();
                    return false;
                }
                KeyCode::Backspace => {
                    self.elicitation.backspace();
                    return false;
                }
                KeyCode::Char(c) => {
                    let c = self.shift_normalize(c, key.modifiers);
                    self.elicitation.insert_char(c);
                    return false;
                }
                _ => return false,
            }
        }

        // ---- Keybinding processor (runs AFTER all dialog checks) ----------
        let key_context = self.current_key_context();
        if let Some(keystroke) = key_event_to_keystroke(&key) {
            let had_pending_chord = self.keybindings.has_pending_chord();
            match self.keybindings.process(keystroke, &key_context) {
                // Contextual actions that do not apply right now fall through,
                // so their key keeps its ordinary meaning (Alt+Up scrolls when
                // nothing is queued).
                KeybindingResult::Action(action) if !self.keybinding_action_applies(&action) => {}
                KeybindingResult::Action(action) => {
                    return self.handle_keybinding_action(&action);
                }
                KeybindingResult::Pending => return false,
                KeybindingResult::NoMatch if had_pending_chord => return false,
                KeybindingResult::Unbound | KeybindingResult::NoMatch => {
                    // Fall through to hardcoded keybinding handlers
                }
            }
        } else {
            self.keybindings.cancel_chord();
        }

        // Selection owns the input until a configurable action handles it.
        if self.kb_select_mode {
            return false;
        }

        // Clear any active text selection on key press (except Ctrl+C which copies it).
        let is_copy = key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if !is_copy && self.selection_anchor.is_some() {
            self.selection_anchor = None;
            self.selection_focus = None;
            *self.selection_text.borrow_mut() = String::new();
        }

        // ---- Voice hold-to-talk (Alt+V toggles recording on/off) ----------
        if key.code == KeyCode::Char('v')
            && key.modifiers.contains(KeyModifiers::ALT)
            && self.voice_recorder.is_some()
        {
            if !self.voice_recording {
                // First press: start recording.
                let (tx, rx) = tokio::sync::mpsc::channel(8);
                self.voice_event_rx = Some(rx);
                self.voice_recording = true;
                if let Some(ref recorder_arc) = self.voice_recorder {
                    let recorder = recorder_arc.clone();
                    // Use spawn_blocking so we don't hold a std::sync::MutexGuard
                    // across an await point.  start_recording internally spawns a
                    // tokio task and returns quickly, so blocking is negligible.
                    tokio::task::spawn_blocking(move || {
                        if let Ok(mut r) = recorder.lock() {
                            // start_recording is async but its real work happens in
                            // a spawned task; use block_on to drive the short setup.
                            tokio::runtime::Handle::current()
                                .block_on(r.start_recording(tx))
                                .ok();
                        }
                    });
                }
                self.push_notification(
                    NotificationKind::Info,
                    "Recording\u{2026} (Alt+V to transcribe · Esc to cancel)".to_string(),
                    None,
                );
            } else {
                // Second press: stop recording.  stop_recording() just flips an
                // AtomicBool; drive it synchronously to avoid Send issues.
                self.voice_recording = false;
                if let Some(ref recorder_arc) = self.voice_recorder {
                    let recorder = recorder_arc.clone();
                    tokio::task::spawn_blocking(move || {
                        if let Ok(mut r) = recorder.lock() {
                            tokio::runtime::Handle::current()
                                .block_on(r.stop_recording())
                                .ok();
                        }
                    });
                }
                self.push_notification(
                    NotificationKind::Info,
                    "Transcribing\u{2026}".to_string(),
                    Some(10),
                );
            }
            return false;
        }

        // ---- Voice PTT: plain V press starts recording when voice is on ----
        // This is the "hold to talk" variant.  The user presses V to begin
        // recording; releasing V (handled in the run loop) or pressing Enter
        // stops the capture and triggers transcription.
        // Only active when voice mode is enabled (voice_recorder is Some) and
        // the prompt input is in default (non-vim) mode so 'v' doesn't conflict
        // with vim keybindings.
        if key.code == KeyCode::Char('v')
            && key.modifiers == KeyModifiers::NONE
            && self.voice_recorder.is_some()
            && !self.voice_recording
            && self.prompt_input.vim_mode == crate::prompt_input::VimMode::Insert
        {
            self.handle_voice_ptt_start();
            return false;
        }

        // ---- Ctrl+V / Cmd+V — clipboard paste (image first, then text fallback) ----
        // Only fires when NOT in vim Normal/Visual/VisualBlock mode (where \x16 is
        // already consumed by the vim handler above to enter VisualBlock mode).
        if key.code == KeyCode::Char('v')
            && (key.modifiers.contains(KeyModifiers::CONTROL)
                || key.modifiers.contains(KeyModifiers::SUPER))
            && !matches!(
                self.prompt_input.vim_mode,
                crate::prompt_input::VimMode::Normal
                    | crate::prompt_input::VimMode::Visual
                    | crate::prompt_input::VimMode::VisualBlock
            )
        {
            use crate::image_paste::{read_clipboard_image, read_clipboard_text, read_primary_text};
            if let Some(img) = read_clipboard_image() {
                let label = img.label.clone();
                let dims = img.dimensions;
                self.prompt_input.add_image(img);
                let msg = if let Some((w, h)) = dims {
                    format!("Image attached: {} ({}x{})", label, w, h)
                } else {
                    format!("Image attached: {}", label)
                };
                self.push_notification(NotificationKind::Info, msg, Some(3));
            } else if let Some(text) = read_clipboard_text().or_else(read_primary_text) {
                self.handle_paste_data(text);
                self.refresh_prompt_input();
            }
            return false;
        }

        // ---- Shift+Insert — selection/clipboard paste fallback -------------
        if key.code == KeyCode::Insert && key.modifiers.contains(KeyModifiers::SHIFT) {
            let _ = self.paste_primary_into_prompt();
            return false;
        }

        // ---- Enter while PTT recording: stop capture instead of submitting ----
        if key.code == KeyCode::Enter
            && self.voice_recording
            && self.voice_recorder.is_some()
        {
            self.handle_voice_ptt_stop();
            return false;
        }

        // ---- Focus state machine: transcript mode --------------------------
        // When the transcript pane has focus, intercept Escape and scroll keys.
        // Printable characters switch focus back to Input and fall through so the
        // keystroke is processed normally by the prompt editor below.
        if self.focus == FocusTarget::Transcript {
            match key.code {
                KeyCode::Esc => {
                    self.focus = FocusTarget::Input;
                    return false;
                }
                KeyCode::PageUp | KeyCode::PageDown => {
                    // Let these fall through to the normal scroll handling below.
                }
                KeyCode::Char(_) if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    // Printable char: switch focus to Input and process normally.
                    self.focus = FocusTarget::Input;
                }
                _ => {}
            }
        }

        match key.code {
            // ---- Quit / cancel ----------------------------------------
            // Accept both 'c' and 'C' so Shift+Ctrl+C also triggers copy
            // (issue #149 follow-up).
            KeyCode::Char(c) if (c == 'c' || c == 'C') && key.modifiers.contains(KeyModifiers::CONTROL) => {
                // If text is selected, copy it to clipboard instead of quitting.
                let sel_text = self.selection_text.borrow().clone();
                if self.selection_anchor.is_some() && !sel_text.is_empty() {
                    // Text is selected: copy to clipboard.
                    let copied = crate::image_paste::write_clipboard_text(&sel_text);
                    self.selection_anchor = None;
                    self.selection_focus = None;
                    *self.selection_text.borrow_mut() = String::new();
                    if copied {
                        self.push_notification(NotificationKind::Info, "Copied to clipboard".to_string(), Some(2));
                    }
                } else if self.turn_running() {
                    self.interrupt_turn();
                } else {
                    // No text selected and not streaming: handle exit confirmation sequence.
                    // Always clear the prompt input on Ctrl+C.
                    if !self.prompt_input.is_empty() {
                        self.prompt_input.clear();
                        self.refresh_prompt_input();
                    }
                    self.handle_exit_key_confirmation('c');
                }
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Ctrl+D on empty input: trigger two-press exit confirmation (like Ctrl+C).
                if self.prompt_input.is_empty() {
                    self.handle_exit_key_confirmation('d');
                }
            }

            // ---- History search ----------------------------------------
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Open the new overlay-based history search
                let overlay = HistorySearchOverlay::open(&self.prompt_input.history);
                self.history_search_overlay = overlay;
                // Also open legacy for backwards compat
                let mut hs = HistorySearch::new();
                hs.update_matches(&self.prompt_input.history);
                self.history_search = Some(hs);
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.global_search.open();
                self.refresh_global_search();
            }

            // ---- Tasks overlay (Ctrl+T) --------------------------------
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.tasks_overlay.toggle();
            }

            // ---- Help overlay ------------------------------------------
            KeyCode::F(1) => {
                self.show_help = !self.show_help;
                self.help_overlay.toggle();
            }
            KeyCode::Char('?')
                if !self.is_streaming
                    && self.prompt_input.is_empty()
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && !key.modifiers.contains(KeyModifiers::SUPER) =>
            {
                self.show_help = !self.show_help;
                self.help_overlay.toggle();
            }
            // With the kitty keyboard protocol, Shift+/ is reported as Char('/') with
            // SHIFT rather than Char('?'), so also accept that form for the help toggle.
            // This MUST be gated on the kitty protocol being active: on terminals that
            // don't speak it (Windows conhost / CMD / legacy PowerShell), a Char('/')
            // carrying a SHIFT flag is just a literal slash typed on a layout where `/`
            // is a shifted key — it must fall through to text entry so the user can
            // actually start a slash command (issue #183).
            KeyCode::Char('/')
                if self.kitty_keyboard_active
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                    && !self.is_streaming
                    && self.prompt_input.is_empty()
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && !key.modifiers.contains(KeyModifiers::SUPER) =>
            {
                self.show_help = !self.show_help;
                self.help_overlay.toggle();
            }

            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.prompt_input.kill_line_backward();
                self.refresh_prompt_input();
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.prompt_input.kill_word_backward();
                self.refresh_prompt_input();
            }
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.prompt_input.yank();
                self.refresh_prompt_input();
            }

            // ---- Alt/Meta key text editing operations -------------------
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.prompt_input.yank_pop();
                self.refresh_prompt_input();
            }
            KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                self.prompt_input.delete_word_backward();
                self.refresh_prompt_input();
            }
            KeyCode::Backspace if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.prompt_input.delete_word_backward();
                self.refresh_prompt_input();
            }
            KeyCode::Delete if key.modifiers.contains(KeyModifiers::ALT) => {
                self.prompt_input.delete_word_forward();
                self.refresh_prompt_input();
            }
            KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.prompt_input.move_word_backward();
                self.sync_legacy_prompt_fields();
            }
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.prompt_input.move_word_forward();
                self.sync_legacy_prompt_fields();
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.prompt_input.delete_word_at_cursor();
                self.refresh_prompt_input();
            }

            // ---- Text entry (allowed while streaming so users can queue
            // the next message; submission queues via Enter at the CLI layer).
            KeyCode::Char(c) => {
                let c = self.shift_normalize(c, key.modifiers);
                if self.prompt_input.vim_enabled && self.prompt_input.vim_mode != VimMode::Insert {
                    // Ctrl+V is vim's block-visual key: feed the vim state
                    // machine the \x16 control code instead of the plain 'v'
                    // character so it reaches the `key == "\x16"` branch in
                    // `vim_command` (issue #495). In insert mode the clipboard
                    // paste handler earlier in this function consumed it
                    // instead.
                    let vim_key = if key.modifiers.contains(KeyModifiers::CONTROL)
                        && c == 'v'
                        && self.prompt_input.vim_mode == VimMode::Normal
                    {
                        "\x16".to_string()
                    } else {
                        c.to_string()
                    };
                    self.prompt_input.vim_command(&vim_key);
                } else {
                    self.prompt_input.insert_char(c);
                }
                self.refresh_prompt_input();
            }
            KeyCode::Backspace => {
                self.prompt_input.backspace();
                self.refresh_prompt_input();
            }
            KeyCode::Delete if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.prompt_input.delete();
                self.refresh_prompt_input();
            }
            KeyCode::Delete if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.prompt_input.delete_word_forward();
                self.refresh_prompt_input();
            }
            KeyCode::Left => {
                if key.modifiers.contains(KeyModifiers::SUPER) {
                    self.prompt_input.cursor = 0;
                } else if key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.prompt_input.move_word_backward();
                } else {
                    self.prompt_input.move_left();
                }
                self.sync_legacy_prompt_fields();
            }
            KeyCode::Right => {
                if key.modifiers.contains(KeyModifiers::SUPER) {
                    self.prompt_input.cursor = self.prompt_input.text.len();
                } else if key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.prompt_input.move_word_forward();
                } else {
                    self.prompt_input.move_right();
                }
                self.sync_legacy_prompt_fields();
            }
            KeyCode::Home => {
                self.prompt_input.cursor = 0;
                self.sync_legacy_prompt_fields();
            }
            KeyCode::End => {
                self.prompt_input.cursor = self.prompt_input.text.len();
                self.sync_legacy_prompt_fields();
            }
            KeyCode::Tab => {
                if !self.prompt_input.suggestions.is_empty() {
                    // Accept slash-command suggestion. Allowed while streaming
                    // so the typeahead popup is interactive even when a turn
                    // is in flight — Enter then queues the completed command.
                    if self.prompt_input.suggestion_index.is_none() {
                        self.prompt_input.suggestion_index = Some(0);
                    }
                    self.prompt_input.accept_suggestion();
                    self.refresh_prompt_input();
                } else if !self.is_streaming && self.prompt_input.is_empty() {
                    // Cycle agent mode: build → plan → build
                    self.cycle_agent_mode();
                    self.rustle_look_down();
                }
            }

            // ---- Shift+Tab: cycle permission mode ----------------------
            // Default → AcceptEdits → BypassPermissions → Default
            // Mirrors TS bottom-left indicator cycling behaviour.
            KeyCode::BackTab if !self.is_streaming => {
                use claurst_core::config::PermissionMode;
                self.config.permission_mode = match self.config.permission_mode {
                    PermissionMode::Default => PermissionMode::AcceptEdits,
                    PermissionMode::AcceptEdits => PermissionMode::BypassPermissions,
                    PermissionMode::BypassPermissions => PermissionMode::Default,
                    PermissionMode::Plan => PermissionMode::Default,
                };
                let label = match self.config.permission_mode {
                    PermissionMode::Default => "Default permissions",
                    PermissionMode::AcceptEdits => "Accept-edits mode",
                    PermissionMode::BypassPermissions => "Bypass permissions (dangerous)",
                    PermissionMode::Plan => "Plan mode",
                };
                self.status_message = Some(label.to_string());
            }

            // ---- Submit ------------------------------------------------
            // Fallback newline insertion for when the keybinding layer doesn't
            // claim a modified Enter (e.g. Ctrl+Enter, or Shift/Alt+Enter after
            // the user unbinds them): Shift+Enter / Alt+Enter / Ctrl+Enter
            // insert a literal newline so users can compose multi-line prompts
            // before sending (issue #149 / #224). The authoritative bindings
            // live in claurst_core::keybindings (shift+enter, alt+enter, ctrl+j
            // → newline; enter → submit) and are handled above at the resolver.
            KeyCode::Enter
                if !self.is_streaming
                    && (key.modifiers.contains(KeyModifiers::SHIFT)
                        || key.modifiers.contains(KeyModifiers::ALT)
                        || key.modifiers.contains(KeyModifiers::CONTROL)) =>
            {
                self.prompt_input.insert_newline();
                self.refresh_prompt_input();
            }
            KeyCode::Enter if !self.is_streaming => {
                // Fallback Enter handling for when the keybinding layer doesn't
                // claim Enter (e.g. it's been unbound); the default path is the
                // "submit" keybinding action. If a typeahead popup is open, let
                // the shared helper decide whether to complete a suggestion or
                // also run it (issue #183).
                if !self.prompt_input.suggestions.is_empty()
                    && self.prompt_input.suggestion_index.is_some()
                    && !self.accept_suggestion_for_submit()
                {
                    return false;
                }
                // Auto-dismiss all error notifications when user sends a message
                self.dismiss_error_notifications();
                // New user input: snap back to bottom.
                self.auto_scroll = true;
                self.new_messages_while_scrolled = 0;
                self.scroll_offset = 0;
                return true;
            }

            // ---- Message boundary navigation (Alt+Up/Alt+Down) ----------
            KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => {
                // Jump up by ~20 lines (approximate message boundary).
                self.scroll_up_by(20);
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => {
                // Jump down by ~20 lines (approximate message boundary).
                let new_off = self.scroll_offset.saturating_sub(20);
                self.scroll_offset = new_off;
                if new_off == 0 {
                    self.auto_scroll = true;
                    self.new_messages_while_scrolled = 0;
                }
            }

            // ---- Input history navigation ------------------------------
            // For multi-line / wrapped prompts: Up/Down move the cursor by
            // one visual row first, only falling through to history recall
            // when the cursor is already on the first/last visual row
            // (issue #149 follow-up).
            KeyCode::Up => {
                if !self.prompt_input.suggestions.is_empty() && (self.prompt_input.text.starts_with('/') || self.prompt_input.has_active_file_ref()) {
                    self.prompt_input.suggestion_prev();
                } else {
                    let area = self.last_input_area.get();
                    let width = area.width.saturating_sub(4) as usize;
                    let moved = !self.prompt_input.text.is_empty()
                        && self.prompt_input.move_visual_up(width);
                    if !moved && !self.prompt_input.history.is_empty() {
                        self.prompt_input.history_up();
                    }
                }
                self.refresh_prompt_input();
            }
            KeyCode::Down => {
                if !self.prompt_input.suggestions.is_empty() && (self.prompt_input.text.starts_with('/') || self.prompt_input.has_active_file_ref()) {
                    self.prompt_input.suggestion_next();
                } else {
                    let area = self.last_input_area.get();
                    let width = area.width.saturating_sub(4) as usize;
                    let moved = !self.prompt_input.text.is_empty()
                        && self.prompt_input.move_visual_down(width);
                    if !moved && self.prompt_input.history_pos.is_some() {
                        self.prompt_input.history_down();
                    }
                }
                self.refresh_prompt_input();
            }

            // ---- Scroll ------------------------------------------------
            KeyCode::PageUp => {
                // Scrolling up disables auto-follow (handled by scroll_up_by).
                self.scroll_up_by(10);
            }
            KeyCode::PageDown => {
                let new_off = self.scroll_offset.saturating_sub(10);
                self.scroll_offset = new_off;
                if new_off == 0 {
                    // Scrolled all the way back to bottom — re-enable auto-follow.
                    self.auto_scroll = true;
                    self.new_messages_while_scrolled = 0;
                }
            }

            // ---- Toggle last thinking block (t key) -------------------
            // (Removed: shadowed by KeyCode::Char(c) prompt input handler.)

            _ => {}
        }

        // Reset exit confirmation sequence if user presses any key other than Ctrl+C or Ctrl+D.
        let is_exit_key = key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char(c) if c == 'c' || c == 'd' || c == 'C' || c == 'D');
        if !is_exit_key {
            self.last_exit_key_warning = None;
            self.exit_key_sequence_start = None;
        }

        false
    }

    pub(super) fn current_key_context(&self) -> KeyContext {
        if self.kb_select_mode {
            return KeyContext::Transcript;
        }
        if self.session_browser.visible {
            if self.session_browser.mode == crate::session_browser::SessionBrowserMode::Search {
                KeyContext::SessionFilter
            } else {
                KeyContext::SessionBrowser
            }
        } else if self.diff_viewer.visible {
            KeyContext::DiffDialog
        } else if self.agents_menu.visible || self.mcp_view.visible || self.stats_dialog.visible {
            KeyContext::Select
        } else if self.import_config_dialog.visible {
            KeyContext::Confirmation
        } else if self.settings_screen.visible {
            KeyContext::Settings
        } else if self.theme_screen.visible {
            KeyContext::ThemePicker
        } else if self.rewind_flow.visible {
            KeyContext::Confirmation
        } else if self.help_overlay.visible {
            KeyContext::Help
        } else if self.history_search_overlay.visible || self.history_search.is_some() {
            KeyContext::HistorySearch
        } else if self.permission_request.is_some() {
            KeyContext::Confirmation
        } else if self.show_help {
            KeyContext::Help
        } else {
            KeyContext::Chat
        }
    }

    pub(super) fn handle_stats_dialog_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.stats_dialog.close(),
            KeyCode::Tab | KeyCode::Right => self.stats_dialog.next_tab(),
            KeyCode::BackTab | KeyCode::Left => self.stats_dialog.prev_tab(),
            KeyCode::Char('r') => self.stats_dialog.cycle_range(),
            KeyCode::Up => self.stats_dialog.scroll = self.stats_dialog.scroll.saturating_sub(1),
            KeyCode::Down => self.stats_dialog.scroll = self.stats_dialog.scroll.saturating_add(1),
            _ => {}
        }
    }

    pub(super) fn handle_mcp_view_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.mcp_view.close(),
            KeyCode::Tab | KeyCode::Left | KeyCode::Right => self.mcp_view.switch_pane(),
            KeyCode::Up => self.mcp_view.select_prev(),
            KeyCode::Down => self.mcp_view.select_next(),
            KeyCode::Backspace => self.mcp_view.pop_search_char(),
            KeyCode::Char('e') => self.mcp_view.toggle_error_detail(),
            KeyCode::Char('a')
                if self.mcp_view.active_pane == crate::mcp_view::McpViewPane::ServerList =>
            {
                let selected_server = self
                    .mcp_view
                    .servers
                    .get(self.mcp_view.selected_server)
                    .map(|server| server.name.clone());
                if let Some(server_name) = selected_server {
                    self.pending_mcp_panel_auth = Some(server_name);
                    self.mcp_view.close();
                    self.status_message = Some("Starting MCP auth...".to_string());
                }
            }
            KeyCode::Char('r') => {
                self.pending_mcp_reconnect = true;
                self.status_message = Some("Reconnecting MCP runtime...".to_string());
            }
            KeyCode::Char(c) if key.modifiers.is_empty()
                && self.mcp_view.active_pane != crate::mcp_view::McpViewPane::ServerList => {
                    self.mcp_view.push_search_char(c);
                }
            _ => {}
        }
        false
    }

    pub(super) fn handle_agents_menu_key(&mut self, key: KeyEvent) {
        if matches!(self.agents_menu.route, AgentsRoute::Editor(_)) {
            match key.code {
                KeyCode::Esc => self.agents_menu.go_back(),
                KeyCode::Tab | KeyCode::Down => self.agents_menu.editor_next_field(),
                KeyCode::BackTab | KeyCode::Up => self.agents_menu.editor_prev_field(),
                KeyCode::Enter => self.agents_menu.editor_insert_newline(),
                KeyCode::Backspace => self.agents_menu.editor_backspace(),
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    match self.agents_menu.save_editor() {
                        Ok(msg) => self.status_message = Some(msg),
                        Err(err) => {
                            self.agents_menu.editor.error = Some(err.clone());
                            self.agents_menu.editor.saved_message = None;
                            self.status_message = Some(err);
                        }
                    }
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let ch = self.shift_normalize(ch, key.modifiers);
                    self.agents_menu.editor_insert_char(ch);
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Backspace => self.agents_menu.go_back(),
            KeyCode::Up => self.agents_menu.select_prev(),
            KeyCode::Down => self.agents_menu.select_next(),
            KeyCode::Enter | KeyCode::Right => self.agents_menu.confirm_selection(),
            KeyCode::Left => self.agents_menu.go_back(),
            _ => {}
        }
    }

    pub(super) fn handle_diff_viewer_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.diff_viewer.close(),
            KeyCode::Tab | KeyCode::Left | KeyCode::Right => self.diff_viewer.switch_pane(),
            KeyCode::Char('d') => {
                let root = self.project_root();
                self.diff_viewer.toggle_diff_type(&root);
            }
            KeyCode::Up => {
                if self.diff_viewer.active_pane == DiffPane::FileList {
                    self.diff_viewer.select_prev();
                } else {
                    self.diff_viewer.scroll_detail_up();
                }
            }
            KeyCode::Down => {
                if self.diff_viewer.active_pane == DiffPane::FileList {
                    self.diff_viewer.select_next();
                } else {
                    self.diff_viewer.scroll_detail_down();
                }
            }
            KeyCode::PageUp => self.diff_viewer.scroll_detail_up(),
            KeyCode::PageDown => self.diff_viewer.scroll_detail_down(),
            KeyCode::Char(' ')
                if self.diff_viewer.active_pane == DiffPane::FileList => {
                    self.diff_viewer.toggle_file_collapse();
                }
            _ => {}
        }
    }

    pub(super) fn handle_help_overlay_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::F(1) => {
                self.help_overlay.close();
                self.show_help = false;
            }
            KeyCode::Char('?')
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && !key.modifiers.contains(KeyModifiers::SUPER) =>
            {
                self.help_overlay.close();
                self.show_help = false;
            }
            KeyCode::Up => {
                self.help_overlay.scroll_up();
            }
            KeyCode::Down => {
                let max = 50u16; // generous upper bound; renderer will clamp
                self.help_overlay.scroll_down(max);
            }
            KeyCode::Backspace => {
                self.help_overlay.pop_filter_char();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.help_overlay.push_filter_char(c);
            }
            _ => {}
        }
        false
    }

    pub(super) fn handle_history_search_overlay_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.history_search_overlay.close();
                self.history_search = None;
            }
            KeyCode::Enter => {
                if let Some(entry) = self
                    .history_search_overlay
                    .current_entry(&self.prompt_input.history)
                {
                    self.set_prompt_text(entry.to_string());
                }
                self.history_search_overlay.close();
                self.history_search = None;
            }
            KeyCode::Up => {
                self.history_search_overlay.select_prev();
                if let Some(hs) = self.history_search.as_mut() {
                    let count = hs.matches.len();
                    if count > 0 {
                        if hs.selected == 0 {
                            hs.selected = count - 1;
                        } else {
                            hs.selected -= 1;
                        }
                    }
                }
            }
            KeyCode::Down => {
                self.history_search_overlay.select_next();
                if let Some(hs) = self.history_search.as_mut() {
                    let count = hs.matches.len();
                    if count > 0 {
                        hs.selected = (hs.selected + 1) % count;
                    }
                }
            }
            KeyCode::Backspace => {
                let history = self.prompt_input.history.clone();
                self.history_search_overlay.pop_char(&history);
                if let Some(hs) = self.history_search.as_mut() {
                    hs.query.pop();
                    hs.update_matches(&history);
                }
            }
            // 'p' with no modifiers and an empty query = pin/unpin the selected entry.
            // When the query is non-empty 'p' is treated as a filter character so
            // the user can still search for prompts containing the letter 'p'.
            KeyCode::Char('p')
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && self.history_search_overlay.query.is_empty() =>
            {
                self.history_search_overlay.toggle_pin();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let c = self.shift_normalize(c, key.modifiers);
                let history = self.prompt_input.history.clone();
                self.history_search_overlay.push_char(c, &history);
                if let Some(hs) = self.history_search.as_mut() {
                    hs.query.push(c);
                    hs.update_matches(&history);
                }
            }
            _ => {}
        }
        false
    }

    pub(super) fn handle_rewind_flow_key(&mut self, key: KeyEvent) -> bool {
        use crate::overlays::RewindStep;
        match &self.rewind_flow.step {
            RewindStep::Selecting => match key.code {
                KeyCode::Esc => {
                    self.rewind_flow.close();
                }
                KeyCode::Enter => {
                    self.rewind_flow.confirm_selection();
                }
                KeyCode::Up => {
                    self.rewind_flow.selector.select_prev();
                }
                KeyCode::Down => {
                    self.rewind_flow.selector.select_next();
                }
                _ => {}
            },
            RewindStep::Confirming { .. } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if let Some(position) = self.rewind_flow.accept_confirm() {
                        // Below `rewind_archive_len` the position is inside a
                        // compaction's replaced head (issue #449): the host
                        // restores that history from the session. Either way
                        // the host maps it onto the model history (#484).
                        if let Some(idx) = position.checked_sub(self.rewind_archive_len) {
                            // Truncate conversation to the selected message index.
                            self.messages.truncate(idx);
                            self.messages_replaced();
                            // Remove system annotations placed after the truncation point.
                            self.system_annotations.retain(|a| a.after_index <= idx);
                        }
                        self.pending_rewind = Some(position);
                        self.push_notification(
                            NotificationKind::Success,
                            format!("Rewound to message #{}", position),
                            Some(4),
                        );
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.rewind_flow.reject_confirm();
                }
                _ => {}
            },
        }
        false
    }

    pub(super) fn handle_global_search_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.global_search.close();
            }
            KeyCode::Enter => {
                if let Some(selected) = self.global_search.selected_ref() {
                    self.set_prompt_text(selected);
                }
                self.global_search.close();
            }
            KeyCode::Up => self.global_search.select_prev(),
            KeyCode::Down => self.global_search.select_next(),
            KeyCode::Backspace => {
                self.global_search.pop_char();
                self.refresh_global_search();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let c = self.shift_normalize(c, key.modifiers);
                self.global_search.push_char(c);
                self.refresh_global_search();
            }
            _ => {}
        }
        false
    }

    pub(super) fn handle_exit_key_confirmation(&mut self, mut key_char: char) {
        fn exit_message(key: char) -> &'static str {
            if key == 'c' {
                "Press Ctrl+C again to exit"
            } else {
                "Press Ctrl+D again to exit"
            }
        }

        // Check if we have an active warning within the timeout
        if let Some(warning_time) = self.last_exit_key_warning {
            if warning_time.elapsed().as_secs_f64() <= 2.0 {
                if self.exit_key_sequence_start == Some(key_char) {
                    // Matching key - exit
                    self.should_exit = true;
                    self.last_exit_key_warning = None;
                    self.exit_key_sequence_start = None;
                    return;
                }
                if let Some(other_key) = self.exit_key_sequence_start {
                    // Wrong key pressed - show message for the original key and reset timer
                    key_char = other_key;
                }
            }
        }

        // Start new sequence (or show message for wrong key)
        self.push_notification(NotificationKind::Info, exit_message(key_char).to_string(), Some(2));
        self.last_exit_key_warning = Some(std::time::Instant::now());
        self.exit_key_sequence_start = Some(key_char);
    }

    /// Whether a contextual keybinding action has anything to act on.
    /// Actions that do not apply leave the key to the hardcoded handlers.
    fn keybinding_action_applies(&self, action: &str) -> bool {
        match action {
            "editQueued" | "removeQueued" => self.pending_prompts().next().is_some(),
            // Idle Esc keeps its other meanings (vim, transcript focus). There
            // is no backtrack picker, so Esc-Esc on an idle prompt does nothing.
            "cancelTurn" => self.turn_running(),
            // Entering kb selection needs rendered transcript content to
            // select in; keep the key's ordinary meaning when the pane is
            // empty (welcome screen) or a turn is streaming. The selectable
            // area falls back to the full frame on the welcome screen, so
            // total_message_lines is the real "transcript exists" check.
            "enterSelection" => {
                !self.is_streaming
                    && self.total_message_lines.get() > 0
                    && self.voice_recorder.is_none()
            }
            _ => true,
        }
    }

    pub(super) fn handle_keybinding_action(&mut self, action: &str) -> bool {
        match action {
            "cancelTurn" => {
                self.interrupt_turn();
                false
            }
            "stopAllAgents" => {
                self.stop_all_agents_chord(std::time::Instant::now());
                false
            }
            "runInBackground" => {
                self.move_foreground_to_background();
                false
            }
            "interrupt" => {
                if self.turn_running() {
                    self.interrupt_turn();
                } else {
                    // Handle exit confirmation: require two exit key presses within 2 seconds.
                    // Always clear the prompt input on Ctrl+C.
                    if !self.prompt_input.is_empty() {
                        self.prompt_input.clear();
                        self.refresh_prompt_input();
                    }

                    let elapsed = self.last_exit_key_warning.map(|t| t.elapsed().as_secs_f64());
                    let is_valid = elapsed.map(|e| e <= 2.0).unwrap_or(false);

                    if self.last_exit_key_warning.is_some() && is_valid {
                        // A warning is active and within 2 seconds: exit.
                        self.should_exit = true;
                        self.last_exit_key_warning = None;
                        self.exit_key_sequence_start = None;
                    } else {
                        // First press or timeout expired: show exit confirmation.
                        self.push_notification(NotificationKind::Info, "Press Ctrl+C again to exit".to_string(), Some(2));
                        self.last_exit_key_warning = Some(std::time::Instant::now());
                        self.exit_key_sequence_start = Some('c');
                    }
                }
                false
            }
            "exit" => {
                if self.prompt_input.is_empty() {
                    self.should_exit = true;
                }
                false
            }
            "enterSelection" => {
                // `ctrl+x v` in Chat context. Gated in
                // keybinding_action_applies on a non-empty transcript pane,
                // not streaming, and no voice recorder.
                self.enter_kb_selection();
                false
            }
            "redraw" => false,
            // ---- Session browser (KeyContext::SessionBrowser) ----
            "startSessionFilter" => { self.session_browser.start_search(); false }
            "applySessionFilter" => { self.session_browser.confirm_search(); false }
            "clearSessionFilter" => { self.session_browser.clear_filter(); false }
            "eraseSessionFilter" => { self.session_browser.pop_filter_char(); false }
            "prevSession" => {
                self.session_browser.select_prev();
                false
            }
            "nextSession" => {
                self.session_browser.select_next();
                false
            }
            "prevSessionPage" => {
                self.session_browser.select_prev_page();
                false
            }
            "nextSessionPage" => {
                self.session_browser.select_next_page();
                false
            }
            "closeSessionBrowser" => {
                self.session_browser.close();
                false
            }
            "renameSession" => {
                self.session_browser.start_rename();
                false
            }
            "resumeSession" => {
                // Signal the main loop to swap in the selected session. The
                // loop drains `session_resume_pending` and performs the same
                // swap as the /resume command (load, replace messages, reset
                // file history and turn bookkeeping).
                if let Some(session) = self.session_browser.selected_session() {
                    self.session_resume_pending = Some(session.id.clone());
                    self.session_browser.close();
                }
                false
            }
            "toggleSessionPaths" => {
                self.session_browser.toggle_show_paths();
                self.status_message = Some(format!(
                    "Session paths {}.",
                    if self.session_browser.show_paths {
                        "shown"
                    } else {
                        "hidden"
                    }
                ));
                false
            }
            "toggleSessionPreview" => {
                self.session_browser.toggle_show_preview();
                false
            }
            "historySearch" => {
                let overlay = HistorySearchOverlay::open(&self.prompt_input.history);
                self.history_search_overlay = overlay;
                let mut hs = HistorySearch::new();
                hs.update_matches(&self.prompt_input.history);
                self.history_search = Some(hs);
                false
            }
            // `globalSearch` is the legacy/default action name and
            // `openSearch` is the live one; both open project search
            // (issue #495). Keep them aliased so old keybindings.json
            // files and the default ctrl+shift+f binding keep working.
            "openSearch" | "globalSearch" => {
                self.global_search.open();
                self.refresh_global_search();
                false
            }
            "submit" => {
                if !self.is_streaming {
                    if !self.prompt_input.suggestions.is_empty()
                        && self.prompt_input.suggestion_index.is_some()
                    {
                        self.accept_suggestion_for_submit()
                    } else {
                        true
                    }
                } else {
                    false
                }
            }
            "historyPrev" => {
                // Suggestions (slash commands or file refs) take priority over cursor/history.
                if !self.prompt_input.suggestions.is_empty()
                    && (self.prompt_input.text.starts_with('/') || self.prompt_input.has_active_file_ref())
                {
                    self.prompt_input.suggestion_prev();
                    self.refresh_prompt_input();
                } else {
                    let width = self.last_input_area.get().width.saturating_sub(4) as usize;
                    let moved = !self.prompt_input.text.is_empty()
                        && self.prompt_input.move_visual_up(width);
                    if !moved && !self.prompt_input.history.is_empty() {
                        self.prompt_input.history_up();
                    }
                    self.refresh_prompt_input();
                }
                false
            }
            "historyNext" => {
                // Suggestions (slash commands or file refs) take priority over cursor/history.
                if !self.prompt_input.suggestions.is_empty()
                    && (self.prompt_input.text.starts_with('/') || self.prompt_input.has_active_file_ref())
                {
                    self.prompt_input.suggestion_next();
                    self.refresh_prompt_input();
                } else {
                    let width = self.last_input_area.get().width.saturating_sub(4) as usize;
                    let moved = !self.prompt_input.text.is_empty()
                        && self.prompt_input.move_visual_down(width);
                    if !moved && self.prompt_input.history_pos.is_some() {
                        self.prompt_input.history_down();
                    }
                    self.refresh_prompt_input();
                }
                false
            }
            "goLineStart" => {
                if !self.is_streaming {
                    self.prompt_input.cursor = 0;
                    self.sync_legacy_prompt_fields();
                }
                false
            }
            "goLineEnd" => {
                if !self.is_streaming {
                    self.prompt_input.cursor = self.prompt_input.text.len();
                    self.sync_legacy_prompt_fields();
                }
                false
            }
            "killToStart" => {
                if !self.is_streaming {
                    self.prompt_input.kill_line_backward();
                    self.refresh_prompt_input();
                }
                false
            }
            "killWord" => {
                if !self.is_streaming {
                    self.prompt_input.kill_word_backward();
                    self.refresh_prompt_input();
                }
                false
            }
            "expandPaste" => {
                // Alt+E: expand the [Pasted text #N ...] placeholder at the
                // cursor (or the first one in the buffer) so the full pasted
                // body is visible and editable in place. Allowed while
                // streaming — the prompt stays editable for composing queued
                // messages.
                if self.prompt_input.expand_paste_ref_at_cursor() {
                    self.refresh_prompt_input();
                }
                false
            }
            "scrollUp" => {
                self.scroll_up_by(10);
                false
            }
            "scrollDown" => {
                let new_off = self.scroll_offset.saturating_sub(10);
                self.scroll_offset = new_off;
                if new_off == 0 {
                    self.auto_scroll = true;
                    self.new_messages_while_scrolled = 0;
                }
                false
            }
            "yes" => {
                self.permission_request = None;
                false
            }
            "no" => {
                self.permission_request = None;
                false
            }
            "prevOption" => {
                if let Some(pr) = self.permission_request.as_mut() {
                    if pr.selected_option > 0 {
                        pr.selected_option -= 1;
                    }
                }
                false
            }
            "nextOption" => {
                if let Some(pr) = self.permission_request.as_mut() {
                    if pr.selected_option + 1 < pr.options.len() {
                        pr.selected_option += 1;
                    }
                }
                false
            }
            "close" => {
                self.show_help = false;
                self.help_overlay.close();
                false
            }
            "select" => {
                // Legacy history search select
                if let Some(hs) = self.history_search.as_ref() {
                    if let Some(entry) = hs.current_entry(&self.prompt_input.history) {
                        self.set_prompt_text(entry.to_string());
                    }
                }
                self.history_search = None;
                self.history_search_overlay.close();
                false
            }
            "cancel" => {
                self.history_search = None;
                self.history_search_overlay.close();
                false
            }
            "prevResult" => {
                if let Some(hs) = self.history_search.as_mut() {
                    let count = hs.matches.len();
                    if count > 0 {
                        if hs.selected == 0 {
                            hs.selected = count - 1;
                        } else {
                            hs.selected -= 1;
                        }
                    }
                }
                self.history_search_overlay.select_prev();
                false
            }
            "nextResult" => {
                if let Some(hs) = self.history_search.as_mut() {
                    let count = hs.matches.len();
                    if count > 0 {
                        hs.selected = (hs.selected + 1) % count;
                    }
                }
                self.history_search_overlay.select_next();
                false
            }
            // ========== NEW KEYBINDING ACTIONS (Phase 1) ==========
            "clearLine" => {
                // Ctrl+L: Clear the current input line (like bash Ctrl+L)
                if !self.is_streaming {
                    self.prompt_input.text.clear();
                    self.prompt_input.cursor = 0;
                    self.refresh_prompt_input();
                }
                false
            }
            "deleteCharBefore" => {
                // Ctrl+H: Delete character before cursor (backspace equivalent)
                if !self.is_streaming {
                    self.prompt_input.backspace();
                    self.refresh_prompt_input();
                }
                false
            }
            "previousMessage" => {
                // Alt+←: Navigate to previous message in transcript
                self.scroll_up_by(5);
                false
            }
            "nextMessage" => {
                // Alt+→: Navigate to next message in transcript
                let new_off = self.scroll_offset.saturating_sub(5);
                self.scroll_offset = new_off;
                if new_off == 0 {
                    self.auto_scroll = true;
                }
                false
            }
            "jumpToNextError" => {
                // Ctrl+.: Jump to next error/issue in messages
                self.jump_to_next_error();
                false
            }
            "jumpToPreviousError" => {
                // Ctrl+Shift+.: Jump to previous error/issue in messages
                self.jump_to_previous_error();
                false
            }
            "reverseIndent" => {
                // Shift+Tab: Reverse indent (cycle permission mode)
                use claurst_core::config::PermissionMode;
                self.config.permission_mode = match self.config.permission_mode {
                    PermissionMode::Default => PermissionMode::AcceptEdits,
                    PermissionMode::AcceptEdits => PermissionMode::BypassPermissions,
                    PermissionMode::BypassPermissions => PermissionMode::Default,
                    PermissionMode::Plan => PermissionMode::Default,
                };
                let label = match self.config.permission_mode {
                    PermissionMode::Default => "Default permissions",
                    PermissionMode::AcceptEdits => "Accept-edits mode",
                    PermissionMode::BypassPermissions => "Bypass permissions (dangerous)",
                    PermissionMode::Plan => "Plan mode",
                };
                self.status_message = Some(label.to_string());
                false
            }
            "openHelp" => {
                // Alt+H: Open help (alternative to F1)
                self.show_help = !self.show_help;
                self.help_overlay.toggle();
                false
            }
            "openModelPicker" => {
                if !self.is_streaming {
                    self.intercept_slash_command("model");
                }
                false
            }
            "openCommandPalette" => {
                if !self.is_streaming {
                    self.command_palette.open();
                }
                false
            }
            "deleteWord" => {
                // Alt+D: Delete word forward
                if !self.is_streaming {
                    self.prompt_input.delete_word_at_cursor();
                    self.refresh_prompt_input();
                }
                false
            }
            "newline" => {
                // Shift+Enter: insert a literal newline into the prompt.
                if !self.is_streaming {
                    self.prompt_input.insert_newline();
                    self.refresh_prompt_input();
                }
                false
            }
            "editQueued" => {
                self.edit_last_pending();
                false
            }
            "removeQueued" => {
                self.remove_last_pending();
                false
            }
            "indent" if self.turn_running() && self.prompt_input.suggestions.is_empty() => {
                // Tab during a turn: queue the prompt as a new turn for after
                // this one ends (#444). Enter would steer it into this turn.
                let input = self.take_input();
                if !input.is_empty() {
                    self.queued_messages.push_back(input);
                }
                false
            }
            "indent" => {
                // Tab: cycle agent mode when prompt is empty, accept
                // slash-command suggestion otherwise.
                if !self.is_streaming {
                    if !self.prompt_input.suggestions.is_empty() {
                        if self.prompt_input.suggestion_index.is_none() {
                            self.prompt_input.suggestion_index = Some(0);
                        }
                        self.prompt_input.accept_suggestion();
                        self.refresh_prompt_input();
                    } else if self.prompt_input.is_empty() {
                        self.cycle_agent_mode();
                    self.rustle_look_down();
                    }
                }
                false
            }

            // ========== KEYBOARD TEXT SELECTION (Transcript context) ==========
            // All cursor state is content-anchored (line indices into the
            // rendered transcript), so selections survive scrolling and
            // resizes. Screen coordinates are projected at render time.
            "selectionUp" => {
                self.move_kb_cursor(-1);
                false
            }
            "selectionDown" => {
                self.move_kb_cursor(1);
                false
            }
            "selectionPageUp" => {
                let step = self.last_msg_area.get().height.max(1) as i32;
                self.move_kb_cursor(-step);
                false
            }
            "selectionPageDown" => {
                let step = self.last_msg_area.get().height.max(1) as i32;
                self.move_kb_cursor(step);
                false
            }
            "selectionGoStart" => {
                self.kb_cursor_line = 0;
                self.scroll_kb_cursor_into_view();
                false
            }
            "selectionGoEnd" => {
                self.kb_cursor_line = self.total_message_lines.get().saturating_sub(1);
                self.scroll_kb_cursor_into_view();
                false
            }
            "selectionCopy" => {
                self.copy_kb_selection();
                self.exit_kb_selection();
                false
            }
            "selectionCancel" => {
                self.exit_kb_selection();
                false
            }

            _ => false,
        }
    }

    // ========== KEYBOARD TEXT SELECTION HELPERS ============================
    //
    // The selection cursor is content-anchored: kb_cursor_line and
    // kb_anchor_line index the rendered transcript lines (0 = topmost),
    // independent of scroll position and pane geometry. Screen coordinates
    // are derived at render time (see render.rs), so the selection survives
    // scrolling. Width changes cancel because they rewrap content lines.

    /// Enter keyboard selection mode.
    /// Called from the `enterSelection` keybinding action (`ctrl+x v`, gated
    /// in keybinding_action_applies on a non-empty transcript pane).
    pub(super) fn enter_kb_selection(&mut self) {
        let area = self.last_selectable_area.get();
        if area.width == 0 || area.height == 0 {
            return;
        }
        self.kb_select_mode = true;
        self.kb_terminal_width = self.last_terminal_width.get();
        let total = self.total_message_lines.get();
        let top = if self.auto_scroll {
            total.saturating_sub(self.last_msg_area.get().height as usize)
        } else {
            self.last_max_scroll.get().saturating_sub(self.scroll_offset)
        };
        self.kb_cursor_line = top
            .saturating_add(self.last_msg_area.get().height as usize)
            .saturating_sub(1)
            .min(total.saturating_sub(1));
        self.kb_anchor_line = self.kb_cursor_line;
        self.status_message = Some("Selection mode: ↑↓ move · Enter copy · Esc cancel".to_string());
    }

    /// Width changes rewrap content lines, so retaining their indices could
    /// silently copy different text. Height-only changes keep the selection.
    pub fn handle_terminal_resize(&mut self, width: u16) {
        if self.kb_select_mode && width != self.kb_terminal_width {
            self.exit_kb_selection();
            self.status_message = Some("Selection cancelled: terminal width changed".into());
        }
    }

    /// Exit keyboard selection mode and clear selection state.
    pub(super) fn exit_kb_selection(&mut self) {
        self.kb_select_mode = false;
        self.clear_selection();
        // Drop the line cache: it is repopulated every frame while the mode
        // is active, so a stale cache from a previous session can never be
        // copied after re-entering on a changed transcript.
        self.kb_line_text.borrow_mut().clear();
    }

    /// The text of the current keyboard selection: the flattened lines from
    /// `kb_anchor_line` to `kb_cursor_line` (inclusive), from the render-time
    /// line cache. Empty when the cache has not been populated yet.
    /// Kept separate from the clipboard write so tests can assert the range
    /// math without a clipboard.
    pub(crate) fn kb_selection_text(&self) -> String {
        let start = self.kb_anchor_line.min(self.kb_cursor_line);
        let end = self.kb_anchor_line.max(self.kb_cursor_line);
        let lines = self.kb_line_text.borrow();
        if lines.is_empty() {
            // No render-time cache yet (entered before first render after
            // enabling the mode): fall back to the visible-selection text.
            self.selection_text.borrow().clone()
        } else {
            let from = start.min(lines.len().saturating_sub(1));
            let to = (end + 1).min(lines.len());
            lines[from..to]
                .iter()
                .map(|l| l.trim_end())
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    /// Copy the keyboard selection to the clipboard, if non-empty. The text
    /// comes from the render-time line cache (kb_line_text), so selections
    /// that extend past the viewport copy in full. Shared by the configurable selectionCopy bindings
    /// (Enter and Ctrl+C by default).
    pub(super) fn copy_kb_selection(&mut self) {
        let text = self.kb_selection_text();
        if !text.is_empty() {
            let copied = crate::image_paste::write_clipboard_text(&text);
            if copied {
                self.push_notification(
                    NotificationKind::Info,
                    "Copied to clipboard".to_string(),
                    Some(2),
                );
            }
        }
    }

    /// Move the keyboard selection cursor by `delta` content lines
    /// (negative = up). Clamps to the transcript content and scrolls the
    /// view to keep the cursor visible.
    pub(super) fn move_kb_cursor(&mut self, delta: i32) {
        let total = self.total_message_lines.get();
        if total == 0 {
            return;
        }
        let max_line = total - 1;
        let new_line = if delta < 0 {
            self.kb_cursor_line
                .saturating_sub(delta.unsigned_abs() as usize)
        } else {
            self.kb_cursor_line.saturating_add(delta as usize)
        };
        self.kb_cursor_line = new_line.min(max_line);
        self.scroll_kb_cursor_into_view();
    }

    /// Scroll so the kb cursor line is on screen.
    /// scroll_offset counts lines above the bottom (0 = pinned at bottom);
    /// the cursor's distance from the bottom line is
    /// `total - 1 - kb_cursor_line`.
    pub(super) fn scroll_kb_cursor_into_view(&mut self) {
        let total = self.total_message_lines.get();
        if total == 0 {
            return;
        }
        let visible = self.last_msg_area.get().height as usize;
        if visible == 0 {
            return;
        }
        self.kb_cursor_line = self.kb_cursor_line.min(total - 1);
        let max_scroll = self.last_max_scroll.get();
        let mut top = max_scroll.saturating_sub(self.scroll_offset.min(max_scroll));
        if self.kb_cursor_line < top {
            top = self.kb_cursor_line;
        } else if self.kb_cursor_line >= top.saturating_add(visible) {
            top = self.kb_cursor_line + 1 - visible;
        }
        self.scroll_offset = max_scroll.saturating_sub(top);
        self.auto_scroll = self.scroll_offset == 0;
    }

    /// Handle a key event while in legacy history-search mode.
    pub(super) fn handle_history_search_key(&mut self, key: KeyEvent) -> bool {
        let hs = match self.history_search.as_mut() {
            Some(h) => h,
            None => return false,
        };
        match key.code {
            KeyCode::Esc => {
                self.history_search = None;
                self.history_search_overlay.close();
            }
            KeyCode::Enter => {
                if let Some(entry) = hs.current_entry(&self.prompt_input.history) {
                    self.set_prompt_text(entry.to_string());
                }
                self.history_search = None;
                self.history_search_overlay.close();
            }
            KeyCode::Up => {
                let count = hs.matches.len();
                if count > 0 {
                    if hs.selected == 0 {
                        hs.selected = count - 1;
                    } else {
                        hs.selected -= 1;
                    }
                }
            }
            KeyCode::Down => {
                let count = hs.matches.len();
                if count > 0 {
                    hs.selected = (hs.selected + 1) % count;
                }
            }
            KeyCode::Backspace => {
                hs.query.pop();
                let history = self.prompt_input.history.clone();
                if let Some(hs) = self.history_search.as_mut() {
                    hs.update_matches(&history);
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                hs.query.push(c);
                let history = self.prompt_input.history.clone();
                if let Some(hs) = self.history_search.as_mut() {
                    hs.update_matches(&history);
                }
            }
            _ => {}
        }
        false
    }

    /// Handle a key event while a permission dialog is active.
    ///
    /// The decision itself (and any rule it saves) is applied by the event
    /// loop that owns the pending request; this only drives the dialog and
    /// closes it once an option is confirmed.
    pub(super) fn handle_permission_key(&mut self, key: KeyEvent) {
        let Some(pr) = self.permission_request.as_mut() else {
            return;
        };
        if crate::dialogs::handle_permission_key(pr, key) {
            self.permission_request = None;
        }
    }

    pub(super) fn prompt_can_accept_selection_paste(&self) -> bool {
        !self.is_streaming
            && self.permission_request.is_none()
            && !self.history_search_overlay.visible
            && self.history_search.is_none()
            && !matches!(
                self.prompt_input.vim_mode,
                crate::prompt_input::VimMode::Normal
                    | crate::prompt_input::VimMode::Visual
                    | crate::prompt_input::VimMode::VisualBlock
            )
    }

    pub(super) fn paste_primary_into_prompt(&mut self) -> bool {
        if !self.prompt_can_accept_selection_paste() {
            return false;
        }

        if let Some(text) = crate::image_paste::read_primary_text()
            .or_else(crate::image_paste::read_clipboard_text)
        {
            self.focus = FocusTarget::Input;
            self.clear_selection();
            self.prompt_input.paste(&text);
            self.refresh_prompt_input();
            return true;
        }

        false
    }

    /// Handle a paste data string (from `Event::Paste` or Ctrl+V text fallback).
    ///
    /// If the pasted text resolves to an existing filesystem path:
    ///   - image files (png/jpg/gif/webp/bmp) → added as an image attachment pill
    ///   - other files → inserted as `@path` mention text
    ///
    /// Otherwise the text goes through the normal `prompt_input.paste()` path
    /// which applies the multi-line summary placeholder for large pastes.
    pub fn handle_paste_data(&mut self, data: String) {
        // Pasted text goes to the prompt: a focused agent panel lets go so
        // the next Enter submits it instead of opening an agent.
        self.agents_panel.blur();
        if self.session_browser.visible
            && self.session_browser.mode == crate::session_browser::SessionBrowserMode::Search
        {
            for c in data.chars() {
                let c = if c == '\n' || c == '\r' { ' ' } else { c };
                if !c.is_control() {
                    self.session_browser.push_filter_char(c);
                }
            }
            return;
        }
        use crate::prompt_input::detect_pasted_path;
        use crate::image_paste::PastedImage;

        if let Some(path) = detect_pasted_path(&data) {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            let is_image = matches!(
                ext.as_deref(),
                Some("png") | Some("jpg") | Some("jpeg") | Some("gif") | Some("webp") | Some("bmp")
            );
            if is_image {
                let label = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("image")
                    .to_string();
                let img = PastedImage { path, label: label.clone(), dimensions: None };
                self.prompt_input.add_image(img);
                self.push_notification(
                    crate::notifications::NotificationKind::Info,
                    format!("Image attached: {}", label),
                    Some(3),
                );
            } else {
                // Non-image file: insert as an @mention so the path is visible
                // but clearly marked as a file reference.
                let mention = format!("@{}", path.display());
                self.prompt_input.paste(&mention);
            }
        } else {
            self.prompt_input.paste(&data);
        }
    }

    /// Gate for paste-burst detection in the live CLI event loop: keystrokes
    /// are currently flowing into the prompt (no modal is capturing input and
    /// vim is in insert mode). Streaming does NOT disable it — the prompt
    /// stays editable during a turn for queued composition, and a raw-key
    /// paste flood must be captured there too instead of submitting on every
    /// pasted newline.
    pub fn paste_burst_allowed(&self) -> bool {
        !self.any_modal_open()
            && self.prompt_input.vim_mode == crate::prompt_input::VimMode::Insert
    }

    /// Drain any immediately-available key events from the crossterm event
    /// queue (zero-timeout poll) and return them alongside `first` as a single
    /// pasted string if the burst is large enough to be a paste.
    ///
    /// On Windows Terminal, Ctrl+V causes the terminal emulator to write the
    /// clipboard content directly to stdin as raw character events — every
    /// newline becomes an Enter keypress and stray `v` characters trigger
    /// voice PTT.  Because a paste dumps ALL characters into the queue at
    /// once, a zero-timeout drain immediately after the first character
    /// reliably yields 3+ chars for any non-trivial paste, while normal
    /// keyboard typing (even at 120 WPM) almost never queues more than one
    /// char in the same 50 ms window.
    ///
    /// Returns `Some(text)` when a paste burst is detected (caller should
    /// route through `handle_paste_data`).  Returns `None` for a normal
    /// single keystroke.  If a non-character key is encountered while
    /// draining, it is stored in `self.pending_key` and will be replayed at
    /// the top of the next event-loop iteration.
    pub fn try_detect_paste_burst(
        &mut self,
        first: char,
    ) -> Option<String> {
        use crossterm::event::{Event, KeyCode, KeyEventKind};

        // Minimum number of chars (including `first`) to classify as a paste.
        // Two or more is enough: at 120 WPM the inter-key interval is ~60 ms,
        // so a second char in the same zero-timeout drain is extremely unlikely
        // from a human typist but guaranteed from a clipboard paste.
        const BURST_THRESHOLD: usize = 2;

        // Quick exit: don't bother if nothing is queued immediately.
        if !crossterm::event::poll(std::time::Duration::ZERO).unwrap_or(false) {
            return None;
        }

        let mut buf = String::new();
        buf.push(first);

        while let Ok(true) = crossterm::event::poll(std::time::Duration::ZERO) {
            match crossterm::event::read() {
                Ok(Event::Key(k)) => {
                    // Windows emits Press+Release pairs for every keystroke,
                    // so Release events are interleaved with the flood — skip
                    // them instead of treating them as end-of-burst (which
                    // capped every burst at a single character).
                    if k.kind != KeyEventKind::Press {
                        continue;
                    }
                    match k.code {
                        // A raw LF (0x0A) in the flood arrives as Ctrl+J —
                        // map it back to a newline or Unix pastes lose their
                        // line breaks (they'd insert a literal 'j').
                        KeyCode::Char('j')
                            if k.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) =>
                        {
                            buf.push('\n')
                        }
                        KeyCode::Char(c) => buf.push(c),
                        // A raw CR (0x0D) arrives as Enter. Push '\r', not
                        // '\n': normalize_newlines() collapses CRLF pairs and
                        // lone CRs later, so CRLF pastes (Windows) don't end
                        // up with doubled line breaks.
                        KeyCode::Enter => buf.push('\r'),
                        // Raw tabs are indentation in pasted code; ending the
                        // burst on them would truncate the paste and replay
                        // Tab as a completion keypress.
                        KeyCode::Tab => buf.push('\t'),
                        _ => {
                            // Non-character key — save it for replay.
                            self.pending_key = Some(k);
                            break;
                        }
                    }
                }
                // Non-key event (mouse, resize, …) — leave in queue by
                // not reading it; we already checked poll() so it will
                // be re-read next iteration. But we already read it, so
                // we just break (the event is consumed but benign).
                _ => break,
            }
        }

        if buf.chars().count() >= BURST_THRESHOLD {
            Some(buf)
        } else {
            None
        }
    }

}
