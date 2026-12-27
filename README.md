# system-fonts

Find the fonts that cover multilingual text in Rust. Use the selected fonts
in your own renderer, or enable text shaping and single-line rendering.
The crate bundles no fonts.

[API documentation](https://docs.rs/system-fonts)

## Quick start

```toml
[dependencies]
system-fonts = "0.2"
```

The default `resolver` feature supports Windows, macOS, iOS, Linux with
Fontconfig, and Android apps on API 29 or later.

## Platform support and minimum versions

| Platform       | Minimum version                         | Backend / API                                                            | Features                               | Notes                                                                                                                                |
| -------------- | --------------------------------------- | ------------------------------------------------------------------------ | -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| **Windows**    | Windows 8.1 (Windows 10+ recommended)   | DirectWrite (`IDWriteFactory2` / `IDWriteFontFallback`) + HarfRust/Swash | `resolver`, `shaping`, `raster`        | `IDWriteFactory3` (Win10+) is used for custom generic fallback; `IDWriteFontFace5` (Win10 1703+) is optional for variable font axes. |
| **macOS**      | macOS 10.11+ (11.0+ recommended)        | CoreText (`CTFont`, `CTLine`, `CTFontDrawGlyphs`)                        | `resolver`, `shaping`, `raster`        | Native CoreText shaping, kerning, ligatures, color emoji, and glyph-level rasterization.                                             |
| **iOS**        | iOS 13.0+ (16.0+ recommended)           | CoreText + `UIFont`                                                      | `resolver`, `shaping`, `raster`        | Uses `CoreTextRasterizer` without opening system font files.                                                                         |
| **Linux**      | Fontconfig 2.11+ (`libfontconfig.so.1`) | Fontconfig (`dlopen`) + HarfRust/Swash                                   | `resolver`, `shaping`, `raster`        | Loaded dynamically at runtime; requires `fontconfig` installed on the host.                                                          |
| **Android**    | Android 10 (API 29)+                    | NDK `libandroid.so` (`AFontMatcher`) + HarfRust/Swash                    | `resolver`, `shaping`, `raster`        | Requires a Zygote-forked Android app process (`AFontMatcher` is unavailable in standalone CLI binaries).                             |
| **Web (WASM)** | Chrome 87+, Firefox 74+, Safari 14+     | HTML5 Canvas 2D (`measureText` / `fillText`)                             | `browser` (`default-features = false`) | Requires a browser DOM document; does not expose font bytes or arbitrary OpenType feature tags.                                      |

`FontQuery::new()` uses the device locale and enables system fallback.
Each _run_ describes a span of the original text and the font selected for it.
Run ranges are available in UTF-8 bytes and UTF-16 code units.

```rust
use system_fonts::{FontOrigin, FontQuery, SystemFonts};

fn main() -> system_fonts::Result<()> {
    let fonts = SystemFonts::new()?;
    let text = "Hello 한글 😀";

    for run in fonts.resolve(text, &FontQuery::new())? {
        let span = run.text(text);
        if run.origin == FontOrigin::Missing {
            println!("{span:?} has no matching font");
        } else {
            println!("{span:?} uses {}", run.face.family_name);
        }
    }
    Ok(())
}
```

## Choose and load fonts

| Goal                                           | Query                                                                          |
| ---------------------------------------------- | ------------------------------------------------------------------------------ |
| Prefer Korean serif fonts                      | `FontQuery::new().locale("ko-KR").generic(system_fonts::GenericFamily::Serif)` |
| Try specific families in order                 | `FontQuery::new().families(["Noto Sans KR", "Malgun Gothic"])`                 |
| Omit spans the requested families cannot cover | Append `.no_system_fallback()` to the query.                                   |

Use `fonts.resolve_loaded(text, &query)?` to get font data with each run.
For font collections, pass both `bytes` and `face_index` to your renderer.
A missing run has `loaded: None`. If the selected font cannot be read,
the call returns an error.

To use only your own fonts, set `default-features = false` and create a
resolver with `SystemFonts::empty()`. Register a font with
`let font = fonts.register_bytes_auto(bytes)?;` and select it with
`FontQuery::new().app_family(font.family_name)`.

## Shape text

```toml
system-fonts = { version = "0.2", features = ["shaping"] }
```

Shaping produces glyph IDs and positions. Advances and offsets are in font units.

```rust
use system_fonts::{FontQuery, ShapeOptions, SystemFonts};

fn main() -> system_fonts::Result<()> {
    let fonts = SystemFonts::new()?;
    let text = "سلام";
    let query = FontQuery::new().locale("ar");
    for run in fonts.shape_text(text, &query, ShapeOptions::new())? {
        let glyphs = &run.shaping.glyphs;
        println!("{:?} has {} glyphs", run.text(text), glyphs.len());
    }
    Ok(())
}
```

Use `shape_range()` to preserve surrounding context when shaping a UTF-8
byte range. Both methods omit spans when no loadable font satisfies
the options. By default, missing glyphs are rejected. `ShapeOptions::strict()`
also rejects uncomposed ZWJ sequences. Check the returned ranges for gaps
if you need to account for every character.

## Measure and render a line

For native apps, enable `raster`. It includes `shaping` and `resolver`.

```toml
system-fonts = { version = "0.2", features = ["raster"] }
```

For browser apps targeting `wasm32`, use the `browser` feature instead.

```toml
system-fonts = { version = "0.2", default-features = false, features = ["browser"] }
```

On `wasm32`, `SystemFonts::new()` returns `Error::BackendUnavailable`.
Use `system_text()` for rendering on both targets. In a browser it requires
a document and uses Canvas 2D, which does not expose font bytes.

```rust
use system_fonts::{raster::TextRequest, system_text};

fn main() -> system_fonts::Result<()> {
    let mut renderer = system_text()?;
    let label = TextRequest::new("12:34")
        .font_size(16.0)
        .pixels_per_point(2.0);
    let metrics = renderer.measure(&label)?;
    let bitmap = renderer.rasterize(&label)?;
    println!("Advance in pixels: {}", metrics.advance_px);
    println!("Bitmap: {} × {}", bitmap.image.width, bitmap.image.height);
    Ok(())
}
```

Use `advance_px` for layout and `offset_px` to position the bitmap relative
to the baseline. `image.rgba` contains tightly packed RGBA8 pixels.

## License

[MIT](https://github.com/yijehyung/system-fonts/blob/main/LICENSE-MIT) or
[Apache-2.0](https://github.com/yijehyung/system-fonts/blob/main/LICENSE-APACHE), at your option.
