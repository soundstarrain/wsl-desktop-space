use std::collections::{BTreeMap, BTreeSet};

use wsldesk_core::config::{InputConfig, InputMode};
use wsldesk_core::rpc::{AltTabRoute, SessionInput, SuperKeyRoute};
use wsldesk_core::shortcut::{Modifiers, ShortcutAction, ShortcutKey};
use wsldesk_vdesk::Direction;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Key(u16);

impl Key {
    pub const TAB: Self = Self(0x09);
    pub const ESCAPE: Self = Self(0x1b);
    pub const LEFT: Self = Self(0x25);
    pub const RIGHT: Self = Self(0x27);
    pub const D: Self = Self(0x44);
    pub const LEFT_WIN: Self = Self(0x5b);
    pub const RIGHT_WIN: Self = Self(0x5c);
    pub const F14: Self = Self(0x7d);
    pub const F19: Self = Self(0x82);
    pub const F20: Self = Self(0x83);
    pub const F24: Self = Self(0x87);
    pub const LEFT_SHIFT: Self = Self(0xa0);
    pub const RIGHT_SHIFT: Self = Self(0xa1);
    pub const LEFT_CTRL: Self = Self(0xa2);
    pub const RIGHT_CTRL: Self = Self(0xa3);
    pub const LEFT_ALT: Self = Self(0xa4);
    pub const RIGHT_ALT: Self = Self(0xa5);
    const START_MENU_MASK: Self = Self::from_virtual_key(0xe8);

    /// The hook normalizes generic modifiers to their left/right virtual key.
    pub const fn from_virtual_key(virtual_key: u16) -> Self {
        Self(virtual_key)
    }

    pub const fn virtual_key(self) -> u16 {
        self.0
    }

    fn is_win(self) -> bool {
        matches!(self, Self::LEFT_WIN | Self::RIGHT_WIN)
    }

    fn is_passed_modifier(self) -> bool {
        matches!(
            self,
            Self::LEFT_SHIFT
                | Self::RIGHT_SHIFT
                | Self::LEFT_CTRL
                | Self::RIGHT_CTRL
                | Self::LEFT_ALT
                | Self::RIGHT_ALT
        )
    }

