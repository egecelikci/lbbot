//! Shared by the pictures (`.iceberg`, charts): bundled fonts and SVG → PNG with resvg.

use std::{collections::HashMap, sync::{Arc, Mutex, OnceLock}};

use anyhow::{Context, Result};
use resvg::{tiny_skia, usvg};

/// Bundled fonts (assets/fonts, OFL) first; system fonts cover what they lack, such as CJK.
pub const FALLBACK: &str = "DejaVu Sans, Noto Sans CJK JP, WenQuanYi Zen Hei, sans-serif";
pub const DISPLAY: &str = "Bricolage Grotesque";
pub const SANS: &str = "Inter";
pub const MONO: &str = "JetBrains Mono";
const BUNDLED: [&[u8]; 3] = [
    include_bytes!("../assets/fonts/BricolageGrotesque-ExtraBold.ttf"),
    include_bytes!("../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf"),
];

/// Loaded once. The Docker image installs DejaVu and a CJK font; glyphs no font has render as nothing.
static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();

pub(crate) fn fonts() -> &'static Arc<usvg::fontdb::Database> {
    FONTS.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        for font in BUNDLED {
            db.load_font_data(font.to_vec());
        }
        db.load_system_fonts();
        Arc::new(db)
    })
}

fn svg_tree(svg: &str) -> Result<usvg::Tree> {
    type FontId = usvg::fontdb::ID;
    type Fallbacks = HashMap<(char, Vec<FontId>), Option<FontId>>;
    static FALLBACKS: OnceLock<Mutex<Fallbacks>> = OnceLock::new();
    let cache = FALLBACKS.get_or_init(Mutex::default);
    let fallback = usvg::FontResolver::default_fallback_selector();
    let opt = usvg::Options {
        font_family: SANS.into(),
        fontdb: fonts().clone(),
        font_resolver: usvg::FontResolver {
            select_font: usvg::FontResolver::default_font_selector(),
            select_fallback: Box::new(move |ch, used, db| {
                let key = (ch, used.to_vec());
                let cached = cache.lock().unwrap().get(&key).copied();
                if let Some(cached) = cached {
                    return cached;
                }
                let selected = fallback(ch, used, db);
                let mut cache = cache.lock().unwrap();
                if cache.len() >= 4096 {
                    // shortcut: clear the bounded cache when full; use eviction if multilingual charts churn it.
                    cache.clear();
                }
                cache.insert(key, selected);
                selected
            }),
        },
        ..Default::default()
    };
    Ok(usvg::Tree::from_str(svg, &opt)?)
}

pub fn paint(svg: &str, pixmap: &mut tiny_skia::PixmapMut<'_>) -> Result<()> {
    resvg::render(&svg_tree(svg)?, tiny_skia::Transform::default(), pixmap);
    Ok(())
}

pub fn pixmap(svg: &str) -> Result<tiny_skia::Pixmap> {
    let tree = svg_tree(svg)?;
    let size = tree.size().to_int_size();
    let mut pixmap = tiny_skia::Pixmap::new(size.width(), size.height()).context("empty image")?;
    resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());
    Ok(pixmap)
}

pub fn png(svg: &str) -> Result<Vec<u8>> {
    encode_opaque_png(pixmap(svg)?)
}

pub fn encode_opaque_png(canvas: tiny_skia::Pixmap) -> Result<Vec<u8>> {
    let (width, height) = (canvas.width(), canvas.height());
    // Charts, graphs, and icebergs have opaque backgrounds; emit RGB without copying or unpremultiplying.
    let mut pixels = canvas.take();
    for i in 1..pixels.len() / 4 {
        pixels.copy_within(i * 4..i * 4 + 3, i * 3);
    }
    pixels.truncate(width as usize * height as usize * 3);

    let mut output = Vec::new();
    let mut encoder = png::Encoder::new(&mut output, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_compression(png::Compression::Fastest);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&pixels)?;
    writer.finish()?;
    Ok(output)
}

