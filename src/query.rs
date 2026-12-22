use crate::{Error, Result};
use std::fmt;

/// Query parameters for font resolution, matching, and shaping.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub struct FontQuery {
    /// Ordered BCP-47 locale tags (e.g. `"ko-KR"`, `"ja-JP"`). Empty defers to the OS locale.
    pub locales: Vec<String>,
    /// Ordered preferred system font family names tried sequentially before OS fallback.
    pub base_families: Vec<String>,
    /// Ordered application-registered font family names tried before `base_families`.
    pub app_families: Vec<String>,
    /// Optional CSS-style generic family hint.
    pub generic_family: Option<GenericFamily>,
    /// Desired font weight (`1..=1000`).
    pub weight: FontWeight,
    /// Desired font width/stretch percentage (`50..=200`).
    pub stretch: FontStretch,
    /// Desired font posture (normal, italic, oblique).
    pub style: FontStyle,
    /// Desired text/emoji/symbol/math presentation hint.
    pub presentation: FontPresentation,
    /// Whether OS fallback fonts may be used for characters uncovered by requested families.
    ///
    /// When `false`, characters uncovered by `app_families` and `base_families` are omitted
    /// from [`crate::SystemFonts::resolve`] output rather than resolved via system fallback.
    pub allow_system_fallback: bool,
}

impl Default for FontQuery {
    fn default() -> Self {
        Self {
            locales: Vec::new(),
            base_families: Vec::new(),
            app_families: Vec::new(),
            generic_family: None,
            weight: FontWeight::NORMAL,
            stretch: FontStretch::NORMAL,
            style: FontStyle::Normal,
            presentation: FontPresentation::Auto,
            allow_system_fallback: true,
        }
    }
}

impl FontQuery {
    /// Create a default query using the device locale, normal style, and OS fallback enabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate all query fields, rejecting invalid locale tags or blank/NUL family strings.
    pub fn validate(&self) -> Result<()> {
        FontWeight::new(self.weight.value())?;
        FontStretch::new(self.stretch.percentage())?;
        for locale in &self.locales {
            if !is_valid_locale_tag(locale) {
                return Err(Error::InvalidOptions(format!(
                    "invalid locale tag: {locale:?}"
                )));
            }
        }
        for value in self.base_families.iter().chain(&self.app_families) {
            if value.trim().is_empty() || value.contains('\0') {
                return Err(Error::InvalidOptions(
                    "family names must be nonempty and contain no NUL".into(),
                ));
            }
        }
        Ok(())
    }

    /// Append a BCP-47 locale tag in priority order.
    pub fn locale(mut self, locale: impl Into<String>) -> Self {
        self.locales.push(locale.into());
        self
    }

    /// Append multiple BCP-47 locale tags in priority order.
    pub fn locales<I, S>(mut self, locales: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.locales.extend(locales.into_iter().map(Into::into));
        self
    }

    /// Append a preferred system font family name in priority order.
    pub fn family(mut self, family: impl Into<String>) -> Self {
        self.base_families.push(family.into());
        self
    }

    /// Append multiple preferred system font family names in priority order.
    pub fn families<I, S>(mut self, families: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.base_families
            .extend(families.into_iter().map(Into::into));
        self
    }

    /// Append an application-registered font family name in priority order.
    pub fn app_family(mut self, family: impl Into<String>) -> Self {
        self.app_families.push(family.into());
        self
    }

    /// Append multiple application-registered font family names in priority order.
    pub fn app_families<I, S>(mut self, families: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.app_families
            .extend(families.into_iter().map(Into::into));
        self
    }

    /// Set the CSS-style generic family hint.
    pub fn generic(mut self, family: GenericFamily) -> Self {
        self.generic_family = Some(family);
        self
    }

    /// Set the desired font weight.
    pub fn weight(mut self, weight: FontWeight) -> Self {
        self.weight = weight;
        self
    }

    /// Set the desired font stretch.
    pub fn stretch(mut self, stretch: FontStretch) -> Self {
        self.stretch = stretch;
        self
    }

    /// Set the desired font style.
    pub fn style(mut self, style: FontStyle) -> Self {
        self.style = style;
        self
    }

    /// Set the desired glyph presentation hint.
    pub fn presentation(mut self, presentation: FontPresentation) -> Self {
        self.presentation = presentation;
        self
    }

    /// Enable or disable OS fallback for characters not covered by requested families.
    pub fn allow_system_fallback(mut self, allow: bool) -> Self {
        self.allow_system_fallback = allow;
        self
    }

    /// Disable OS fallback. Uncovered characters are omitted from [`crate::SystemFonts::resolve`]
    /// results instead of falling back to system fonts.
    pub fn no_system_fallback(mut self) -> Self {
        self.allow_system_fallback = false;
        self
    }
}

/// CSS-style generic font family categories.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub enum GenericFamily {
    /// Serif typeface.
    Serif,
    /// Sans-serif typeface.
    SansSerif,
    /// Fixed-width monospace typeface.
    Monospace,
    /// Cursive or script typeface.
    Cursive,
    /// Decorative or fantasy typeface.
    Fantasy,
    /// Platform default user interface typeface.
    SystemUi,
    /// Color or monochrome emoji typeface.
    Emoji,
    /// Mathematical typesetting typeface.
    Math,
}

/// Validated CSS/OpenType font weight in `1..=1000`.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct FontWeight {
    value: u16,
}

impl Default for FontWeight {
    fn default() -> Self {
        Self::NORMAL
    }
}

