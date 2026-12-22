use super::platform_error;
use crate::{GenericFamily, Result};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory2, IDWriteFontFallback, IDWriteFontFallbackBuilder, DWRITE_UNICODE_RANGE,
};
use windows_core::PCWSTR;

// DirectWrite's system fallback is sans-serif only; prepend Chromium locale_settings_win.grd rules.

const HANGUL_RANGES: &[DWRITE_UNICODE_RANGE] = &[
    DWRITE_UNICODE_RANGE {
        first: 0x1100,
        last: 0x11FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x3130,
        last: 0x318F,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xA960,
        last: 0xA97F,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xAC00,
        last: 0xD7AF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xD7B0,
        last: 0xD7FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xFFA0,
        last: 0xFFDC,
    },
];

const KANA_RANGES: &[DWRITE_UNICODE_RANGE] = &[
    DWRITE_UNICODE_RANGE {
        first: 0x3040,
        last: 0x309F,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x30A0,
        last: 0x30FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x31F0,
        last: 0x31FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xFF65,
        last: 0xFF9F,
    },
];

const HAN_RANGES: &[DWRITE_UNICODE_RANGE] = &[
    DWRITE_UNICODE_RANGE {
        first: 0x2E80,
        last: 0x2EFF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x2F00,
        last: 0x2FDF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x3000,
        last: 0x303F,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x3200,
        last: 0x32FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x3300,
        last: 0x33FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x3400,
        last: 0x4DBF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x4E00,
        last: 0x9FFF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xF900,
        last: 0xFAFF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xFE30,
        last: 0xFE4F,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xFF00,
        last: 0xFF60,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x20000,
        last: 0x323AF,
    },
];

const ARABIC_RANGES: &[DWRITE_UNICODE_RANGE] = &[
    DWRITE_UNICODE_RANGE {
        first: 0x0600,
        last: 0x06FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x0750,
        last: 0x077F,
    },
    DWRITE_UNICODE_RANGE {
        first: 0x08A0,
        last: 0x08FF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xFB50,
        last: 0xFDFF,
    },
    DWRITE_UNICODE_RANGE {
        first: 0xFE70,
        last: 0xFEFF,
    },
];

const HEBREW_RANGES: &[DWRITE_UNICODE_RANGE] = &[DWRITE_UNICODE_RANGE {
    first: 0x0590,
    last: 0x05FF,
}];

fn add_fallback_mapping(
    builder: &IDWriteFontFallbackBuilder,
    ranges: &[DWRITE_UNICODE_RANGE],
    families: &[&str],
    locale: Option<&str>,
) -> Result<()> {
    let wide_families: Vec<Vec<u16>> = families
        .iter()
        .map(|name| name.encode_utf16().chain(std::iter::once(0)).collect())
        .collect();
    let ptrs: Vec<*const u16> = wide_families.iter().map(|w| w.as_ptr()).collect();
    let wide_locale: Option<Vec<u16>> =
        locale.map(|loc| loc.encode_utf16().chain(std::iter::once(0)).collect());
    let locale_pcwstr = wide_locale
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or_else(PCWSTR::null);

    unsafe {
        builder
            .AddMapping(ranges, &ptrs, None, locale_pcwstr, PCWSTR::null(), 1.0)
            .map_err(platform_error)
    }
}