pub fn decode_png(bytes: &[u8], max_edge: u32) -> Result<tiny_skia::Pixmap> {
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(bytes), png::Limits { bytes: 8 << 20 });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let (width, height) = {
        let info = reader.info();
        anyhow::ensure!(
            (1..=max_edge).contains(&info.width) && (1..=max_edge).contains(&info.height),
            "unsupported PNG dimensions",
        );
        (info.width, info.height)
    };
    let buf_len = reader.output_buffer_size().context("invalid PNG output size")?;
    anyhow::ensure!(buf_len <= 16 << 20, "PNG frame buffer exceeds limit");
    let mut raw = vec![0u8; buf_len];
    let frame = reader.next_frame(&mut raw)?;
    let bytes_in = &raw[..frame.buffer_size()];
    anyhow::ensure!(frame.bit_depth == png::BitDepth::Eight, "unsupported PNG bit depth");
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    let premul = |c: u8, a: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
    match frame.color_type {
        png::ColorType::Rgba => {
            for &[r, g, b, a] in bytes_in.as_chunks::<4>().0 {
                rgba.extend_from_slice(&[premul(r, a), premul(g, a), premul(b, a), a]);
            }
        }
        png::ColorType::Rgb => {
            for &[r, g, b] in bytes_in.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for &[l, a] in bytes_in.as_chunks::<2>().0 {
                let g = premul(l, a);
                rgba.extend_from_slice(&[g, g, g, a]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in bytes_in {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => anyhow::bail!("unexpected indexed PNG after expansion"),
    }
    let size = tiny_skia::IntSize::from_wh(width, height).context("invalid PNG size")?;
    tiny_skia::Pixmap::from_vec(rgba, size).context("invalid PNG pixel buffer")
}

pub fn clip(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max { s.to_owned() } else { format!("{}…", s.chars().take(max - 1).collect::<String>()) }
}

/// Escapes text for the SVG and drops control characters and XML non-characters.
pub fn xml(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && !matches!(c, '\u{FFFE}' | '\u{FFFF}')).collect::<String>()
        .replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_fallback_preserves_text_rendering() -> Result<()> {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="30">
            <text x="1" y="23" font-size="18">English · 한글 · 日本語</text>
        </svg>"#;
        let plain = usvg::Options { font_family: SANS.into(), fontdb: fonts().clone(), ..Default::default() };
        let tree = usvg::Tree::from_str(svg, &plain)?;
        let mut expected = tiny_skia::Pixmap::new(200, 30).unwrap();
        resvg::render(&tree, tiny_skia::Transform::default(), &mut expected.as_mut());
        assert_eq!(pixmap(svg)?.data(), expected.data());
        assert_eq!(pixmap(svg)?.data(), expected.data());
        Ok(())
    }

    #[test]
    fn xml_clip_and_png_roundtrip() -> Result<()> {
        assert_eq!(clip("abc", 0), "");
        let sanitized = xml("A\0\u{FFFE}\u{FFFF}<&\">B");
        assert_eq!(sanitized, "A&lt;&amp;&quot;&gt;B");
        let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><text x="1" y="15">{sanitized}</text></svg>"#);
        let _ = pixmap(&svg)?;

        let encode = |color: png::ColorType, depth: png::BitDepth, palette: Option<&[u8]>, data: &[u8]| -> Vec<u8> {
            let mut out = Vec::new();
            let mut enc = png::Encoder::new(&mut out, 1, 1);
            enc.set_color(color);
            enc.set_depth(depth);
            if let Some(p) = palette {
                enc.set_palette(p);
            }
            let mut w = enc.write_header().unwrap();
            w.write_image_data(data).unwrap();
            w.finish().unwrap();
            out
        };
        let rgba = decode_png(&encode(png::ColorType::Rgba, png::BitDepth::Eight, None, &[200, 100, 50, 128]), 16)?;
        assert_eq!((rgba.pixel(0, 0).unwrap().red(), rgba.pixel(0, 0).unwrap().alpha()), (100, 128));
        let rgb = decode_png(&encode(png::ColorType::Rgb, png::BitDepth::Eight, None, &[10, 20, 30]), 16)?;
        assert_eq!((rgb.pixel(0, 0).unwrap().green(), rgb.pixel(0, 0).unwrap().alpha()), (20, 255));
        let indexed = decode_png(&encode(png::ColorType::Indexed, png::BitDepth::Eight, Some(&[42, 84, 126]), &[0]), 16)?;
        assert_eq!(indexed.pixel(0, 0).unwrap().red(), 42);
        let sixteen = decode_png(&encode(png::ColorType::Rgb, png::BitDepth::Sixteen, None, &[0xAB, 0x00, 0xCD, 0x00, 0xEF, 0x00]), 16)?;
        assert_eq!(sixteen.pixel(0, 0).unwrap().red(), 0xAB);
        let gray = decode_png(&encode(png::ColorType::Grayscale, png::BitDepth::Eight, None, &[77]), 16)?;
        assert_eq!(gray.pixel(0, 0).unwrap().blue(), 77);

        let mut huge = Vec::new();
        png::Encoder::new(&mut huge, 2000, 1).write_header().unwrap().write_image_data(&vec![0; 2000]).unwrap();
        assert!(decode_png(&huge, 1200).is_err());
        Ok(())
    }
}