impl FontWeight {
    /// Thin weight (`100`).
    pub const THIN: Self = Self { value: 100 };
    /// Extra-light weight (`200`).
    pub const EXTRA_LIGHT: Self = Self { value: 200 };
    /// Light weight (`300`).
    pub const LIGHT: Self = Self { value: 300 };
    /// Regular/normal weight (`400`).
    pub const NORMAL: Self = Self { value: 400 };
    /// Medium weight (`500`).
    pub const MEDIUM: Self = Self { value: 500 };
    /// Semi-bold weight (`600`).
    pub const SEMI_BOLD: Self = Self { value: 600 };
    /// Bold weight (`700`).
    pub const BOLD: Self = Self { value: 700 };
    /// Extra-bold weight (`800`).
    pub const EXTRA_BOLD: Self = Self { value: 800 };
    /// Black/heavy weight (`900`).
    pub const BLACK: Self = Self { value: 900 };

    /// Create a validated font weight in `1..=1000`.
    pub fn new(value: u16) -> Result<Self> {
        if (1..=1000).contains(&value) {
            Ok(Self { value })
        } else {
            Err(Error::InvalidOptions(format!(
                "font weight must be in 1..=1000, got {value}"
            )))
        }
    }

    /// Create a font weight by clamping `value` into `1..=1000`.
    pub const fn clamped(value: u16) -> Self {
        let clamped = if value < 1 {
            1
        } else if value > 1000 {
            1000
        } else {
            value
        };
        Self { value: clamped }
    }

    /// Numeric weight value in `1..=1000`.
    pub const fn value(self) -> u16 {
        self.value
    }
}

impl TryFrom<u16> for FontWeight {
    type Error = Error;

    fn try_from(value: u16) -> Result<Self> {
        Self::new(value)
    }
}

impl fmt::Display for FontWeight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.value)
    }
}

/// Validated CSS/OpenType font stretch percentage in `50..=200`.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct FontStretch {
    percentage: u16,
}

impl Default for FontStretch {
    fn default() -> Self {
        Self::NORMAL
    }
}

impl FontStretch {
    /// Ultra-condensed (`50%`).
    pub const ULTRA_CONDENSED: Self = Self { percentage: 50 };
    /// Extra-condensed (`62%`).
    pub const EXTRA_CONDENSED: Self = Self { percentage: 62 };
    /// Condensed (`75%`).
    pub const CONDENSED: Self = Self { percentage: 75 };
    /// Semi-condensed (`87%`).
    pub const SEMI_CONDENSED: Self = Self { percentage: 87 };
    /// Normal width (`100%`).
    pub const NORMAL: Self = Self { percentage: 100 };
    /// Semi-expanded (`112%`).
    pub const SEMI_EXPANDED: Self = Self { percentage: 112 };
    /// Expanded (`125%`).
    pub const EXPANDED: Self = Self { percentage: 125 };
    /// Extra-expanded (`150%`).
    pub const EXTRA_EXPANDED: Self = Self { percentage: 150 };
    /// Ultra-expanded (`200%`).
    pub const ULTRA_EXPANDED: Self = Self { percentage: 200 };

    /// Create a validated font stretch percentage in `50..=200`.
    pub fn new(percentage: u16) -> Result<Self> {
        if (50..=200).contains(&percentage) {
            Ok(Self { percentage })
        } else {
            Err(Error::InvalidOptions(format!(
                "font stretch must be in 50..=200, got {percentage}"
            )))
        }
    }

    /// Create a font stretch by clamping `percentage` into `50..=200`.
    pub const fn clamped(percentage: u16) -> Self {
        let clamped = if percentage < 50 {
            50
        } else if percentage > 200 {
            200
        } else {
            percentage
        };
        Self {
            percentage: clamped,
        }
    }

    /// Stretch percentage in `50..=200`.
    pub const fn percentage(self) -> u16 {
        self.percentage
    }
}

impl TryFrom<u16> for FontStretch {
    type Error = Error;

    fn try_from(percentage: u16) -> Result<Self> {
        Self::new(percentage)
    }
}

impl fmt::Display for FontStretch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}%", self.percentage)
    }
}

/// Font posture (upright, italic, or oblique).
#[derive(Debug, Clone, Copy, Default, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub enum FontStyle {
    /// Upright roman posture.
    #[default]
    Normal,
    /// True cursive italic posture.
    Italic,
    /// Slanted oblique posture.
    Oblique,
}

/// Preferred glyph presentation for ambiguous symbols and emoji.
#[derive(Debug, Clone, Copy, Default, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub enum FontPresentation {
    /// Follow the Unicode character and variation selector defaults.
    #[default]
    Auto,
    /// Prefer monochrome text presentation.
    Text,
    /// Prefer emoji presentation.
    Emoji,
    /// Prefer technical/UI symbol fonts.
    Symbol,
    /// Prefer mathematical fonts.
    Math,
}

fn is_valid_locale_tag(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw || raw.contains('\0') {
        return false;
    }
    let base = raw.split(['.', '@']).next().unwrap_or("");
    if base.is_empty()
        || base.starts_with(['-', '_'])
        || base.ends_with(['-', '_'])
        || !base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return false;
    }
    !base.contains("--") && !base.contains("__") && !base.contains("-_") && !base.contains("_-")
}

#[allow(dead_code)]
pub(crate) fn normalize_bcp47_locale(raw: &str) -> String {
    raw.split(['.', '@'])
        .next()
        .unwrap_or("")
        .trim()
        .replace('_', "-")
}