pub(super) fn build_generic_fallback(
    factory: &IDWriteFactory2,
    family: GenericFamily,
) -> Result<IDWriteFontFallback> {
    let system_fallback = unsafe { factory.GetSystemFontFallback() }.map_err(platform_error)?;
    let builder = unsafe { factory.CreateFontFallbackBuilder() }.map_err(platform_error)?;

    match family {
        GenericFamily::Serif => {
            const KO_SERIF: &[&str] = &["Noto Serif KR", "Noto Serif CJK KR", "Batang"];
            const JA_SERIF: &[&str] = &[
                "Noto Serif JP",
                "Noto Serif CJK JP",
                "Yu Mincho",
                "MS PMincho",
            ];
            const SC_SERIF: &[&str] = &["Noto Serif SC", "Noto Serif CJK SC", "SimSun", "NSimSun"];
            const TC_SERIF: &[&str] = &[
                "Noto Serif TC",
                "Noto Serif CJK TC",
                "PMingLiU",
                "MingLiU",
                "PMingLiU-ExtB",
            ];
            const HAN_FALLBACK_SERIF: &[&str] = &[
                "Noto Serif SC",
                "Noto Serif CJK SC",
                "SimSun",
                "Noto Serif TC",
                "Noto Serif CJK TC",
                "PMingLiU",
                "Noto Serif JP",
                "Noto Serif CJK JP",
                "Yu Mincho",
                "MS PMincho",
                "Noto Serif KR",
                "Noto Serif CJK KR",
                "Batang",
                "PMingLiU-ExtB",
            ];
            const URDU_SERIF: &[&str] = &["Noto Nastaliq Urdu", "Aldhabi", "Urdu Typesetting"];

            add_fallback_mapping(&builder, HANGUL_RANGES, KO_SERIF, None)?;
            add_fallback_mapping(&builder, KANA_RANGES, JA_SERIF, None)?;
            add_fallback_mapping(&builder, HAN_RANGES, KO_SERIF, Some("ko"))?;
            add_fallback_mapping(&builder, HAN_RANGES, JA_SERIF, Some("ja"))?;
            for loc in ["zh-Hant", "zh-TW", "zh-HK", "zh-MO"] {
                add_fallback_mapping(&builder, HAN_RANGES, TC_SERIF, Some(loc))?;
            }
            for loc in ["zh-Hans", "zh-CN", "zh-SG", "zh"] {
                add_fallback_mapping(&builder, HAN_RANGES, SC_SERIF, Some(loc))?;
            }
            add_fallback_mapping(&builder, HAN_RANGES, HAN_FALLBACK_SERIF, None)?;
            add_fallback_mapping(&builder, ARABIC_RANGES, URDU_SERIF, Some("ur"))?;
        }
        GenericFamily::Cursive => {
            const KO_CURSIVE: &[&str] = &["Gungsuh"];
            const SC_CURSIVE: &[&str] = &["KaiTi"];
            const TC_CURSIVE: &[&str] = &["DFKai-SB"];
            const HAN_FALLBACK_CURSIVE: &[&str] = &["KaiTi", "DFKai-SB", "Gungsuh"];

            add_fallback_mapping(&builder, HANGUL_RANGES, KO_CURSIVE, None)?;
            add_fallback_mapping(&builder, HAN_RANGES, KO_CURSIVE, Some("ko"))?;
            for loc in ["zh-Hant", "zh-TW", "zh-HK", "zh-MO"] {
                add_fallback_mapping(&builder, HAN_RANGES, TC_CURSIVE, Some(loc))?;
            }
            for loc in ["zh-Hans", "zh-CN", "zh-SG", "zh"] {
                add_fallback_mapping(&builder, HAN_RANGES, SC_CURSIVE, Some(loc))?;
            }
            add_fallback_mapping(&builder, HAN_RANGES, HAN_FALLBACK_CURSIVE, None)?;
        }
        GenericFamily::Monospace => {
            const KO_FIXED: &[&str] = &["GulimChe"];
            const JA_FIXED: &[&str] = &["BIZ UDGothic", "MS Gothic"];
            const SC_FIXED: &[&str] = &["NSimSun"];
            const TC_FIXED: &[&str] = &["MingLiU", "MingLiU-ExtB"];
            const HAN_FALLBACK_FIXED: &[&str] = &[
                "NSimSun",
                "BIZ UDGothic",
                "MS Gothic",
                "MingLiU",
                "GulimChe",
            ];

            add_fallback_mapping(&builder, ARABIC_RANGES, &["Courier New"], None)?;
            add_fallback_mapping(&builder, HEBREW_RANGES, &["Courier New"], None)?;
            add_fallback_mapping(&builder, HANGUL_RANGES, KO_FIXED, None)?;
            add_fallback_mapping(&builder, KANA_RANGES, JA_FIXED, None)?;
            add_fallback_mapping(&builder, HAN_RANGES, KO_FIXED, Some("ko"))?;
            add_fallback_mapping(&builder, HAN_RANGES, JA_FIXED, Some("ja"))?;
            for loc in ["zh-Hant", "zh-TW", "zh-HK", "zh-MO"] {
                add_fallback_mapping(&builder, HAN_RANGES, TC_FIXED, Some(loc))?;
            }
            for loc in ["zh-Hans", "zh-CN", "zh-SG", "zh"] {
                add_fallback_mapping(&builder, HAN_RANGES, SC_FIXED, Some(loc))?;
            }
            add_fallback_mapping(&builder, HAN_RANGES, HAN_FALLBACK_FIXED, None)?;
        }
        _ => return Ok(system_fallback),
    }

    unsafe {
        builder
            .AddMappings(&system_fallback)
            .map_err(platform_error)?;
        builder.CreateFontFallback().map_err(platform_error)
    }
}