    fn shortcut_key(self) -> Option<ShortcutKey> {
        use ShortcutKey as Chord;
        let key = match self.0 {
            0x08 => Chord::Backspace,
            0x09 => Chord::Tab,
            0x0d => Chord::Enter,
            0x1b => Chord::Escape,
            0x20 => Chord::Space,
            0x21 => Chord::PageUp,
            0x22 => Chord::PageDown,
            0x23 => Chord::End,
            0x24 => Chord::Home,
            0x25 => Chord::Left,
            0x26 => Chord::Up,
            0x27 => Chord::Right,
            0x28 => Chord::Down,
            0x2c => Chord::PrintScreen,
            0x2d => Chord::Insert,
            0x2e => Chord::Delete,
            value @ 0x30..=0x39 => Chord::Digit((value - 0x30) as u8),
            value @ 0x41..=0x5a => Chord::Letter(char::from(value as u8)),
            value @ 0x70..=0x87 => Chord::Function((value - 0x70 + 1) as u8),
            _ => return None,
        };
        Some(key)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyState {
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyEvent {
    pub key: Key,
    pub state: KeyState,
    /// Set only for the host's tagged SendInput events, so they reach Windows
    /// or MSRDC without being remapped again.
    pub injected_by_arbiter: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CaptureContext {
    pub linux_desktop_active: bool,
    pub rail_foreground: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookDisposition {
    PassThrough,
    Suppress,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyRemapTable {
    pub alt_tab_target: Key,
    pub super_target: Key,
    pub delay_super_down: bool,
}

impl Default for KeyRemapTable {
    fn default() -> Self {
        Self {
            alt_tab_target: Key::F19,
            super_target: Key::F24,
            delay_super_down: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyAction {
    Inject { key: Key, state: KeyState },
    SwitchDesktop(Direction),
    EmergencyEscape,
    ReturnToWindows,
    ActivateShortcut(ShortcutAction),
}

pub type KeyEdge = (Key, KeyState);

#[derive(Debug, Eq, PartialEq)]
pub struct KeyDecision {
    pub disposition: HookDisposition,
    /// Submit injections in order. Dispatch desktop and RPC actions on the host pump.
    pub actions: Vec<KeyAction>,
}

impl KeyDecision {
    fn pass() -> Self {
        Self {
            disposition: HookDisposition::PassThrough,
            actions: Vec::new(),
        }
    }

    fn suppress(actions: Vec<KeyAction>) -> Self {
        Self {
            disposition: HookDisposition::Suppress,
            actions,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeldRoute {
    Passed,
    PassedModifier,
    Mapped(Key),
    Super,
    Injected,
    Consumed,
}

#[derive(Debug, Default)]
pub(crate) struct DeliveredKeys(BTreeSet<Key>);

impl DeliveredKeys {
    fn contains(&self, key: Key) -> bool {
        self.0.contains(&key)
    }

    pub(crate) fn keys(&self) -> Vec<Key> {
        self.0.iter().copied().collect()
    }

    fn record(&mut self, key: Key, state: KeyState) {
        match state {
            KeyState::Down => self.0.insert(key),
            KeyState::Up => self.0.remove(&key),
        };
    }

    pub(crate) fn releases(&self) -> Vec<KeyEdge> {
        let mut keys = self.keys();
        // Release ordinary keys before the modifiers used to deliver them.
        keys.sort_by_key(|key| key.is_passed_modifier() || key.is_win());
        let mut edges = Vec::new();
        if keys.iter().any(|key| key.is_win()) {
            // Windows saw a Win down. Mask its Start-menu tap before releasing
            // Win, including when cleanup retries a partially sent batch.
            edges.extend([
                (Key::START_MENU_MASK, KeyState::Down),
                (Key::START_MENU_MASK, KeyState::Up),
            ]);
            keys.retain(|&key| key != Key::START_MENU_MASK);
        }
        edges.extend(keys.into_iter().map(|key| (key, KeyState::Up)));
        edges
    }

    /// Returns the index of the first unsent edge. Even if the compensating
    /// batch fails, the ledger contains exactly the downs still outstanding.
    #[cfg(any(windows, test))]
    pub(crate) fn send(
        &mut self,
        edges: &[KeyEdge],
        mut send: impl FnMut(&[KeyEdge]) -> usize,
    ) -> Result<(), usize> {
        if edges.is_empty() {
            return Ok(());
        }
        let sent = send(edges).min(edges.len());
        let before = (sent < edges.len()).then(|| self.0.clone());
        for &(key, state) in &edges[..sent] {
            self.record(key, state);
        }
        let Some(before) = before else {
            return Ok(());
        };
        let mut net_down: BTreeSet<_> = self.0.difference(&before).copied().collect();
        let rollback: Vec<_> = edges[..sent]
            .iter()
            .rev()
            .filter_map(|&(key, _)| net_down.remove(&key).then_some((key, KeyState::Up)))
            .collect();
        if !rollback.is_empty() {
            let rolled_back = send(&rollback).min(rollback.len());
            for &(key, state) in &rollback[..rolled_back] {
                self.record(key, state);
            }
        }
        Err(sent)
    }
}

#[derive(Debug)]
pub struct KeyboardArbiter {
    config: InputConfig,
    remap: KeyRemapTable,
    input: SessionInput,
    context: CaptureContext,
    suspended: bool,
    super_tap: bool,
    held: BTreeMap<Key, HeldRoute>,
    pub(crate) delivered: DeliveredKeys,
}

impl KeyboardArbiter {
    pub fn new(config: InputConfig) -> Self {
        Self::with_remap(config, KeyRemapTable::default())
    }

    pub fn with_remap(config: InputConfig, remap: KeyRemapTable) -> Self {
        Self {
            config,
            remap,
            input: SessionInput::default(),
            context: CaptureContext::default(),
            suspended: false,
            super_tap: false,
            held: BTreeMap::new(),
            delivered: DeliveredKeys::default(),
        }
    }

    pub fn for_session(config: InputConfig, input: SessionInput, delay_super_down: bool) -> Self {
        let mut arbiter = Self::with_remap(
            config,
            KeyRemapTable {
                delay_super_down,
                ..KeyRemapTable::default()
            },
        );
        arbiter.set_session_input(input);
        arbiter
    }

    pub(crate) fn set_session_input(&mut self, input: SessionInput) {
        self.input = input;
        self.remap.alt_tab_target = if input.alt_tab == AltTabRoute::F14 {
            Key::F14
        } else {
            Key::F19
        };
    }

    pub fn set_context(&mut self, context: CaptureContext) -> Vec<KeyAction> {
        let was_active = self.takeover_active();
        self.context = context;
        match (was_active, self.takeover_active()) {
            (true, false) => self.release_capture_keys(),
            (false, true) => {
                self.adopt_held_modifiers();
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    pub fn takeover_active(&self) -> bool {
        self.context.linux_desktop_active
            && self.context.rail_foreground
            && !self.suspended
            && self.config.mode != InputMode::Passthrough
    }

    pub fn resume_takeover(&mut self) {
        self.suspended = false;
        if self.takeover_active() {
            self.adopt_held_modifiers();
        }
    }

    pub fn handle(&mut self, event: KeyEvent) -> KeyDecision {
        self.handle_with_alt_context(event, false)
    }

    pub(crate) fn handle_with_alt_context(
        &mut self,
        event: KeyEvent,
        alt_down: bool,
    ) -> KeyDecision {
        if event.injected_by_arbiter {
            return KeyDecision::pass();
        }
        match event.state {
            KeyState::Down => self.key_down(event.key, alt_down),
            KeyState::Up => self.key_up(event.key),
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn retain_current_actions(&self, actions: &mut Vec<KeyAction>, current: bool) {
        if !current {
            let returning = actions.contains(&KeyAction::ReturnToWindows);
            actions.retain(|action| match *action {
                KeyAction::Inject {
                    key: Key::START_MENU_MASK,
                    ..
                } if returning => true,
                KeyAction::Inject {
                    key,
                    state: KeyState::Up,
                } => self.delivered.contains(key),
                KeyAction::EmergencyEscape | KeyAction::ReturnToWindows => true,
                _ => false,
            });
        }
    }

    fn key_down(&mut self, key: Key, alt_down: bool) -> KeyDecision {
        if let Some(route) = self.held.get(&key) {
            return match route {
                HeldRoute::Passed | HeldRoute::PassedModifier => KeyDecision::pass(),
                HeldRoute::Mapped(target) => {
                    KeyDecision::suppress(vec![inject(*target, KeyState::Down)])
                }
                HeldRoute::Injected => KeyDecision::suppress(vec![inject(key, KeyState::Down)]),
                HeldRoute::Super | HeldRoute::Consumed => KeyDecision::suppress(Vec::new()),
            };
        }

        let shortcut_key = key.shortcut_key();
        if let Some(shortcut_key) = shortcut_key {
            let mut physical = self.modifiers(true);
            physical.alt |= alt_down;
            if key == Key::D && physical.win && !physical.ctrl && !physical.alt && !physical.shift {
                if self.context.linux_desktop_active {
                    return self.return_to_windows();
                }
                self.held.insert(key, HeldRoute::Passed);
                return KeyDecision::pass();
            }
            if (shortcut_key == ShortcutKey::Escape
                && physical.ctrl
                && physical.alt
                && physical.shift)
                || self
                    .config
                    .emergency_escape_shortcut
                    .matches(physical, shortcut_key)
            {
                self.suspended = true;
                let mut actions = self.release_capture_keys();
                self.held.insert(key, HeldRoute::Consumed);
                actions.push(KeyAction::EmergencyEscape);
                return KeyDecision::suppress(actions);
            }
        }

        if !self.takeover_active() {
            self.held.insert(key, HeldRoute::Passed);
            return KeyDecision::pass();
        }

        let modifiers = self.modifiers(false);
        let win = self
            .held
            .iter()
            .find_map(|(&source, &route)| (route == HeldRoute::Super).then_some(source));
        if key.is_win()
            && self.config.mode == InputMode::DeepTakeover
            && self.config.forward_win_key
            && self.input.super_key != SuperKeyRoute::Native
        {
            self.held.insert(key, HeldRoute::Super);
            if win.is_some() {
                return KeyDecision::suppress(Vec::new());
            }
            self.super_tap = !modifiers.ctrl && !modifiers.alt && !modifiers.shift;
            if self.input.super_key == SuperKeyRoute::F24 && !self.remap.delay_super_down {
                return KeyDecision::suppress(vec![inject(
                    self.remap.super_target,
                    KeyState::Down,
                )]);
            }
            return KeyDecision::suppress(Vec::new());
        }

        if win.is_some() {
            self.super_tap = false;
        }
        if key.is_passed_modifier() {
            self.held.insert(key, HeldRoute::PassedModifier);
            self.delivered.record(key, KeyState::Down);
            return KeyDecision::pass();
        }

        if let Some(win) = win {
            if modifiers.ctrl
                && !modifiers.shift
                && !modifiers.alt
                && let Some(direction) = match key {
                    Key::LEFT => Some(Direction::Left),
                    Key::RIGHT => Some(Direction::Right),
                    _ => None,
                }
            {
                let mut actions = self.release_capture_keys();
                self.held.insert(key, HeldRoute::Consumed);
                actions.push(KeyAction::SwitchDesktop(direction));
                return KeyDecision::suppress(actions);
            }
            if key == Key::TAB && !modifiers.ctrl && !modifiers.alt && !modifiers.shift {
                return self.replay_windows_chord(win, key);
            }
        }
        if shortcut_key.is_some_and(|key| {
            self.config
                .passthrough_windows_shortcuts
                .iter()
                .any(|shortcut| shortcut.matches(modifiers, key))
        }) {
            if let Some(win) = win {
                return self.replay_windows_chord(win, key);
            }
            self.held.insert(key, HeldRoute::Passed);
            return KeyDecision::pass();
        }

        // LLKHF_ALTDOWN also describes AltGr. Only a tracked Alt can select
        // the switcher, and a physical LeftCtrl+RightAlt stays AltGr through cleanup.
        let altgr = self.held.contains_key(&Key::LEFT_CTRL)
            && (self.held.contains_key(&Key::RIGHT_ALT)
                || (alt_down && !self.held.contains_key(&Key::LEFT_ALT)));
        if key == Key::TAB
            && modifiers.alt
            && !modifiers.win
            && !modifiers.ctrl
            && !altgr
            && self.config.forward_alt_tab
        {
            match self.input.alt_tab {
                AltTabRoute::F19 | AltTabRoute::F14 => {
                    let target = self.remap.alt_tab_target;
                    self.held.insert(key, HeldRoute::Mapped(target));
                    return KeyDecision::suppress(vec![inject(target, KeyState::Down)]);
                }
                AltTabRoute::Kglobalaccel => {
                    let action = if modifiers.shift {
                        ShortcutAction::TaskSwitchPrevious
                    } else {
                        ShortcutAction::TaskSwitchNext
                    };
                    self.held.insert(key, HeldRoute::Consumed);
                    return KeyDecision::suppress(vec![KeyAction::ActivateShortcut(action)]);
                }
                AltTabRoute::Native => {}
            }
        }

        let super_key = self.remap.super_target;
        if win.is_some()
            && self.input.super_key == SuperKeyRoute::F24
            && !self.delivered.contains(super_key)
        {
            self.held.insert(key, HeldRoute::Injected);
            // Reinject the trigger in the same batch so MSRDC receives Super first.
            return KeyDecision::suppress(vec![
                inject(super_key, KeyState::Down),
                inject(key, KeyState::Down),
            ]);
        }
        self.held.insert(key, HeldRoute::Passed);
        KeyDecision::pass()
    }

    fn key_up(&mut self, key: Key) -> KeyDecision {
        let route = self.held.remove(&key);
        match route {
            Some(HeldRoute::Mapped(target)) => self.mapped_up(target),
            Some(HeldRoute::Injected) => self.mapped_up(key),
            Some(HeldRoute::Super) => {
                if self.held.values().any(|route| *route == HeldRoute::Super) {
                    return KeyDecision::suppress(Vec::new());
                }
                let tap = std::mem::take(&mut self.super_tap);
                let target = self.remap.super_target;
                if self.delivered.contains(target) {
                    return self.mapped_up(target);
                }
                let actions = match (tap, self.input.super_key) {
                    (true, SuperKeyRoute::F24) => {
                        vec![inject(target, KeyState::Down), inject(target, KeyState::Up)]
                    }
                    (true, SuperKeyRoute::LauncherDbus) => vec![KeyAction::ActivateShortcut(
                        ShortcutAction::LauncherActivate,
                    )],
                    _ => Vec::new(),
                };
                KeyDecision::suppress(actions)
            }
            Some(HeldRoute::Consumed) => KeyDecision::suppress(Vec::new()),
            _ => {
                if key.is_passed_modifier() {
                    self.delivered.record(key, KeyState::Up);
                }
                KeyDecision::pass()
            }
        }
    }

    fn mapped_up(&self, target: Key) -> KeyDecision {
        KeyDecision::suppress(
            self.delivered
                .contains(target)
                .then(|| inject(target, KeyState::Up))
                .into_iter()
                .collect(),
        )
    }

    fn replay_windows_chord(&mut self, win: Key, key: Key) -> KeyDecision {
        self.held.insert(key, HeldRoute::Consumed);
        for route in self.held.values_mut() {
            if *route == HeldRoute::Super {
                *route = HeldRoute::Consumed;
            }
        }
        let mut actions = self.mapped_up(self.remap.super_target).actions;
        actions.extend([
            inject(win, KeyState::Down),
            inject(key, KeyState::Down),
            inject(key, KeyState::Up),
            inject(win, KeyState::Up),
        ]);
        KeyDecision::suppress(actions)
    }

    fn return_to_windows(&mut self) -> KeyDecision {
        for win in [Key::LEFT_WIN, Key::RIGHT_WIN] {
            if matches!(
                self.held.get(&win),
                Some(HeldRoute::Passed | HeldRoute::PassedModifier)
            ) {
                self.held.insert(win, HeldRoute::Consumed);
                self.delivered.record(win, KeyState::Down);
            }
        }
        let mut actions = self.release_capture_keys();
        self.held.insert(Key::D, HeldRoute::Consumed);
        actions.push(KeyAction::ReturnToWindows);
        KeyDecision::suppress(actions)
    }

    fn release_capture_keys(&mut self) -> Vec<KeyAction> {
        self.super_tap = false;
        for route in self.held.values_mut() {
            if *route != HeldRoute::Passed {
                *route = HeldRoute::Consumed;
            }
        }
        self.delivered
            .releases()
            .into_iter()
            .map(|(key, state)| inject(key, state))
            .collect()
    }

    fn adopt_held_modifiers(&mut self) {
        for (&key, route) in &mut self.held {
            if key.is_passed_modifier() && *route == HeldRoute::Passed {
                *route = HeldRoute::PassedModifier;
                self.delivered.record(key, KeyState::Down);
            }
        }
    }

    fn modifiers(&self, include_consumed: bool) -> Modifiers {
        let held = |key| {
            self.held
                .get(&key)
                .is_some_and(|route| include_consumed || *route != HeldRoute::Consumed)
        };
        Modifiers {
            ctrl: held(Key::LEFT_CTRL) || held(Key::RIGHT_CTRL),
            alt: held(Key::LEFT_ALT) || held(Key::RIGHT_ALT),
            shift: held(Key::LEFT_SHIFT) || held(Key::RIGHT_SHIFT),
            win: held(Key::LEFT_WIN) || held(Key::RIGHT_WIN),
        }
    }
}

fn inject(key: Key, state: KeyState) -> KeyAction {
    KeyAction::Inject { key, state }
}

#[cfg(test)]
mod tests {
    use super::{
        KeyState::{Down, Up},
        *,
    };

    const ACTIVE: CaptureContext = CaptureContext {
        linux_desktop_active: true,
        rail_foreground: true,
    };
    const L: Key = Key::from_virtual_key(0x4c);
    const S: Key = Key::from_virtual_key(0x53);

    fn new_active(config: InputConfig) -> KeyboardArbiter {
        let remap = KeyRemapTable {
            delay_super_down: false,
            ..Default::default()
        };
        let mut arbiter = KeyboardArbiter::with_remap(config, remap);
        assert!(arbiter.set_context(ACTIVE).is_empty());
        arbiter
    }

    fn key(arbiter: &mut KeyboardArbiter, key: Key, state: KeyState) -> KeyDecision {
        let decision = arbiter.handle(KeyEvent {
            key,
            state,
            injected_by_arbiter: false,
        });
        deliver(arbiter, &decision.actions);
        decision
    }

    fn deliver(arbiter: &mut KeyboardArbiter, actions: &[KeyAction]) {
        let edges: Vec<_> = actions
            .iter()
            .filter_map(|action| match *action {
                KeyAction::Inject { key, state } => Some((key, state)),
                _ => None,
            })
            .collect();
        arbiter.delivered.send(&edges, <[KeyEdge]>::len).unwrap();
    }

    #[test]
    fn f19_f14_route_down_repeat_up() {
        for target in [Key::F19, Key::F14] {
            let mut arbiter = KeyboardArbiter::with_remap(
                InputConfig::default(),
                KeyRemapTable {
                    alt_tab_target: target,
                    ..Default::default()
                },
            );
            arbiter.set_context(ACTIVE);
            key(&mut arbiter, Key::LEFT_ALT, Down);
            assert_eq!(
                key(&mut arbiter, Key::TAB, Down).actions,
                [inject(target, Down)]
            );
            assert_eq!(
                key(&mut arbiter, Key::TAB, Down).actions,
                [inject(target, Down)]
            );
            assert_eq!(
                key(&mut arbiter, Key::TAB, Up).actions,
                [inject(target, Up)]
            );
            key(&mut arbiter, Key::LEFT_ALT, Up);
            assert!(arbiter.delivered.keys().is_empty());
        }
    }

    #[test]
    fn altgr_is_not_switcher() {
        let mut arbiter = KeyboardArbiter::for_session(
            InputConfig::default(),
            SessionInput {
                alt_tab: AltTabRoute::Kglobalaccel,
                ..Default::default()
            },
            true,
        );
        arbiter.set_context(ACTIVE);
        let tab = KeyEvent {
            key: Key::TAB,
            state: Down,
            injected_by_arbiter: false,
        };
        key(&mut arbiter, Key::LEFT_CTRL, Down);
        assert_eq!(
            arbiter.handle_with_alt_context(tab, true),
            KeyDecision::pass()
        );
        key(&mut arbiter, Key::TAB, Up);
        key(&mut arbiter, Key::RIGHT_ALT, Down);
        assert_eq!(
            arbiter.handle_with_alt_context(tab, true),
            KeyDecision::pass()
        );
        key(&mut arbiter, Key::TAB, Up);
        key(&mut arbiter, Key::RIGHT_ALT, Up);
        key(&mut arbiter, Key::LEFT_CTRL, Up);
        assert_eq!(
            arbiter.handle_with_alt_context(tab, true),
            KeyDecision::pass()
        );
        key(&mut arbiter, Key::TAB, Up);
        key(&mut arbiter, Key::LEFT_ALT, Down);
        assert_eq!(
            arbiter.handle_with_alt_context(tab, true).actions,
            [KeyAction::ActivateShortcut(ShortcutAction::TaskSwitchNext)]
        );
    }

    #[test]
    fn win_e_injection_order() {
        let mut arbiter = KeyboardArbiter::new(InputConfig::default());
        arbiter.set_context(ACTIVE);
        let e = Key::from_virtual_key(0x45);
        assert_eq!(
            key(&mut arbiter, Key::LEFT_WIN, Down),
            KeyDecision::suppress(Vec::new())
        );
        assert_eq!(
            key(&mut arbiter, e, Down).actions,
            [inject(Key::F24, Down), inject(e, Down)]
        );
        assert_eq!(key(&mut arbiter, e, Up).actions, [inject(e, Up)]);
        assert_eq!(
            key(&mut arbiter, Key::LEFT_WIN, Up).actions,
            [inject(Key::F24, Up)]
        );
        assert!(arbiter.delivered.keys().is_empty());
    }

    #[test]
    fn win_d_returns_to_windows_from_deep_takeover_without_suspending() {
        for (super_key, delay_super_down) in [
            (SuperKeyRoute::F24, true),
            (SuperKeyRoute::F24, false),
            (SuperKeyRoute::LauncherDbus, true),
        ] {
            let mut arbiter = KeyboardArbiter::for_session(
                InputConfig::default(),
                SessionInput {
                    super_key,
                    ..Default::default()
                },
                delay_super_down,
            );
            arbiter.set_context(ACTIVE);
            assert_eq!(
                key(&mut arbiter, Key::LEFT_WIN, Down).disposition,
                HookDisposition::Suppress
            );
            let mut actions = Vec::new();
            if super_key == SuperKeyRoute::F24 && !delay_super_down {
                actions.push(inject(Key::F24, Up));
            }
            actions.push(KeyAction::ReturnToWindows);
            assert_eq!(
                key(&mut arbiter, Key::D, Down),
                KeyDecision::suppress(actions)
            );
            for (keycode, state) in [(Key::D, Down), (Key::D, Up), (Key::LEFT_WIN, Up)] {
                assert_eq!(
                    key(&mut arbiter, keycode, state),
                    KeyDecision::suppress(Vec::new())
                );
            }
            assert!(arbiter.delivered.keys().is_empty());
            arbiter.set_context(CaptureContext::default());
            arbiter.set_context(ACTIVE);
            assert!(arbiter.takeover_active());
        }
    }

    #[test]
    fn win_d_returns_to_windows_during_splash_passthrough_unfocused_and_suspended() {
        for (mode, rail_foreground, forward_win_key, suspended) in [
            (InputMode::DeepTakeover, false, true, false),
            (InputMode::Passthrough, true, true, false),
            (InputMode::AltTabOnly, true, true, false),
            (InputMode::DeepTakeover, true, false, false),
            (InputMode::DeepTakeover, true, true, true),
        ] {
            let mut arbiter = KeyboardArbiter::new(InputConfig {
                mode,
                forward_win_key,
                ..InputConfig::default()
            });
            arbiter.suspended = suspended;
            arbiter.set_context(CaptureContext {
                rail_foreground,
                ..ACTIVE
            });
            for win in [Key::LEFT_WIN, Key::RIGHT_WIN] {
                assert_eq!(key(&mut arbiter, win, Down), KeyDecision::pass());
            }
            let mut decision = arbiter.handle(KeyEvent {
                key: Key::D,
                state: Down,
                injected_by_arbiter: false,
            });
            arbiter.retain_current_actions(&mut decision.actions, false);
            assert_eq!(
                decision,
                KeyDecision::suppress(vec![
                    inject(Key::START_MENU_MASK, Down),
                    inject(Key::START_MENU_MASK, Up),
                    inject(Key::LEFT_WIN, Up),
                    inject(Key::RIGHT_WIN, Up),
                    KeyAction::ReturnToWindows,
                ])
            );
            if suspended {
                let edges = arbiter.delivered.releases();
                assert_eq!(arbiter.delivered.send(&edges, |_| 0), Err(0));
                assert_eq!(arbiter.delivered.releases(), edges);
            }
            deliver(&mut arbiter, &decision.actions);
            for keycode in [Key::D, Key::LEFT_WIN, Key::RIGHT_WIN] {
                assert_eq!(
                    key(&mut arbiter, keycode, Up),
                    KeyDecision::suppress(Vec::new())
                );
            }
            assert!(arbiter.delivered.keys().is_empty());
            assert_eq!(arbiter.suspended, suspended);
        }
    }

    #[test]
    fn win_d_passes_through_on_windows_desktop() {
        let mut arbiter = KeyboardArbiter::new(InputConfig {
            emergency_escape_shortcut: "Win+D".parse().unwrap(),
            ..InputConfig::default()
        });
        for (keycode, state) in [
            (Key::RIGHT_WIN, Down),
            (Key::D, Down),
            (Key::D, Up),
            (Key::RIGHT_WIN, Up),
        ] {
            assert_eq!(key(&mut arbiter, keycode, state), KeyDecision::pass());
        }
    }

    #[test]
    fn sendinput_partial_prefix_rolls_back() {
        let mut ledger = DeliveredKeys::default();
        ledger.record(Key::LEFT_CTRL, Down);
        let edges = [
            (Key::LEFT_CTRL, Down),
            (Key::F24, Down),
            (S, Down),
            (S, Up),
            (Key::F24, Up),
        ];
        let mut calls = Vec::new();
        assert_eq!(
            ledger.send(&edges, |batch| {
                calls.push(batch.to_vec());
                if calls.len() == 1 { 3 } else { 1 }
            }),
            Err(3)
        );
        assert_eq!(calls, [edges.to_vec(), vec![(S, Up), (Key::F24, Up)]]);
        assert_eq!(ledger.keys(), [Key::F24, Key::LEFT_CTRL]);
        let edges = ledger.releases();
        assert_eq!(ledger.send(&edges, <[KeyEdge]>::len), Ok(()));
        assert!(ledger.keys().is_empty());
    }

    #[test]
    fn focus_change_after_enqueue_discards_old_down() {
        for lost in [
            CaptureContext {
                rail_foreground: false,
                ..ACTIVE
            },
            CaptureContext {
                linux_desktop_active: false,
                ..ACTIVE
            },
        ] {
            let mut arbiter = new_active(InputConfig::default());
            key(&mut arbiter, Key::LEFT_ALT, Down);
            let mut queued = arbiter
                .handle(KeyEvent {
                    key: Key::TAB,
                    state: Down,
                    injected_by_arbiter: false,
                })
                .actions;
            assert_eq!(queued, [inject(Key::F19, Down)]);
            let releases = arbiter.set_context(lost);
            arbiter.retain_current_actions(&mut queued, false);
            assert!(queued.is_empty());
            assert_eq!(releases, [inject(Key::LEFT_ALT, Up)]);
            deliver(&mut arbiter, &releases);
            assert!(arbiter.delivered.keys().is_empty());
        }
    }

    #[test]
    fn emergency_unhooks_even_with_stale_context() {
        for trigger in [Key::ESCAPE, Key::from_virtual_key(0x70)] {
            let mut arbiter = new_active(InputConfig {
                emergency_escape_shortcut: "Ctrl+Alt+Shift+Win+F1".parse().unwrap(),
                ..InputConfig::default()
            });
            for modifier in [
                Key::LEFT_WIN,
                Key::LEFT_CTRL,
                Key::LEFT_ALT,
                Key::LEFT_SHIFT,
            ] {
                key(&mut arbiter, modifier, Down);
            }
            arbiter.set_context(CaptureContext::default());
            let decision = arbiter.handle(KeyEvent {
                key: trigger,
                state: Down,
                injected_by_arbiter: false,
            });
            assert_eq!(decision.disposition, HookDisposition::Suppress);
            let mut actions = decision.actions;
            arbiter.retain_current_actions(&mut actions, false);
            assert_eq!(actions.last(), Some(&KeyAction::EmergencyEscape));
            assert!(actions.contains(&inject(Key::F24, Up)));
            deliver(&mut arbiter, &actions);
            assert!(arbiter.delivered.keys().is_empty());
            arbiter.set_context(ACTIVE);
            assert!(!arbiter.takeover_active());
        }
    }

    #[test]
    fn alt_tab_repeats_without_releasing_alt_and_reverse_retains_shift() {
        let mut arbiter = new_active(InputConfig::default());
        assert_eq!(key(&mut arbiter, Key::LEFT_ALT, Down), KeyDecision::pass());
        for _ in 0..2 {
            assert_eq!(
                key(&mut arbiter, Key::TAB, Down),
                KeyDecision::suppress(vec![inject(Key::F19, Down)])
            );
            assert_eq!(
                key(&mut arbiter, Key::TAB, Up),
                KeyDecision::suppress(vec![inject(Key::F19, Up)])
            );
        }
        assert_eq!(
            key(&mut arbiter, Key::RIGHT_SHIFT, Down),
            KeyDecision::pass()
        );
        assert_eq!(
            key(&mut arbiter, Key::TAB, Down),
            KeyDecision::suppress(vec![inject(Key::F19, Down)])
        );
        assert_eq!(
            key(&mut arbiter, Key::TAB, Down),
            KeyDecision::suppress(vec![inject(Key::F19, Down)])
        );
        assert_eq!(key(&mut arbiter, Key::LEFT_ALT, Up), KeyDecision::pass());
        assert_eq!(
            key(&mut arbiter, Key::TAB, Up),
            KeyDecision::suppress(vec![inject(Key::F19, Up)])
        );
        assert_eq!(key(&mut arbiter, Key::RIGHT_SHIFT, Up), KeyDecision::pass());
    }

    #[test]
    fn two_win_keys_share_one_f24() {
        let mut arbiter = new_active(InputConfig::default());
        assert_eq!(
            key(&mut arbiter, Key::LEFT_WIN, Down),
            KeyDecision::suppress(vec![inject(Key::F24, Down)])
        );
        assert_eq!(
            key(&mut arbiter, Key::LEFT_WIN, Down),
            KeyDecision::suppress(Vec::new())
        );
        assert_eq!(
            key(&mut arbiter, Key::RIGHT_WIN, Down),
            KeyDecision::suppress(Vec::new())
        );
        let e = Key::from_virtual_key(0x45);
        assert_eq!(key(&mut arbiter, e, Down), KeyDecision::pass());
        assert_eq!(key(&mut arbiter, e, Up), KeyDecision::pass());
        assert_eq!(
            key(&mut arbiter, Key::LEFT_WIN, Up),
            KeyDecision::suppress(Vec::new())
        );
        assert_eq!(
            key(&mut arbiter, Key::RIGHT_WIN, Up),
            KeyDecision::suppress(vec![inject(Key::F24, Up)])
        );

        let mut arbiter = KeyboardArbiter::new(InputConfig::default());
        arbiter.set_context(ACTIVE);
        for (source, state) in [
            (Key::LEFT_WIN, Down),
            (Key::RIGHT_WIN, Down),
            (Key::LEFT_WIN, Up),
        ] {
            assert_eq!(
                key(&mut arbiter, source, state),
                KeyDecision::suppress(Vec::new())
            );
        }
        assert_eq!(
            key(&mut arbiter, Key::RIGHT_WIN, Up).actions,
            [inject(Key::F24, Down), inject(Key::F24, Up)]
        );
        assert!(arbiter.delivered.keys().is_empty());
    }

    #[test]
    fn win_tab_and_windows_shortcuts_replay_balanced() {
        for delay in [false, true] {
            for (keycode, shift, default) in [
                (Key::TAB, false, true),
                (L, false, true),
                (S, true, true),
                (Key::from_virtual_key(0x70), false, false),
            ] {
                let mut config = InputConfig::default();
                if !default {
                    config.passthrough_windows_shortcuts = vec!["Win+F1".parse().unwrap()];
                }
                let mut arbiter = KeyboardArbiter::with_remap(
                    config,
                    KeyRemapTable {
                        delay_super_down: delay,
                        ..Default::default()
                    },
                );
                arbiter.set_context(ACTIVE);
                assert_eq!(
                    key(&mut arbiter, Key::RIGHT_WIN, Down).actions,
                    if delay {
                        Vec::new()
                    } else {
                        vec![inject(Key::F24, Down)]
                    }
                );
                if shift {
                    assert_eq!(
                        key(&mut arbiter, Key::LEFT_SHIFT, Down),
                        KeyDecision::pass()
                    );
                }
                let mut replay = if delay {
                    Vec::new()
                } else {
                    vec![inject(Key::F24, Up)]
                };
                replay.extend([
                    inject(Key::RIGHT_WIN, Down),
                    inject(keycode, Down),
                    inject(keycode, Up),
                    inject(Key::RIGHT_WIN, Up),
                ]);
                assert_eq!(
                    key(&mut arbiter, keycode, Down),
                    KeyDecision::suppress(replay)
                );
                assert_eq!(
                    key(&mut arbiter, keycode, Down),
                    KeyDecision::suppress(Vec::new())
                );
                assert_eq!(
                    key(&mut arbiter, keycode, Up),
                    KeyDecision::suppress(Vec::new())
                );
                assert_eq!(
                    key(&mut arbiter, Key::RIGHT_WIN, Up),
                    KeyDecision::suppress(Vec::new())
                );
                if shift {
                    assert_eq!(key(&mut arbiter, Key::LEFT_SHIFT, Up), KeyDecision::pass());
                }
                assert!(arbiter.delivered.keys().is_empty());
            }
        }
    }

    #[test]
    fn direct_switch_consumes_chord_and_cleans_modifiers_before_com() {
        for (arrow, direction) in [(Key::LEFT, Direction::Left), (Key::RIGHT, Direction::Right)] {
            let mut arbiter = new_active(InputConfig::default());
            assert_eq!(
                key(&mut arbiter, Key::RIGHT_CTRL, Down),
                KeyDecision::pass()
            );
            assert_eq!(
                key(&mut arbiter, Key::LEFT_WIN, Down).actions,
                vec![inject(Key::F24, Down)]
            );
            assert_eq!(
                key(&mut arbiter, arrow, Down),
                KeyDecision::suppress(vec![
                    inject(Key::F24, Up),
                    inject(Key::RIGHT_CTRL, Up),
                    KeyAction::SwitchDesktop(direction),
                ])
            );
            assert!(arbiter.set_context(CaptureContext::default()).is_empty());
            assert_eq!(
                key(&mut arbiter, arrow, Down),
                KeyDecision::suppress(Vec::new())
            );
            for keycode in [arrow, Key::RIGHT_CTRL, Key::LEFT_WIN] {
                assert_eq!(
                    key(&mut arbiter, keycode, Up),
                    KeyDecision::suppress(Vec::new())
                );
            }
        }
    }

    #[test]
    fn focus_loss_and_desktop_leave_clean_mapped_and_passed_modifiers_once() {
        for context in [
            CaptureContext {
                rail_foreground: false,
                ..ACTIVE
            },
            CaptureContext {
                linux_desktop_active: false,
                ..ACTIVE
            },
        ] {
            let mut arbiter = new_active(InputConfig::default());
            key(&mut arbiter, Key::LEFT_ALT, Down);
            key(&mut arbiter, Key::TAB, Down);
            key(&mut arbiter, Key::LEFT_WIN, Down);
            let releases = arbiter.set_context(context);
            assert_eq!(
                releases,
                vec![
                    inject(Key::F19, Up),
                    inject(Key::F24, Up),
                    inject(Key::LEFT_ALT, Up),
                ]
            );
            deliver(&mut arbiter, &releases);
            assert!(arbiter.set_context(context).is_empty());
            for keycode in [Key::LEFT_ALT, Key::TAB, Key::LEFT_WIN] {
                assert_eq!(
                    key(&mut arbiter, keycode, Up),
                    KeyDecision::suppress(Vec::new())
                );
            }
            assert_eq!(key(&mut arbiter, Key::TAB, Down), KeyDecision::pass());
        }
    }

    #[test]
    fn emergency_escape_stays_available_outside_capture_and_when_configured_chord_differs() {
        let config = InputConfig {
            emergency_escape_shortcut: "Ctrl+F1".parse().unwrap(),
            ..InputConfig::default()
        };
        let mut arbiter = KeyboardArbiter::new(config);
        for modifier in [Key::LEFT_CTRL, Key::RIGHT_ALT, Key::RIGHT_SHIFT] {
            assert_eq!(key(&mut arbiter, modifier, Down), KeyDecision::pass());
        }
        assert_eq!(
            key(&mut arbiter, Key::ESCAPE, Down),
            KeyDecision::suppress(vec![KeyAction::EmergencyEscape])
        );
        assert_eq!(
            key(&mut arbiter, Key::ESCAPE, Down),
            KeyDecision::suppress(Vec::new())
        );
        for keycode in [
            Key::ESCAPE,
            Key::LEFT_CTRL,
            Key::RIGHT_ALT,
            Key::RIGHT_SHIFT,
        ] {
            key(&mut arbiter, keycode, Up);
        }
        assert!(arbiter.set_context(ACTIVE).is_empty());
        assert!(!arbiter.takeover_active());
        arbiter.resume_takeover();
        assert!(arbiter.takeover_active());
        key(&mut arbiter, Key::LEFT_CTRL, Down);
        assert_eq!(
            key(&mut arbiter, Key::from_virtual_key(0x70), Down),
            KeyDecision::suppress(vec![inject(Key::LEFT_CTRL, Up), KeyAction::EmergencyEscape])
        );
    }

    #[test]
    fn modes_and_forward_flags_preserve_native_input_and_tagged_events_never_reenter() {
        for config in [
            InputConfig {
                mode: InputMode::Passthrough,
                ..InputConfig::default()
            },
            InputConfig {
                mode: InputMode::AltTabOnly,
                ..InputConfig::default()
            },
            InputConfig {
                forward_win_key: false,
                ..InputConfig::default()
            },
        ] {
            let mut arbiter = new_active(config);
            for event in [
                (Key::LEFT_CTRL, Down),
                (Key::LEFT_WIN, Down),
                (Key::LEFT, Down),
                (Key::LEFT, Up),
                (Key::LEFT_WIN, Up),
            ] {
                assert_eq!(key(&mut arbiter, event.0, event.1), KeyDecision::pass());
            }
        }
        let config = InputConfig {
            forward_alt_tab: false,
            ..InputConfig::default()
        };
        let mut arbiter = new_active(config);
        assert_eq!(
            arbiter.handle(KeyEvent {
                key: Key::LEFT_WIN,
                state: Down,
                injected_by_arbiter: true
            }),
            KeyDecision::pass()
        );
        assert_eq!(
            key(&mut arbiter, Key::LEFT_WIN, Down).actions,
            vec![inject(Key::F24, Down)]
        );
        key(&mut arbiter, Key::LEFT_WIN, Up);
        key(&mut arbiter, Key::LEFT_ALT, Down);
        assert_eq!(key(&mut arbiter, Key::TAB, Down), KeyDecision::pass());
    }

    #[test]
    fn configured_native_chord_can_override_reverse_alt_tab() {
        let config = InputConfig {
            passthrough_windows_shortcuts: vec!["Alt+Shift+Tab".parse().unwrap()],
            ..InputConfig::default()
        };
        let mut arbiter = new_active(config);
        key(&mut arbiter, Key::LEFT_ALT, Down);
        key(&mut arbiter, Key::LEFT_SHIFT, Down);
        assert_eq!(key(&mut arbiter, Key::TAB, Down), KeyDecision::pass());
        assert_eq!(key(&mut arbiter, Key::TAB, Up), KeyDecision::pass());
    }
}
