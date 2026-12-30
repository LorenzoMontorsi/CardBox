//! The interface speaks Italian and English: the language of the system, or
//! the one chosen in the manager. The texts of the `ui` folder are in
//! Italian, with the English in `lang/en`; those of the programs are in
//! [`tr!`] and [`ts!`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

static ITALIAN: AtomicBool = AtomicBool::new(true);

/// The choice, in the folder of the machines, for both programs.
fn file(home: &Path) -> PathBuf {
    home.join(".language")
}

pub fn is_italian() -> bool {
    ITALIAN.load(Ordering::Relaxed)
}

/// Uses the language chosen before or, if none was, the one of the system.
/// The texts of a window follow after [`apply`].
pub fn load(home: &Path) {
    let chosen = std::fs::read_to_string(file(home)).ok();
    let language = match chosen.as_deref().map(str::trim) {
        Some(l @ ("it" | "en")) => l.to_string(),
        _ => sys_locale::get_locale().unwrap_or_default(),
    };
    let italian = language.split(['-', '_']).next() == Some("it");
    ITALIAN.store(italian, Ordering::Relaxed);
}

/// The texts of the windows, once there is one. Without a name they are the
/// original ones, in Italian.
pub fn apply() {
    let language = if is_italian() { "" } else { "en" };
    if let Err(e) = slint::select_bundled_translation(language) {
        log::warn!("the language {language:?} is missing: {e}");
    }
}

/// Follows a choice made in the manager.
#[allow(dead_code)] // the manager is where the choice is made
pub fn follow(home: &Path) {
    let before = is_italian();
    load(home);
    if is_italian() != before {
        apply();
    }
}

/// Changes the language and remembers it.
#[allow(dead_code)] // the window of a machine only follows
pub fn choose(home: &Path, italian: bool) -> std::io::Result<()> {
    ITALIAN.store(italian, Ordering::Relaxed);
    apply();
    std::fs::write(file(home), if italian { "it\n" } else { "en\n" })
}

/// The name of a place for a disk, which `cardbox-core` gives in Italian.
#[allow(dead_code)]
pub fn place(name: &str) -> String {
    if is_italian() {
        return name.into();
    }
    name.replace("primario", "primary")
        .replace("secondario", "secondary")
        .replace("porta", "port")
        .replace("disco", "disk")
}

/// A formatted text: the Italian, then the English.
macro_rules! tr {
    ($it:literal, $en:literal $(, $($arg:tt)*)?) => {
        if $crate::lang::is_italian() {
            format!($it $(, $($arg)*)?)
        } else {
            format!($en $(, $($arg)*)?)
        }
    };
}

/// A text as it is: the Italian, then the English.
macro_rules! ts {
    ($it:literal, $en:literal $(,)?) => {
        if $crate::lang::is_italian() {
            $it
        } else {
            $en
        }
    };
}
pub(crate) use {tr, ts};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The quoted text that starts at the beginning of `s`, escapes left in.
    fn quoted(s: &str) -> &str {
        let mut escaped = false;
        let end = s[1..].find(|c| {
            let end = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            end
        });
        &s[1..1 + end.unwrap()]
    }

    #[test]
    fn every_text_of_the_windows_is_in_english_too() {
        let po = include_str!("../lang/en/LC_MESSAGES/cardbox-gui.po");
        let mut english = BTreeMap::new();
        for entry in po.split("\nmsgid ").skip(2) {
            let (it, en) = entry.split_once("\nmsgstr ").unwrap();
            assert!(!quoted(en).is_empty(), "{it}");
            assert_eq!(it.matches("{}").count(), en.matches("{}").count(), "{it}");
            english.insert(quoted(it), false);
        }
        for ui in [
            include_str!("../ui/app.slint"),
            include_str!("../ui/settings.slint"),
            include_str!("../ui/vm.slint"),
        ] {
            for text in ui.split("@tr(").skip(1) {
                let text = quoted(text);
                *english
                    .get_mut(text)
                    .unwrap_or_else(|| panic!("not in English: {text}")) = true;
            }
        }
        let unused: Vec<_> = english.iter().filter(|(_, used)| !**used).collect();
        assert!(unused.is_empty(), "no longer in the windows: {unused:?}");
    }

    #[test]
    fn the_choice_wins_over_the_system() {
        let home = tempfile::tempdir().unwrap();
        for (choice, italian) in [("it\n", true), ("en\n", false)] {
            std::fs::write(file(home.path()), choice).unwrap();
            load(home.path());
            assert_eq!(is_italian(), italian);
            let (a, b) = (tr!("ore {}", "at {}", 7), ts!("sì", "yes"));
            let expected = if italian {
                ("ore 7", "sì")
            } else {
                ("at 7", "yes")
            };
            assert_eq!((a.as_str(), b), expected);
        }
        assert_eq!(place("IDE secondario master"), "IDE secondary master");
        std::fs::write(file(home.path()), "it\n").unwrap();
        load(home.path());
        assert_eq!(place("SATA porta 1"), "SATA porta 1");
    }
}
