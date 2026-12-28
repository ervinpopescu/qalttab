use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tiny_skia::{IntSize, Pixmap, PixmapPaint, Transform};

use crate::config::IconConfig;

const DEFAULT_SVG_FALLBACK: &[u8] = include_bytes!("../assets/default.svg");
const MAX_CACHED_ICONS: usize = 256;

/// Fast, theme-ordered icon lookup and rasterization cache.
///
/// Unlike per-frame directory scans, this checks targeted `apps/` and `pixmaps/`
/// paths directly, caches both hits and misses keyed by `wm_class`, and stores
/// premultiplied `Pixmap`s at the exact configured `visible_icon_size`.
pub struct IconCache {
    themes: Vec<String>,
    icon_dirs: Vec<PathBuf>,
    pixmap_dirs: Vec<PathBuf>,
    size_subdirs: Vec<String>,
    visible_px: u32,
    cache: HashMap<String, Option<Arc<Pixmap>>>,
    default_icon: Option<Arc<Pixmap>>,
}

impl IconCache {
    pub fn new(config: &IconConfig) -> Self {
        let (icon_dirs, pixmap_dirs) = discover_data_dirs();
        Self::with_dirs(config, icon_dirs, pixmap_dirs)
    }

    pub fn with_dirs(
        config: &IconConfig,
        icon_dirs: Vec<PathBuf>,
        pixmap_dirs: Vec<PathBuf>,
    ) -> Self {
        let visible_px = config.visible_icon_size.round().clamp(8.0, 256.0) as u32;
        let lookup_px = config.lookup_icon_size.round().clamp(8.0, 256.0) as u32;

        let mut size_subdirs = Vec::with_capacity(8);
        for candidate in [
            format!("{lookup_px}x{lookup_px}"),
            "48x48".into(),
            "32x32".into(),
            "64x64".into(),
            "128x128".into(),
            "scalable".into(),
            "24x24".into(),
            "22x22".into(),
        ] {
            if !size_subdirs.contains(&candidate) {
                size_subdirs.push(candidate);
            }
        }

        let default_icon = load_default_icon(&config.default_icon, visible_px);

        Self {
            themes: config.themes.clone(),
            icon_dirs,
            pixmap_dirs,
            size_subdirs,
            visible_px,
            cache: HashMap::with_capacity(64),
            default_icon,
        }
    }

    pub fn visible_px(&self) -> u32 {
        self.visible_px
    }

    /// Look up or rasterize an icon for `wm_class`, falling back to `default_icon`.
    pub fn get_or_load(&mut self, wm_class: &str) -> Option<Arc<Pixmap>> {
        if let Some(cached) = self.cache.get(wm_class) {
            return cached.clone().or_else(|| self.default_icon.clone());
        }

        let loaded = self
            .find_icon_path(wm_class)
            .and_then(|p| decode_icon_file(&p, self.visible_px))
            .map(Arc::new);

        if self.cache.len() >= MAX_CACHED_ICONS {
            self.cache.clear();
        }
        self.cache.insert(wm_class.to_owned(), loaded.clone());
        loaded.or_else(|| self.default_icon.clone())
    }

