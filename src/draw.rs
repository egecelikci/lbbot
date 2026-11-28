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
    Ok(pixmap(svg)?.encode_png()?)
}

pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_owned() } else { format!("{}…", s.chars().take(max - 1).collect::<String>()) }
}

/// Escapes text for the SVG and drops control characters, which XML forbids (broken tags sometimes carry them).
pub fn xml(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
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
}
