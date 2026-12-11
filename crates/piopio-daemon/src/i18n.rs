//! Translations (gettext): every text a person reads goes through here.
//! The window includes this file too.

#[allow(unused_imports)]
pub use gettextrs::{gettext, ngettext, pgettext};

/// The translation domain: po/ is named for it.
pub const DOMAIN: &str = "piopio";

/// Where the compiled translations are: the Flatpak's, unless the build
/// says otherwise; PIOPIO_LOCALEDIR overrides it when running.
const LOCALEDIR: &str = match option_env!("PIOPIO_LOCALEDIR") {
    Some(dir) => dir,
    None => "/app/share/locale",
};

/// Follows the desktop's language.
pub fn init() {
    let dir = std::env::var("PIOPIO_LOCALEDIR").unwrap_or_else(|_| LOCALEDIR.to_owned());
    // SAFETY: called at the start of main, before anything else reads or
    // changes the locale.
    unsafe {
        gettextrs::setlocale(gettextrs::LocaleCategory::LcAll, "");
    }
    let _ = gettextrs::bindtextdomain(DOMAIN, dir);
    let _ = gettextrs::bind_textdomain_codeset(DOMAIN, "UTF-8");
    let _ = gettextrs::textdomain(DOMAIN);
}

/// Puts values into a translated text's "{name}" places. Translators move
/// the places to suit their language; the names stay as they are.
#[allow(dead_code)]
pub fn fill(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = text.to_owned();
    for (name, value) in values {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn places_are_filled() {
        assert_eq!(
            super::fill("{n} new from {who}", &[("n", "3"), ("who", "Bob")]),
            "3 new from Bob"
        );
    }
}