    /// Opportunistically warm up to `max_new` uncached classes (used on `client_focus`).
    pub fn prewarm<'a>(&mut self, classes: impl IntoIterator<Item = &'a str>, max_new: usize) {
        let mut loaded = 0;
        for cls in classes {
            if loaded >= max_new {
                break;
            }
            if cls.is_empty() || self.cache.contains_key(cls) {
                continue;
            }
            let _ = self.get_or_load(cls);
            loaded += 1;
        }
    }

    pub fn find_icon_path(&self, wm_class: &str) -> Option<PathBuf> {
        if wm_class.is_empty() {
            return None;
        }
        let lower = wm_class.to_lowercase();
        let capitalized = capitalize_ascii(&lower);
        let mut names = Vec::with_capacity(3);
        names.push(lower.as_str());
        if wm_class != lower {
            names.push(wm_class);
        }
        if capitalized != lower && capitalized != wm_class {
            names.push(capitalized.as_str());
        }

        // 1. Fast exact checks (lowercase, original, TitleCase) in configured themes.
        for &name in &names {
            for theme in &self.themes {
                if let Some(p) = self.find_in_theme_exact(theme, name) {
                    return Some(p);
                }
            }
        }

        // 2. Fast exact checks in hicolor and pixmaps.
        for &name in &names {
            if let Some(p) = self.find_in_theme_exact("hicolor", name) {
                return Some(p);
            }
            if let Some(p) = self.find_in_pixmaps_exact(name) {
                return Some(p);
            }
        }

        // 3. Case-insensitive scan fallback for arbitrary mixed-case icon filenames
        //    (e.g. `org.gnome.Nautilus.svg` for `org.gnome.nautilus`).
        for theme in &self.themes {
            if let Some(p) = self.find_in_theme_case_insensitive(theme, wm_class) {
                return Some(p);
            }
        }
        if let Some(p) = self.find_in_theme_case_insensitive("hicolor", wm_class) {
            return Some(p);
        }
        for dir in &self.pixmap_dirs {
            if let Some(p) = find_in_dir_case_insensitive(dir, wm_class) {
                return Some(p);
            }
        }

        None
    }

    fn find_in_theme_exact(&self, theme: &str, name: &str) -> Option<PathBuf> {
        for base in &self.icon_dirs {
            let theme_dir = base.join(theme);
            if !theme_dir.is_dir() {
                continue;
            }
            for sub in &self.size_subdirs {
                let apps_dir = theme_dir.join(sub).join("apps");
                if !apps_dir.is_dir() {
                    continue;
                }
                for ext in ["svg", "png"] {
                    let candidate = apps_dir.join(format!("{name}.{ext}"));
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    fn find_in_pixmaps_exact(&self, name: &str) -> Option<PathBuf> {
        for dir in &self.pixmap_dirs {
            for ext in ["svg", "png"] {
                let candidate = dir.join(format!("{name}.{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn find_in_theme_case_insensitive(&self, theme: &str, target: &str) -> Option<PathBuf> {
        for base in &self.icon_dirs {
            let theme_dir = base.join(theme);
            if !theme_dir.is_dir() {
                continue;
            }
            // Scan the first existing preferred size dir plus `scalable` (if separate)
            // to avoid rescanning thousands of identical filenames across every size bucket.
            let mut scanned_primary = false;
            for sub in &self.size_subdirs {
                let is_scalable = sub == "scalable";
                if scanned_primary && !is_scalable {
                    continue;
                }
                let apps_dir = theme_dir.join(sub).join("apps");
                if !apps_dir.is_dir() {
                    continue;
                }
                if !is_scalable {
                    scanned_primary = true;
                }
                if let Some(p) = find_in_dir_case_insensitive(&apps_dir, target) {
                    return Some(p);
                }
            }
        }
        None
    }
}

fn capitalize_ascii(lower: &str) -> String {
    let mut chars = lower.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::with_capacity(lower.len());
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

fn find_in_dir_case_insensitive(dir: &Path, target: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut png_match: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !stem.eq_ignore_ascii_case(target) {
            continue;
        }
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("svg") && path.is_file() {
            return Some(path);
        }
        if ext.eq_ignore_ascii_case("png") && png_match.is_none() && path.is_file() {
            png_match = Some(path);
        }
    }
    png_match
}

fn discover_data_dirs() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut icon_dirs = Vec::new();
    let mut pixmap_dirs = Vec::new();

    let push_unique = |list: &mut Vec<PathBuf>, path: PathBuf| {
        if path.is_dir() && !list.contains(&path) {
            list.push(path);
        }
    };

    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(&home);
        push_unique(&mut icon_dirs, home_path.join(".icons"));
        let xdg_data_home = std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_path.join(".local/share"));
        push_unique(&mut icon_dirs, xdg_data_home.join("icons"));
        push_unique(&mut pixmap_dirs, xdg_data_home.join("pixmaps"));
    }

    let xdg_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for entry in xdg_dirs.split(':').filter(|s| !s.is_empty()) {
        let base = PathBuf::from(entry);
        push_unique(&mut icon_dirs, base.join("icons"));
        push_unique(&mut pixmap_dirs, base.join("pixmaps"));
    }

    // Always include /usr/share as final fallback even if XDG_DATA_DIRS omits it.
    push_unique(&mut icon_dirs, PathBuf::from("/usr/share/icons"));
    push_unique(&mut pixmap_dirs, PathBuf::from("/usr/share/pixmaps"));

    (icon_dirs, pixmap_dirs)
}

fn load_default_icon(path_str: &str, size: u32) -> Option<Arc<Pixmap>> {
    let expanded = shellexpand::tilde(path_str);
    let p = Path::new(expanded.as_ref());
    if p.is_file()
        && let Some(pm) = decode_icon_file(p, size)
    {
        return Some(Arc::new(pm));
    }
    decode_svg_bytes(DEFAULT_SVG_FALLBACK, size).map(Arc::new)
}

pub fn decode_icon_file(path: &Path, target_px: u32) -> Option<Pixmap> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let bytes = std::fs::read(path).ok()?;
    match ext.as_str() {
        "svg" | "svgz" => decode_svg_bytes(&bytes, target_px),
        "png" => decode_png_bytes(&bytes, target_px),
        _ => decode_svg_bytes(&bytes, target_px).or_else(|| decode_png_bytes(&bytes, target_px)),
    }
}

pub fn decode_svg_bytes(bytes: &[u8], target_px: u32) -> Option<Pixmap> {
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(bytes, &opts).ok()?;
    let size = tree.size();
    if size.width() <= 0.0 || size.height() <= 0.0 {
        return None;
    }
    let mut pixmap = Pixmap::new(target_px, target_px)?;
    let scale = (target_px as f32 / size.width()).min(target_px as f32 / size.height());
    let dx = (target_px as f32 - size.width() * scale) * 0.5;
    let dy = (target_px as f32 - size.height() * scale) * 0.5;
    let transform = Transform::from_scale(scale, scale).post_translate(dx, dy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(pixmap)
}

pub fn decode_png_bytes(bytes: &[u8], target_px: u32) -> Option<Pixmap> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 {
        return None;
    }

    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    match info.color_type {
        png::ColorType::Rgba => {
            for px in raw.as_chunks::<4>().0 {
                let a = px[3] as u16;
                rgba.push(((px[0] as u16 * a + 127) / 255) as u8);
                rgba.push(((px[1] as u16 * a + 127) / 255) as u8);
                rgba.push(((px[2] as u16 * a + 127) / 255) as u8);
                rgba.push(px[3]);
            }
        }
        png::ColorType::Rgb => {
            for px in raw.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in raw.as_chunks::<2>().0 {
                let a = px[1] as u16;
                let g = ((px[0] as u16 * a + 127) / 255) as u8;
                rgba.extend_from_slice(&[g, g, g, px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in raw {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => return None,
    }

    let src = Pixmap::from_vec(rgba, IntSize::from_wh(w, h)?)?;
    if w == target_px && h == target_px {
        return Some(src);
    }

    let mut dst = Pixmap::new(target_px, target_px)?;
    let scale = (target_px as f32 / w as f32).min(target_px as f32 / h as f32);
    let dx = (target_px as f32 - w as f32 * scale) * 0.5;
    let dy = (target_px as f32 - h as f32 * scale) * 0.5;
    let transform = Transform::from_scale(scale, scale).post_translate(dx, dy);
    let paint = PixmapPaint {
        quality: tiny_skia::FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    dst.draw_pixmap(0, 0, src.as_ref(), &paint, transform, None);
    Some(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_default_svg_decodes_cleanly() {
        let pm = decode_svg_bytes(DEFAULT_SVG_FALLBACK, 36).expect("default svg must decode");
        assert_eq!(pm.width(), 36);
        assert_eq!(pm.height(), 36);
        assert!(pm.data().iter().any(|&b| b > 0));
    }

    #[test]
    fn find_icon_path_matches_case_insensitively() {
        let root =
            std::env::temp_dir().join(format!("qalttab_ci_icon_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("TestTheme/32x32/apps");
        std::fs::create_dir_all(&apps).unwrap();
        let alacritty_svg = apps.join("Alacritty.svg");
        let nautilus_svg = apps.join("org.gnome.Nautilus.svg");
        std::fs::write(&alacritty_svg, "<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
        std::fs::write(&nautilus_svg, "<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();

        let cfg = IconConfig {
            themes: vec!["TestTheme".into()],
            lookup_icon_size: 32.0,
            visible_icon_size: 36.0,
            default_icon: "./assets/default.svg".into(),
        };
        let cache = IconCache::with_dirs(&cfg, vec![root.clone()], Vec::new());

        assert_eq!(
            cache.find_icon_path("alacritty"),
            Some(alacritty_svg.clone())
        );
        assert_eq!(cache.find_icon_path("ALACRITTY"), Some(alacritty_svg));
        assert_eq!(
            cache.find_icon_path("org.gnome.nautilus"),
            Some(nautilus_svg)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_icon_class_is_cached_as_miss_and_returns_default() {
        let cfg = IconConfig {
            themes: vec!["NonExistentThemeXYZ".into()],
            lookup_icon_size: 32.0,
            visible_icon_size: 36.0,
            default_icon: "./assets/default.svg".into(),
        };
        let mut cache = IconCache::new(&cfg);
        let first = cache.get_or_load("definitely-no-such-app-class-12345");
        assert!(first.is_some());
        assert!(
            cache
                .cache
                .contains_key("definitely-no-such-app-class-12345")
        );
        assert!(cache.cache["definitely-no-such-app-class-12345"].is_none());
    }
}
