//! Interface languages. Today every string is English; when a second language
//! arrives its catalog lives here and [`t`] looks the English key up in the
//! current one. User-facing strings go through `tl!("…")`, never literals in
//! the drawing code.

/// The interface language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    English,
}

/// The language the UI is running in.
static CURRENT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Switch the interface language.
pub fn set_current(lang: Lang) {
    CURRENT.store(lang as u8, std::sync::atomic::Ordering::Relaxed);
}

/// The current interface language.
pub fn current() -> Lang {
    // Only English exists today; `CURRENT` is read so adding a language is a
    // catalog and an enum variant, not a new mechanism.
    let _stored = CURRENT.load(std::sync::atomic::Ordering::Relaxed);
    Lang::English
}

/// Translate an English UI string into the current language.
pub fn t(s: &'static str) -> &'static str {
    match current() {
        Lang::English => s,
    }
}
