//! Interface language.
//!
//! Translations live next to the code that uses them: `tr!("Ukrainian", "English")`
//! picks a `&'static str`, `trf!("… {x} …", "… {x} …", args…)` formats a `String`.
//! The current language is a process-wide setting, so worker threads (error messages,
//! progress phases) follow it as well.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    Uk,
    En,
}

impl Lang {
    pub const ALL: [Lang; 2] = [Lang::Uk, Lang::En];

    /// Name of the language in that language (shown in the selector).
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::Uk => "Українська",
            Lang::En => "English",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Lang::Uk => "uk",
            Lang::En => "en",
        }
    }

    pub fn from_key(s: &str) -> Option<Lang> {
        Lang::ALL.into_iter().find(|l| l.key() == s)
    }
}

static LANG: AtomicU8 = AtomicU8::new(0);

pub fn lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::En,
        _ => Lang::Uk,
    }
}

pub fn set_lang(l: Lang) {
    LANG.store(
        match l {
            Lang::Uk => 0,
            Lang::En => 1,
        },
        Ordering::Relaxed,
    );
}

pub fn is_en() -> bool {
    lang() == Lang::En
}

/// `tr!("Файл", "File")` → `&'static str` in the current language.
#[macro_export]
macro_rules! tr {
    ($uk:expr, $en:expr $(,)?) => {
        if $crate::i18n::is_en() { $en } else { $uk }
    };
}

/// `trf!("Файлів: {n}", "Files: {n}")` → `String` in the current language.
/// Extra arguments are passed to both format strings.
#[macro_export]
macro_rules! trf {
    ($uk:literal, $en:literal $(, $args:expr)* $(,)?) => {
        if $crate::i18n::is_en() { format!($en $(, $args)*) } else { format!($uk $(, $args)*) }
    };
}
