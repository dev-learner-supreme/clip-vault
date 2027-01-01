use cosmic::cosmic_config::{Config, ConfigGet, ConfigSet};
use cosmic_settings_config::shortcuts::{self, Action, Binding, Shortcuts};

use crate::control;

const COMBINATION: &str = "Super+v";
const DESCRIPTION: &str = "Clip Vault";
const FLAG_KEY: &str = "shortcut_registered";
const KEYS: [&str; 2] = ["custom", "defaults"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Added,
    Present,
    Taken,
    Unavailable,
}

/// Claim Super+V once, only when no existing shortcut uses that combination.
pub fn register_once() {
    let Ok(store) = Config::new(crate::APP_ID, 1) else {
        return;
    };
    if store.get::<bool>(FLAG_KEY).unwrap_or(false) {
        return;
    }

    match register(&command()) {
        Outcome::Added | Outcome::Present => {
            let _ = store.set(FLAG_KEY, true);
        }
        Outcome::Taken | Outcome::Unavailable => {}
    }
}

fn command() -> String {
    let program = std::env::current_exe()
        .ok()
        .filter(|path| path.is_absolute())
        .map_or_else(
            || "clip-vault".to_owned(),
            |path| path.display().to_string(),
        );
    format!("{program} {}", control::TOGGLE)
}

fn register(command: &str) -> Outcome {
    let Ok(context) = shortcuts::context() else {
        return Outcome::Unavailable;
    };

    let wanted = match Binding::from_str_partial(COMBINATION) {
        Ok(binding) => binding,
        Err(_) => return Outcome::Unavailable,
    };

    let custom = match context.get::<Shortcuts>("custom") {
        Ok(custom) => Some(custom),
        Err(error) if error.is_err() => return Outcome::Unavailable,
        Err(_) => None,
    };
    let defaults = context.get::<Shortcuts>("defaults").ok();

    let shortcuts = KEYS
        .iter()
        .filter_map(|key| match *key {
            "custom" => custom.as_ref(),
            "defaults" => defaults.as_ref(),
            _ => None,
        })
        .collect::<Vec<_>>();

    if shortcuts
        .iter()
        .any(|shortcuts| launches(shortcuts.0.values(), command))
    {
        return Outcome::Present;
    }

    if shortcuts
        .iter()
        .any(|shortcuts| occupied(shortcuts.0.keys(), &wanted))
    {
        return Outcome::Taken;
    }

    let mut custom = custom.unwrap_or_default();
    custom.0.insert(
        Binding {
            description: Some(DESCRIPTION.to_owned()),
            ..wanted
        },
        Action::Spawn(command.to_owned()),
    );

    match context.set("custom", custom) {
        Ok(()) => Outcome::Added,
        Err(_) => Outcome::Unavailable,
    }
}

fn occupied<'a>(bindings: impl Iterator<Item = &'a Binding>, wanted: &Binding) -> bool {
    bindings.into_iter().any(|binding| binding == wanted)
}

fn launches<'a>(actions: impl Iterator<Item = &'a Action>, command: &str) -> bool {
    actions.into_iter().any(
        |action| matches!(action, Action::Spawn(existing) if existing.trim() == command.trim()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(combination: &str) -> Binding {
        Binding::from_str_partial(combination).expect("valid binding")
    }

    #[test]
    fn the_default_shortcut_is_super_v() {
        let wanted = binding(COMBINATION);
        assert!(wanted.modifiers.logo);
        assert!(!wanted.modifiers.ctrl && !wanted.modifiers.alt && !wanted.modifiers.shift);
        assert_eq!(wanted.to_string(), "Super+v");
    }

    #[test]
    fn a_taken_combination_is_recognised_whatever_its_description() {
        let mine = binding(COMBINATION);
        let theirs = Binding {
            description: Some("Other".to_owned()),
            ..binding("Super+v")
        };
        assert!(occupied([&theirs].into_iter(), &mine));
    }

    #[test]
    fn a_longer_combination_is_not_the_same_binding() {
        assert!(!occupied(
            [&binding("Super+Shift+v")].into_iter(),
            &binding("Super+v")
        ));
    }

    #[test]
    fn our_existing_command_is_recognised() {
        let action = Action::Spawn("/home/arun/.local/bin/clip-vault --toggle".to_owned());
        assert!(launches(
            [&action].into_iter(),
            "/home/arun/.local/bin/clip-vault --toggle"
        ));
    }

    #[test]
    fn another_command_is_not_ours() {
        let action = Action::Spawn("something-else".to_owned());
        assert!(!launches([&action].into_iter(), "clip-vault --toggle"));
    }

    #[test]
    fn the_registered_command_carries_the_toggle_flag() {
        assert!(command().ends_with(control::TOGGLE));
    }
}
