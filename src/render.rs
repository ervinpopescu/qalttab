use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "macos"))]
use std::process::Command;

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};
use ttf_parser::{Face, OutlineBuilder};

use crate::config::{Config, Font, Orientation, UiItem};
use crate::icons::IconCache;
use crate::state::{WindowEntry, visible_slice};

const PANEL_PAD: f32 = 12.0;
const PANEL_RADIUS: f32 = 14.0;
const CARD_PAD_X: f32 = 12.0;
const CARD_PAD_Y: f32 = 10.0;
const CARD_RADIUS: f32 = 12.0;
const ICON_TEXT_GAP: f32 = 12.0;
const TEXT_LINE_GAP: f32 = 4.0;
const TITLE_MAX_LINES: usize = 2;
const FOOTER_HEIGHT: f32 = 22.0;
const MAX_GLYPH_CACHE: usize = 2048;
const MAX_FALLBACK_FONTS: usize = 6;
const MAX_FALLBACK_FONT_BYTES: usize = 8 * 1024 * 1024;
const MAX_OVERSIZED_FALLBACK_LRU: usize = 2;

#[cfg(not(target_os = "macos"))]
const FALLBACK_SYSTEM_FONTS: &[&str] = &[
    "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/gnu-free/FreeSans.otf",
    "/usr/share/fonts/gnu-free/FreeSans.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
];

#[cfg(target_os = "macos")]
const FALLBACK_SYSTEM_FONTS: &[&str] = &[
    "/System/Library/Fonts/Helvetica.ttc",
    "/System/Library/Fonts/Supplemental/Arial.ttf",
    "/System/Library/Fonts/HelveticaNeue.ttc",
    "/System/Library/Fonts/Menlo.ttc",
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    "/System/Library/Fonts/Apple Symbols.ttf",
    "/System/Library/Fonts/SFNS.ttf",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontSlot {
    Text,
    Icon,
}

#[derive(Debug, Clone)]
struct GlyphBitmap {
    width: u32,
    height: u32,
    bearing_x: i32,
    bearing_y: i32,
    advance: f32,
    alpha: Vec<u8>,
}

struct SkiaOutline {
    pb: PathBuilder,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
}

impl OutlineBuilder for SkiaOutline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb.move_to(
            x * self.scale + self.offset_x,
            self.offset_y - y * self.scale,
        );
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.pb.line_to(
            x * self.scale + self.offset_x,
            self.offset_y - y * self.scale,
        );
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.pb.quad_to(
            x1 * self.scale + self.offset_x,
            self.offset_y - y1 * self.scale,
            x * self.scale + self.offset_x,
            self.offset_y - y * self.scale,
        );
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.pb.cubic_to(
            x1 * self.scale + self.offset_x,
            self.offset_y - y1 * self.scale,
            x2 * self.scale + self.offset_x,
            self.offset_y - y2 * self.scale,
            x * self.scale + self.offset_x,
            self.offset_y - y * self.scale,
        );
    }

    fn close(&mut self) {
        self.pb.close();
    }
}

pub struct FontAtlas {
    text_fonts: Vec<Vec<u8>>,
    icon_fonts: Vec<Vec<u8>>,
    fallback_fonts: Vec<Vec<u8>>,
    fallback_font_bytes: usize,
    max_fallback_font_bytes: usize,
    fallback_coverage: Vec<(PathBuf, Vec<(u32, u32)>)>,
    oversized_fallback_lru: VecDeque<(PathBuf, Vec<u8>)>,
    fallback_candidate_paths: Vec<PathBuf>,
    loaded_fallback_paths: HashSet<PathBuf>,
    unreadable_fallback_paths: HashSet<PathBuf>,
    fc_blocks_checked: HashSet<u32>,
    cache: HashMap<(FontSlot, char, u16), GlyphBitmap>,
    #[cfg(test)]
    fallback_disk_reads: usize,
}

impl FontAtlas {
    pub fn from_config(config: &Config) -> Self {
        let mut text_fonts = load_font_list(&config.fonts.text_font.fonts);
        let icon_fonts = load_font_list(&config.fonts.icon_font.fonts);
        let mut loaded_fallback_paths = HashSet::new();

        if text_fonts.is_empty() {
            for candidate in FALLBACK_SYSTEM_FONTS {
                if let Ok(bytes) = std::fs::read(candidate)
                    && Face::parse(&bytes, 0).is_ok()
                {
                    log::info!("Using fallback system font: {candidate}");
                    text_fonts.push(bytes);
                    loaded_fallback_paths.insert(PathBuf::from(candidate));
                    break;
                }
            }
        }

        Self {
            text_fonts,
            icon_fonts,
            fallback_fonts: Vec::new(),
            fallback_font_bytes: 0,
            max_fallback_font_bytes: MAX_FALLBACK_FONT_BYTES,
            fallback_coverage: Vec::new(),
            oversized_fallback_lru: VecDeque::new(),
            fallback_candidate_paths: FALLBACK_SYSTEM_FONTS.iter().map(PathBuf::from).collect(),
            loaded_fallback_paths,
            unreadable_fallback_paths: HashSet::new(),
            fc_blocks_checked: HashSet::new(),
            cache: HashMap::with_capacity(256),
            #[cfg(test)]
            fallback_disk_reads: 0,
        }
    }

    fn get_glyph(&mut self, slot: FontSlot, ch: char, size_px: f32) -> &GlyphBitmap {
        let size_key = (size_px * 10.0).round().clamp(10.0, 2000.0) as u16;
        let key = (slot, ch, size_key);
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= MAX_GLYPH_CACHE {
                self.cache.clear();
            }
            let glyph = self.rasterize_glyph(slot, ch, size_key as f32 / 10.0);
            self.cache.insert(key, glyph);
        }
        &self.cache[&key]
    }

    fn rasterize_glyph(&mut self, slot: FontSlot, ch: char, size_px: f32) -> GlyphBitmap {
        let (primary, secondary) = match slot {
            FontSlot::Text => (&self.text_fonts, &self.icon_fonts),
            FontSlot::Icon => (&self.icon_fonts, &self.text_fonts),
        };

        for font_bytes in primary.iter().chain(secondary.iter()) {
            if let Some(glyph) = rasterize_from_font_bytes(font_bytes, ch, size_px) {
                return glyph;
            }
        }

        if ch.is_whitespace() || ch.is_control() {
            return GlyphBitmap {
                width: 0,
                height: 0,
                bearing_x: 0,
                bearing_y: 0,
                advance: if ch.is_whitespace() {
                    size_px * 0.35
                } else {
                    0.0
                },
                alpha: Vec::new(),
            };
        }

        // Check already-loaded fallback fonts first.
        for font_bytes in &self.fallback_fonts {
            if let Some(glyph) = rasterize_from_font_bytes(font_bytes, ch, size_px) {
                return glyph;
            }
        }

        // Lazily load a matching system fallback font (static candidates, then fc-match).
        if let Some(glyph) = self.load_fallback_for_char(ch, size_px) {
            return glyph;
        }

        // No installed font has this glyph: draw a visible box instead of blank space.
        rasterize_tofu_box(size_px)
    }

    fn read_fallback_file(&mut self, path: &Path) -> Option<Vec<u8>> {
        #[cfg(test)]
        {
            self.fallback_disk_reads += 1;
        }
        std::fs::read(path).ok()
    }

    /// Cache a readable fallback font in RAM when within the byte/count cap, or else record
    /// its compact Unicode coverage ranges so future unsupported glyphs never reread it.
    /// When `keep_if_oversized` is true, also retain the bytes in the bounded oversized LRU so
    /// subsequent uncached glyphs from the same large collection avoid full-file rereads.
    fn cache_fallback_font(&mut self, path: PathBuf, bytes: Vec<u8>, keep_if_oversized: bool) {
        if Face::parse(&bytes, 0).is_err() {
            self.unreadable_fallback_paths.insert(path);
            return;
        }
        if self.fallback_fonts.len() < MAX_FALLBACK_FONTS
            && self.fallback_font_bytes.saturating_add(bytes.len()) <= self.max_fallback_font_bytes
        {
            self.fallback_font_bytes += bytes.len();
            self.fallback_fonts.push(bytes);
            self.loaded_fallback_paths.insert(path);
        } else if let Some(ranges) = extract_font_coverage(&bytes) {
            self.fallback_coverage.push((path.clone(), ranges));
            self.loaded_fallback_paths.insert(path.clone());
            if keep_if_oversized {
                self.cache_oversized_fallback(path, bytes);
            }
        } else {
            self.unreadable_fallback_paths.insert(path);
        }
    }

    fn cache_oversized_fallback(&mut self, path: PathBuf, bytes: Vec<u8>) {
        if let Some(pos) = self
            .oversized_fallback_lru
            .iter()
            .position(|(p, _)| *p == path)
        {
            self.oversized_fallback_lru.remove(pos);
        } else if self.oversized_fallback_lru.len() >= MAX_OVERSIZED_FALLBACK_LRU {
            self.oversized_fallback_lru.pop_front();
        }
        self.oversized_fallback_lru.push_back((path, bytes));
    }

    fn rasterize_from_oversized_fallback(
        &mut self,
        path: &Path,
        ch: char,
        size_px: f32,
    ) -> Option<GlyphBitmap> {
        if let Some(pos) = self
            .oversized_fallback_lru
            .iter()
            .position(|(p, _)| p.as_path() == path)
        {
            let entry = self.oversized_fallback_lru.remove(pos)?;
            self.oversized_fallback_lru.push_back(entry);
            let (_, bytes) = self.oversized_fallback_lru.back()?;
            return rasterize_from_font_bytes(bytes, ch, size_px);
        }

        let bytes = self.read_fallback_file(path)?;
        let glyph = rasterize_from_font_bytes(&bytes, ch, size_px);
        if glyph.is_some() {
            self.cache_oversized_fallback(path.to_path_buf(), bytes);
        }
        glyph
    }

    /// Release reusable oversized fallback font buffers when the overlay hides while keeping
    /// compact Unicode coverage ranges and rasterized glyph bitmaps warm.
    pub fn release_oversized_fallbacks(&mut self) {
        self.oversized_fallback_lru.clear();
    }

    fn load_fallback_for_char(&mut self, ch: char, size_px: f32) -> Option<GlyphBitmap> {
        // 1. Check compact coverage tables for previously indexed oversized fallback fonts
        //    so unsupported glyphs trigger zero disk reads and supported glyphs reuse the
        //    bounded LRU source instead of rereading large collections per character.
        for idx in 0..self.fallback_coverage.len() {
            if coverage_contains(&self.fallback_coverage[idx].1, ch) {
                let path = self.fallback_coverage[idx].0.clone();
                if let Some(glyph) = self.rasterize_from_oversized_fallback(&path, ch, size_px) {
                    return Some(glyph);
                }
            }
        }

        // 2. Scan uninspected static candidate fonts once, caching either bytes (within the
        //    memory cap) or coverage ranges before checking the next candidate.
        let candidate_count = self.fallback_candidate_paths.len();
        for idx in 0..candidate_count {
            let path = self.fallback_candidate_paths[idx].clone();
            if self.loaded_fallback_paths.contains(&path)
                || self.unreadable_fallback_paths.contains(&path)
            {
                continue;
            }
            if !path.is_file() {
                self.unreadable_fallback_paths.insert(path);
                continue;
            }
            let Some(bytes) = self.read_fallback_file(&path) else {
                self.unreadable_fallback_paths.insert(path);
                continue;
            };
            let glyph = rasterize_from_font_bytes(&bytes, ch, size_px);
            self.cache_fallback_font(path, bytes, glyph.is_some());
            if let Some(glyph) = glyph {
                return Some(glyph);
            }
        }

        // 3. One-shot fc-match probe per 128-codepoint block so missing scripts (Greek,
        //    CJK, Cyrillic, etc.) find the right installed system font without per-char forks.
        let block = (ch as u32) >> 7;
        if !self.fc_blocks_checked.insert(block) {
            return None;
        }
        let path = query_fc_match_for_char(ch)?;
        if self.loaded_fallback_paths.contains(&path)
            || self.unreadable_fallback_paths.contains(&path)
            || !path.is_file()
        {
            return None;
        }
        let Some(bytes) = self.read_fallback_file(&path) else {
            self.unreadable_fallback_paths.insert(path);
            return None;
        };
        let glyph = rasterize_from_font_bytes(&bytes, ch, size_px);
        self.cache_fallback_font(path, bytes, glyph.is_some());
        glyph
    }

    /// Pre-rasterize printable ASCII glyphs at the configured text sizes so the very
    /// first Alt+Tab press does zero cold glyph rasterization (~25 KB RAM).
    pub fn prewarm_ascii(&mut self, text_size: f32) {
        for ch in ' '..='~' {
            let _ = self.get_glyph(FontSlot::Text, ch, text_size);
        }
    }

    pub fn measure_width(&mut self, text: &str, slot: FontSlot, size_px: f32) -> f32 {
        let mut w = 0.0f32;
        for ch in text.chars() {
            w += self.get_glyph(slot, ch, size_px).advance;
        }
        w
    }

    /// Wrap `text` onto at most `max_lines` lines fitting within `max_width`, breaking on
    /// word boundaries when possible and appending `...` on the final line if clipped.
    pub fn wrap_lines(
        &mut self,
        text: &str,
        slot: FontSlot,
        size_px: f32,
        max_width: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let max_lines = max_lines.max(1);
        if text.is_empty() || max_width <= 0.0 {
            return vec![String::new()];
        }

        let mut lines: Vec<String> = Vec::with_capacity(max_lines);
        let mut remaining = text.trim();

        while !remaining.is_empty() && lines.len() < max_lines {
            let is_last_line = lines.len() + 1 == max_lines;
            let mut width = 0.0f32;
            let mut last_space_byte: Option<usize> = None;
            let mut fit_end = 0usize;
            let mut overflowed = false;

            for (byte_idx, ch) in remaining.char_indices() {
                let adv = self.get_glyph(slot, ch, size_px).advance;
                if width + adv > max_width && byte_idx > 0 {
                    overflowed = true;
                    break;
                }
                width += adv;
                fit_end = byte_idx + ch.len_utf8();
                if ch.is_whitespace() {
                    last_space_byte = Some(byte_idx);
                }
            }

            if !overflowed {
                lines.push(remaining.to_owned());
                break;
            }

            if is_last_line {
                let ellipsis_w = self.get_glyph(slot, '.', size_px).advance * 3.0;
                let limit = (max_width - ellipsis_w).max(0.0);
                let mut w = 0.0f32;
                let mut end = 0usize;
                for (byte_idx, ch) in remaining.char_indices() {
                    let adv = self.get_glyph(slot, ch, size_px).advance;
                    if w + adv > limit && byte_idx > 0 {
                        break;
                    }
                    w += adv;
                    end = byte_idx + ch.len_utf8();
                }
                let mut clipped = remaining[..end].trim_end().to_owned();
                clipped.push_str("...");
                lines.push(clipped);
                break;
            }

            let split_at = last_space_byte
                .filter(|&pos| pos > 0)
                .unwrap_or_else(|| fit_end.max(remaining.chars().next().map_or(0, char::len_utf8)));
            lines.push(remaining[..split_at].trim_end().to_owned());
            remaining = remaining[split_at..].trim_start();
        }

        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        x: f32,
        baseline_y: f32,
        text: &str,
        slot: FontSlot,
        size_px: f32,
        color: Rgba8,
        max_width: f32,
    ) {
        if text.is_empty() || max_width <= 0.0 {
            return;
        }

        let total_w = self.measure_width(text, slot, size_px);
        let needs_ellipsis = total_w > max_width;
        let ellipsis_w = if needs_ellipsis {
            self.get_glyph(slot, '.', size_px).advance * 3.0
        } else {
            0.0
        };
        let draw_limit = if needs_ellipsis {
            (max_width - ellipsis_w).max(0.0)
        } else {
            max_width
        };

        let mut cursor_x = x;
        for ch in text.chars() {
            let glyph = self.get_glyph(slot, ch, size_px).clone();
            if cursor_x - x + glyph.advance > draw_limit && cursor_x > x {
                if needs_ellipsis {
                    let dot = self.get_glyph(slot, '.', size_px).clone();
                    for _ in 0..3 {
                        if cursor_x - x + dot.advance > max_width {
                            break;
                        }
                        if dot.width > 0 && dot.height > 0 {
                            let dst_x = cursor_x.round() as i32 + dot.bearing_x;
                            let dst_y = baseline_y.round() as i32 - dot.bearing_y;
                            blit_alpha_mask(
                                pixmap, dst_x, dst_y, dot.width, dot.height, &dot.alpha, color,
                            );
                        }
                        cursor_x += dot.advance;
                    }
                }
                break;
            }
            if glyph.width > 0 && glyph.height > 0 {
                let dst_x = cursor_x.round() as i32 + glyph.bearing_x;
                let dst_y = baseline_y.round() as i32 - glyph.bearing_y;
                blit_alpha_mask(
                    pixmap,
                    dst_x,
                    dst_y,
                    glyph.width,
                    glyph.height,
                    &glyph.alpha,
                    color,
                );
            }
            cursor_x += glyph.advance;
        }
    }
}

fn extract_font_coverage(font_bytes: &[u8]) -> Option<Vec<(u32, u32)>> {
    let face_count = ttf_parser::fonts_in_collection(font_bytes).unwrap_or(1);
    let mut codepoints = Vec::new();
    let mut parsed_any = false;
    for face_idx in 0..face_count {
        let Ok(face) = Face::parse(font_bytes, face_idx) else {
            continue;
        };
        parsed_any = true;
        if let Some(cmap) = face.tables().cmap {
            for subtable in cmap.subtables {
                if !subtable.is_unicode() {
                    continue;
                }
                subtable.codepoints(|cp| {
                    if subtable.glyph_index(cp).is_some_and(|g| g.0 != 0) {
                        codepoints.push(cp);
                    }
                });
            }
        }
    }
    if !parsed_any {
        return None;
    }
    codepoints.sort_unstable();
    codepoints.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for cp in codepoints {
        if let Some(last) = ranges.last_mut()
            && cp <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(cp);
            continue;
        }
        ranges.push((cp, cp));
    }
    Some(ranges)
}

fn coverage_contains(ranges: &[(u32, u32)], ch: char) -> bool {
    let cp = ch as u32;
    let idx = ranges.partition_point(|&(start, _)| start <= cp);
    idx > 0 && cp <= ranges[idx - 1].1
}

fn rasterize_from_font_bytes(font_bytes: &[u8], ch: char, size_px: f32) -> Option<GlyphBitmap> {
    let face_count = ttf_parser::fonts_in_collection(font_bytes).unwrap_or(1);
    for face_idx in 0..face_count {
        let Ok(face) = Face::parse(font_bytes, face_idx) else {
            continue;
        };
        let Some(gid) = face.glyph_index(ch) else {
            continue;
        };
        if gid.0 == 0 {
            continue;
        }
        let upem = face.units_per_em() as f32;
        if upem <= 0.0 {
            continue;
        }
        let scale = size_px / upem;
        let advance = face
            .glyph_hor_advance(gid)
            .map(|a| a as f32 * scale)
            .unwrap_or(size_px * 0.5);

        let Some(bbox) = face.glyph_bounding_box(gid) else {
            return Some(GlyphBitmap {
                width: 0,
                height: 0,
                bearing_x: 0,
                bearing_y: 0,
                advance,
                alpha: Vec::new(),
            });
        };

        let x0 = (bbox.x_min as f32 * scale).floor() as i32 - 1;
        let x1 = (bbox.x_max as f32 * scale).ceil() as i32 + 1;
        let y0 = (bbox.y_min as f32 * scale).floor() as i32 - 1;
        let y1 = (bbox.y_max as f32 * scale).ceil() as i32 + 1;
        let width = (x1 - x0).clamp(1, 256) as u32;
        let height = (y1 - y0).clamp(1, 256) as u32;

        let mut builder = SkiaOutline {
            pb: PathBuilder::new(),
            scale,
            offset_x: -x0 as f32,
            offset_y: y1 as f32,
        };
        face.outline_glyph(gid, &mut builder);
        let Some(path) = builder.pb.finish() else {
            return Some(GlyphBitmap {
                width: 0,
                height: 0,
                bearing_x: 0,
                bearing_y: 0,
                advance,
                alpha: Vec::new(),
            });
        };

        let Some(mut pm) = Pixmap::new(width, height) else {
            continue;
        };
        let mut paint = Paint::default();
        paint.set_color(Color::WHITE);
        paint.anti_alias = true;
        pm.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );

        let alpha: Vec<u8> = pm.data().as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        return Some(GlyphBitmap {
            width,
            height,
            bearing_x: x0,
            bearing_y: y1,
            advance,
            alpha,
        });
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn query_fc_match_for_char(ch: char) -> Option<PathBuf> {
    let pattern = format!(":charset={:x}", ch as u32);
    let output = Command::new("fc-match")
        .args(["--format=%{file}\n", &pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8(output.stdout).ok()?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

#[cfg(target_os = "macos")]
fn query_fc_match_for_char(_ch: char) -> Option<PathBuf> {
    None
}

/// Crisp hollow rectangle outline rendered when no installed font provides a glyph.
fn rasterize_tofu_box(size_px: f32) -> GlyphBitmap {
    let w = (size_px * 0.56).round().clamp(6.0, 64.0) as u32;
    let h = (size_px * 0.76).round().clamp(8.0, 64.0) as u32;
    let border = if size_px >= 20.0 { 2 } else { 1 };
    let mut alpha = vec![0u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            if x < border || x + border >= w || y < border || y + border >= h {
                alpha[(y * w + x) as usize] = 255;
            }
        }
    }
    GlyphBitmap {
        width: w,
        height: h,
        bearing_x: 1,
        bearing_y: h as i32,
        advance: w as f32 + 3.0,
        alpha,
    }
}

fn load_font_list(fonts: &[Font]) -> Vec<Vec<u8>> {
    let mut loaded = Vec::with_capacity(fonts.len());
    for font in fonts {
        let expanded = shellexpand::tilde(&font.path);
        let p = Path::new(expanded.as_ref());
        if p.is_file() {
            match std::fs::read(p) {
                Ok(bytes) if Face::parse(&bytes, 0).is_ok() => loaded.push(bytes),
                Ok(_) => log::warn!("Font {:?} at {:?} is not a valid TTF/OTF", font.name, p),
                Err(e) => log::warn!("Failed reading font {:?} at {:?}: {e}", font.name, p),
            }
        } else {
            log::warn!(
                "Font {:?} was not loaded since path {:?} does not exist",
                font.name,
                p
            );
        }
    }
    loaded
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba8 {
    pub fn from_hex(hex: &str, fallback: Self) -> Self {
        let s = hex.trim().trim_start_matches('#');
        match s.len() {
            6 => {
                let r = u8::from_str_radix(&s[0..2], 16).ok();
                let g = u8::from_str_radix(&s[2..4], 16).ok();
                let b = u8::from_str_radix(&s[4..6], 16).ok();
                match (r, g, b) {
                    (Some(r), Some(g), Some(b)) => Self { r, g, b, a: 255 },
                    _ => fallback,
                }
            }
            8 => {
                let r = u8::from_str_radix(&s[0..2], 16).ok();
                let g = u8::from_str_radix(&s[2..4], 16).ok();
                let b = u8::from_str_radix(&s[4..6], 16).ok();
                let a = u8::from_str_radix(&s[6..8], 16).ok();
                match (r, g, b, a) {
                    (Some(r), Some(g), Some(b), Some(a)) => Self { r, g, b, a },
                    _ => fallback,
                }
            }
            _ => fallback,
        }
    }

    pub fn with_alpha_mul(self, factor: f32) -> Self {
        Self {
            a: ((self.a as f32 * factor).round().clamp(0.0, 255.0)) as u8,
            ..self
        }
    }

    pub fn to_skia(self) -> Color {
        Color::from_rgba8(self.r, self.g, self.b, self.a)
    }
}

/// Premultiplied Porter-Duff SrcOver blend of an 8-bit glyph alpha mask onto a `Pixmap`.
fn blit_alpha_mask(
    dst: &mut Pixmap,
    dst_x: i32,
    dst_y: i32,
    mask_w: u32,
    mask_h: u32,
    alpha: &[u8],
    color: Rgba8,
) {
    let pm_w = dst.width() as i32;
    let pm_h = dst.height() as i32;
    let data = dst.data_mut();
    let sr = color.r as u32;
    let sg = color.g as u32;
    let sb = color.b as u32;
    let sa_base = color.a as u32;

    for row in 0..mask_h as i32 {
        let py = dst_y + row;
        if py < 0 || py >= pm_h {
            continue;
        }
        let mask_row = (row as usize) * (mask_w as usize);
        let dst_row = (py as usize) * (pm_w as usize) * 4;
        for col in 0..mask_w as i32 {
            let px = dst_x + col;
            if px < 0 || px >= pm_w {
                continue;
            }
            let cov = alpha[mask_row + col as usize] as u32;
            if cov == 0 {
                continue;
            }
            let a = (cov * sa_base + 127) / 255;
            if a == 0 {
                continue;
            }
            let inv_a = 255 - a;
            let idx = dst_row + (px as usize) * 4;
            // Source premultiplied + dst * (1 - a)
            let pr = (sr * a + 127) / 255;
            let pg = (sg * a + 127) / 255;
            let pb = (sb * a + 127) / 255;

            data[idx] = (pr + (data[idx] as u32 * inv_a + 127) / 255).min(255) as u8;
            data[idx + 1] = (pg + (data[idx + 1] as u32 * inv_a + 127) / 255).min(255) as u8;
            data[idx + 2] = (pb + (data[idx + 2] as u32 * inv_a + 127) / 255).min(255) as u8;
            data[idx + 3] = (a + (data[idx + 3] as u32 * inv_a + 127) / 255).min(255) as u8;
        }
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    // Cubic bezier circle approximation constant.
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    if r > 0.0 {
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    }
    pb.line_to(x + w, y + h - r);
    if r > 0.0 {
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    }
    pb.line_to(x + r, y + h);
    if r > 0.0 {
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    }
    pb.line_to(x, y + r);
    if r > 0.0 {
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    }
    pb.close();
    pb.finish()
}

/// Truncate `name` to at most `max_chars` characters, respecting Unicode char boundaries.
pub fn truncate_window_name(name: &str, max_chars: usize) -> String {
    if name.chars().count() > max_chars {
        let upto = name
            .char_indices()
            .nth(max_chars)
            .map(|(i, _)| i)
            .unwrap_or(name.len());
        name[..upto].to_string()
    } else {
        name.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardRect {
    pub window_index: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl CardRect {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

/// Stable pointer hit target tagged with the painted layout generation it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitTarget {
    pub wid: String,
    pub layout_gen: u64,
}

/// Binds pointer hit-testing strictly to the last painted frame and tracks layout
/// generations so unpainted updates never swap the hit map and stale destructive clicks
/// (generated before a layout change or queued across a layout change) are discarded.
#[derive(Debug, Default)]
pub struct FrameHitMap {
    pending_cards: Option<Vec<(CardRect, String)>>,
    painted_cards: Vec<(CardRect, String)>,
    painted_layout_gen: u64,
    layout_changed_at: f64,
}

impl FrameHitMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage a frame's hit map without altering the currently displayed hit map until paint.
    pub fn stage_frame(&mut self, cards: Vec<(CardRect, String)>) {
        self.pending_cards = Some(cards);
    }

    /// Commit the staged frame when it is actually painted on screen at `now_uptime`.
    /// Hover-only redraws (identical card geometry and window IDs) keep the existing
    /// layout generation and timestamp so clicks are not falsely invalidated.
    pub fn commit_painted_frame(&mut self, now_uptime: f64) {
        if let Some(next_cards) = self.pending_cards.take() {
            let layout_changed = next_cards != self.painted_cards;
            self.painted_cards = next_cards;
            if layout_changed {
                self.painted_layout_gen = self.painted_layout_gen.saturating_add(1);
                self.layout_changed_at = now_uptime;
            }
        }
    }

    /// Clear both staged and painted hit maps when the overlay hides.
    pub fn clear(&mut self, now_uptime: f64) {
        self.pending_cards = None;
        if !self.painted_cards.is_empty() {
            self.painted_cards.clear();
            self.painted_layout_gen = self.painted_layout_gen.saturating_add(1);
            self.layout_changed_at = now_uptime;
        }
    }

    /// Hit-test `(x, y)` against the currently painted frame. Rejects events whose hardware
    /// timestamp predates the latest painted layout change.
    pub fn hit_test(&self, x: f32, y: f32, event_timestamp: f64) -> Option<HitTarget> {
        if event_timestamp > 0.0 && event_timestamp < self.layout_changed_at {
            return None;
        }
        self.painted_cards
            .iter()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, wid)| HitTarget {
                wid: wid.clone(),
                layout_gen: self.painted_layout_gen,
            })
    }

    /// Validate a destructive click (`MiddleClick`) against the currently painted layout
    /// generation and ensure no unpainted layout change is pending.
    pub fn accepts_destructive_click(&self, target: &HitTarget) -> bool {
        if target.layout_gen != self.painted_layout_gen {
            return false;
        }
        if let Some(ref pending) = self.pending_cards
            && *pending != self.painted_cards
        {
            return false;
        }
        self.painted_cards.iter().any(|(_, wid)| wid == &target.wid)
    }
}

#[derive(Debug, Clone)]
pub struct LayoutPlan {
    pub width: u32,
    pub height: u32,
    pub visible_range: std::ops::Range<usize>,
    pub cards: Vec<CardRect>,
    pub show_footer: bool,
}

pub struct Renderer {
    config: Config,
    pub icons: IconCache,
    fonts: FontAtlas,
    pixmap: Option<Pixmap>,
    output_bounds: Option<(u32, u32)>,
    bg_color: Rgba8,
    text_color: Rgba8,
    normal_border: Rgba8,
    hover_color: Rgba8,
}

impl Renderer {
    pub fn new(config: Config) -> Self {
        let icons = IconCache::new(&config.icons);
        let mut fonts = FontAtlas::from_config(&config);
        fonts.prewarm_ascii(config.fonts.text_font.size.max(8.0));
        let bg_color = Rgba8::from_hex(
            &config.colors.bg_color,
            Rgba8 {
                r: 0x1E,
                g: 0x1E,
                b: 0x2E,
                a: 255,
            },
        );
        let text_color = Rgba8::from_hex(
            &config.colors.text_color,
            Rgba8 {
                r: 0x6C,
                g: 0x70,
                b: 0x86,
                a: 255,
            },
        );
        let normal_border = Rgba8::from_hex(
            &config.colors.normal_group_color,
            Rgba8 {
                r: 0x31,
                g: 0x32,
                b: 0x44,
                a: 255,
            },
        );
        let hover_color = Rgba8::from_hex(
            &config.colors.group_hover_color,
            Rgba8 {
                r: 0xB4,
                g: 0xBE,
                b: 0xFE,
                a: 255,
            },
        );

        Self {
            config,
            icons,
            fonts,
            pixmap: None,
            output_bounds: None,
            bg_color,
            text_color,
            normal_border,
            hover_color,
        }
    }

    /// Inform the layout engine of the active Wayland output logical size so the
    /// overlay never overflows small screens.
    pub fn set_output_bounds(&mut self, bounds: Option<(u32, u32)>) {
        self.output_bounds = bounds;
    }

    pub fn card_height(&self) -> f32 {
        self.card_height_for_name_lines(1)
    }

    fn card_height_for_name_lines(&self, name_lines: usize) -> f32 {
        let has_icon = self.config.ui.items.contains(&UiItem::Icon);
        let text_size = self.config.fonts.text_font.size.max(8.0);
        let icon_font_size = self.config.fonts.icon_font.size.max(8.0);
        let name_lines = name_lines.clamp(1, TITLE_MAX_LINES);

        let mut text_h = 0.0f32;
        let mut lines = 0usize;
        for item in &self.config.ui.items {
            match item {
                UiItem::Icon => {}
                UiItem::Name => {
                    text_h += text_size * 1.2 * name_lines as f32;
                    lines += name_lines;
                }
                UiItem::GroupName => {
                    text_h += text_size * 0.85 * 1.2;
                    lines += 1;
                }
                UiItem::GroupLabel => {
                    text_h += icon_font_size * 1.2;
                    lines += 1;
                }
            }
        }
        if lines > 1 {
            text_h += TEXT_LINE_GAP * (lines - 1) as f32;
        }
        let icon_h = if has_icon {
            self.config.icons.visible_icon_size.max(16.0)
        } else {
            0.0
        };
        let content_h = text_h.max(icon_h).max(20.0);
        (content_h + CARD_PAD_Y * 2.0).ceil()
    }

    fn max_text_width(&self, card_w: f32) -> f32 {
        let icon_offset = if self.config.ui.items.contains(&UiItem::Icon) {
            self.config.icons.visible_icon_size.max(16.0) + ICON_TEXT_GAP
        } else {
            0.0
        };
        (card_w - CARD_PAD_X * 2.0 - icon_offset).max(0.0)
    }

    pub fn wrap_title(&mut self, title: &str, card_w: f32) -> Vec<String> {
        let text_size = self.config.fonts.text_font.size.max(8.0);
        let max_w = self.max_text_width(card_w);
        self.fonts
            .wrap_lines(title, FontSlot::Text, text_size, max_w, TITLE_MAX_LINES)
    }

    /// Compute layout dimensions and O(1) visible window slice for `windows`, wrapping
    /// long titles onto up to 2 lines while staying strictly inside screen bounds.
    pub fn compute_layout(
        &mut self,
        windows: &[WindowEntry],
        focus_index: usize,
    ) -> (LayoutPlan, Vec<Vec<String>>) {
        let total_windows = windows.len();
        let spacing = self.config.sizes.group_spacing.max(0.0);
        let stroke = self.config.sizes.group_rect_stroke_width.max(0.0);
        let has_name = self.config.ui.items.contains(&UiItem::Name);
        let base_card_h = self.card_height_for_name_lines(1);

        if self.config.ui.orientation == Orientation::Horizontal {
            let card_w = (self.config.sizes.window_size.width / 1.5).clamp(140.0, 340.0);
            let mut max_w = self.config.sizes.window_size.width.clamp(1200.0, 1600.0);
            if let Some((out_w, _)) = self.output_bounds {
                max_w = max_w.min((out_w as f32 * 0.90).max(card_w + PANEL_PAD * 2.0));
            }
            let avail_w = (max_w - PANEL_PAD * 2.0 - stroke * 2.0).max(card_w);
            let max_visible = (((avail_w + spacing) / (card_w + spacing)).floor() as usize).max(1);
            let visible = visible_slice(total_windows, focus_index, max_visible);
            let show_footer = total_windows > visible.len();
            let count = visible.len().max(1);

            let mut wrapped = Vec::with_capacity(visible.len());
            let mut row_card_h = base_card_h;
            for win_idx in visible.clone() {
                let lines = if has_name {
                    self.wrap_title(&windows[win_idx].name, card_w)
                } else {
                    Vec::new()
                };
                row_card_h = row_card_h.max(self.card_height_for_name_lines(lines.len().max(1)));
                wrapped.push(lines);
            }

            let width = (PANEL_PAD * 2.0
                + stroke * 2.0
                + count as f32 * card_w
                + count.saturating_sub(1) as f32 * spacing)
                .ceil() as u32;
            let height = (PANEL_PAD * 2.0
                + stroke * 2.0
                + row_card_h
                + if show_footer { FOOTER_HEIGHT } else { 0.0 })
            .min(
                self.config
                    .sizes
                    .window_size
                    .height
                    .max(row_card_h + PANEL_PAD * 2.0),
            )
            .ceil() as u32;

            let mut cards = Vec::with_capacity(visible.len());
            for (slot, win_idx) in visible.clone().enumerate() {
                cards.push(CardRect {
                    window_index: win_idx,
                    x: PANEL_PAD + stroke + slot as f32 * (card_w + spacing),
                    y: PANEL_PAD + stroke,
                    w: card_w,
                    h: row_card_h,
                });
            }

            return (
                LayoutPlan {
                    width: width.max(100),
                    height: height.max(60),
                    visible_range: visible,
                    cards,
                    show_footer,
                },
                wrapped,
            );
        }

        // Vertical orientation (default).
        let max_card_h = self.card_height_for_name_lines(TITLE_MAX_LINES);
        let min_panel_h = max_card_h + PANEL_PAD * 2.0 + stroke * 2.0;
        let mut max_h = self.config.sizes.window_size.height.max(min_panel_h);
        if let Some((_, out_h)) = self.output_bounds {
            max_h = max_h.min((out_h as f32 * 0.90).max(min_panel_h));
        }
        let mut card_w = self.config.sizes.window_size.width.clamp(180.0, 1160.0);
        if let Some((out_w, _)) = self.output_bounds {
            card_w = card_w.min((out_w as f32 * 0.90 - PANEL_PAD * 2.0 - stroke * 2.0).max(180.0));
        }

        if total_windows == 0 {
            let width = (card_w + PANEL_PAD * 2.0 + stroke * 2.0).ceil() as u32;
            return (
                LayoutPlan {
                    width: width.max(120),
                    height: 60,
                    visible_range: 0..0,
                    cards: Vec::new(),
                    show_footer: false,
                },
                Vec::new(),
            );
        }

        let focus = focus_index.min(total_windows - 1);
        let chrome_h = PANEL_PAD * 2.0 + stroke * 2.0;
        let avail_no_footer = (max_h - chrome_h).max(max_card_h);
        let avail_with_footer = (max_h - chrome_h - FOOTER_HEIGHT).max(max_card_h);

        // Expand outward from `focus` while total card height fits strictly inside `max_h`.
        // Work is O(visible_cards) regardless of total window count (e.g. 500).
        let mut start = focus;
        let mut end = focus + 1;
        let focus_lines = if has_name {
            self.wrap_title(&windows[focus].name, card_w)
        } else {
            Vec::new()
        };
        let focus_h = self.card_height_for_name_lines(focus_lines.len().max(1));
        let mut used_h = focus_h;
        let mut items_before: Vec<(usize, f32, Vec<String>)> = Vec::new();
        let mut items_after: Vec<(usize, f32, Vec<String>)> = Vec::new();
        let mut step_before = true;

        while start > 0 || end < total_windows {
            let pick_before = if start == 0 {
                false
            } else if end >= total_windows {
                true
            } else {
                step_before
            };
            step_before = !step_before;

            let cand_idx = if pick_before { start - 1 } else { end };
            let lines = if has_name {
                self.wrap_title(&windows[cand_idx].name, card_w)
            } else {
                Vec::new()
            };
            let cand_h = self.card_height_for_name_lines(lines.len().max(1));
            let next_used = used_h + spacing + cand_h;
            let next_count = (end - start) + 1;
            let budget = if next_count == total_windows {
                avail_no_footer
            } else {
                avail_with_footer
            };

            if next_used <= budget {
                used_h = next_used;
                if pick_before {
                    start -= 1;
                    items_before.push((cand_idx, cand_h, lines));
                } else {
                    end += 1;
                    items_after.push((cand_idx, cand_h, lines));
                }
            } else {
                let other_idx = if pick_before && end < total_windows {
                    Some((false, end))
                } else if !pick_before && start > 0 {
                    Some((true, start - 1))
                } else {
                    None
                };
                if let Some((other_before, oidx)) = other_idx {
                    let olines = if has_name {
                        self.wrap_title(&windows[oidx].name, card_w)
                    } else {
                        Vec::new()
                    };
                    let oh = self.card_height_for_name_lines(olines.len().max(1));
                    let onext = used_h + spacing + oh;
                    if onext <= budget {
                        used_h = onext;
                        if other_before {
                            start -= 1;
                            items_before.push((oidx, oh, olines));
                        } else {
                            end += 1;
                            items_after.push((oidx, oh, olines));
                        }
                        continue;
                    }
                }
                break;
            }
        }

        let visible = start..end;
        let show_footer = total_windows > visible.len();
        let width = (card_w + PANEL_PAD * 2.0 + stroke * 2.0).ceil() as u32;
        let height = (chrome_h + used_h + if show_footer { FOOTER_HEIGHT } else { 0.0 })
            .min(max_h)
            .ceil() as u32;

        let mut cards = Vec::with_capacity(visible.len());
        let mut wrapped = Vec::with_capacity(visible.len());
        let mut cursor_y = PANEL_PAD + stroke;

        for (win_idx, h, lines) in items_before.into_iter().rev() {
            cards.push(CardRect {
                window_index: win_idx,
                x: PANEL_PAD + stroke,
                y: cursor_y,
                w: card_w,
                h,
            });
            wrapped.push(lines);
            cursor_y += h + spacing;
        }
        cards.push(CardRect {
            window_index: focus,
            x: PANEL_PAD + stroke,
            y: cursor_y,
            w: card_w,
            h: focus_h,
        });
        wrapped.push(focus_lines);
        cursor_y += focus_h + spacing;
        for (win_idx, h, lines) in items_after {
            cards.push(CardRect {
                window_index: win_idx,
                x: PANEL_PAD + stroke,
                y: cursor_y,
                w: card_w,
                h,
            });
            wrapped.push(lines);
            cursor_y += h + spacing;
        }

        (
            LayoutPlan {
                width: width.max(120),
                height: height.max(60),
                visible_range: visible,
                cards,
                show_footer,
            },
            wrapped,
        )
    }

    /// Render the visible slice of `windows` into our reusable `Pixmap` and return
    /// `(layout, rgba_pixmap)`. Only touches the O(1) visible cards.
    pub fn render(
        &mut self,
        windows: &[WindowEntry],
        focus_index: usize,
        hovered_index: Option<usize>,
    ) -> Option<(LayoutPlan, &Pixmap)> {
        let (plan, wrapped_titles) = self.compute_layout(windows, focus_index);

        let needs_alloc = match self.pixmap {
            Some(ref pm) => pm.width() != plan.width || pm.height() != plan.height,
            None => true,
        };
        if needs_alloc {
            self.pixmap = Pixmap::new(plan.width, plan.height);
        }
        let mut pixmap = self.pixmap.take()?;
        pixmap.fill(Color::TRANSPARENT);

        // 1. Rounded overlay panel background.
        if let Some(bg_path) = rounded_rect_path(
            0.0,
            0.0,
            plan.width as f32,
            plan.height as f32,
            PANEL_RADIUS,
        ) {
            let mut paint = Paint::default();
            paint.set_color(self.bg_color.to_skia());
            paint.anti_alias = true;
            pixmap.fill_path(
                &bg_path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }

        let show_icon = self.config.ui.items.contains(&UiItem::Icon);
        let icon_size = self.config.icons.visible_icon_size.max(16.0);
        let text_size = self.config.fonts.text_font.size.max(8.0);
        let icon_font_size = self.config.fonts.icon_font.size.max(8.0);
        let stroke_w = self.config.sizes.group_rect_stroke_width.max(0.0);

        let selected_fill = self.hover_color.with_alpha_mul(0.15);
        let secondary_text = self.text_color.with_alpha_mul(0.7);

        // 2. Render only visible cards (O(visible) even with 500+ windows).
        for (card_slot, card) in plan.cards.iter().enumerate() {
            let win = &windows[card.window_index];
            let is_selected = card.window_index == focus_index;
            let is_hovered = hovered_index == Some(card.window_index);

            if let Some(card_path) = rounded_rect_path(card.x, card.y, card.w, card.h, CARD_RADIUS)
            {
                if is_selected {
                    let mut fill_paint = Paint::default();
                    fill_paint.set_color(selected_fill.to_skia());
                    fill_paint.anti_alias = true;
                    pixmap.fill_path(
                        &card_path,
                        &fill_paint,
                        FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }

                if stroke_w > 0.0 {
                    let mut stroke_paint = Paint::default();
                    stroke_paint.set_color(if is_selected || is_hovered {
                        self.hover_color.to_skia()
                    } else {
                        self.normal_border.to_skia()
                    });
                    stroke_paint.anti_alias = true;
                    let stroke = Stroke {
                        width: stroke_w,
                        ..Stroke::default()
                    };
                    pixmap.stroke_path(
                        &card_path,
                        &stroke_paint,
                        &stroke,
                        Transform::identity(),
                        None,
                    );
                }
            }

            let mut content_x = card.x + CARD_PAD_X;
            if show_icon {
                if let Some(icon_pm) = self.icons.get_or_load(&win.class) {
                    let ix = content_x.round() as i32;
                    let iy = (card.y + (card.h - icon_pm.height() as f32) * 0.5).round() as i32;
                    pixmap.draw_pixmap(
                        ix,
                        iy,
                        (*icon_pm).as_ref(),
                        &PixmapPaint::default(),
                        Transform::identity(),
                        None,
                    );
                }
                content_x += icon_size + ICON_TEXT_GAP;
            }

            let max_text_w = (card.x + card.w - CARD_PAD_X - content_x).max(0.0);
            let mut line_y = card.y + CARD_PAD_Y;

            for item in &self.config.ui.items {
                match item {
                    UiItem::Icon => {}
                    UiItem::Name => {
                        let color = if is_selected {
                            self.hover_color
                        } else {
                            self.text_color
                        };
                        let title_lines = &wrapped_titles[card_slot];
                        for line in title_lines {
                            let baseline = line_y + text_size;
                            self.fonts.draw_text(
                                &mut pixmap,
                                content_x,
                                baseline,
                                line,
                                FontSlot::Text,
                                text_size,
                                color,
                                max_text_w,
                            );
                            line_y += text_size * 1.2 + TEXT_LINE_GAP;
                        }
                    }
                    UiItem::GroupName => {
                        let sz = text_size * 0.85;
                        let baseline = line_y + sz;
                        self.fonts.draw_text(
                            &mut pixmap,
                            content_x,
                            baseline,
                            &win.group_name,
                            FontSlot::Text,
                            sz,
                            secondary_text,
                            max_text_w,
                        );
                        line_y += sz * 1.2 + TEXT_LINE_GAP;
                    }
                    UiItem::GroupLabel => {
                        let baseline = line_y + icon_font_size;
                        self.fonts.draw_text(
                            &mut pixmap,
                            content_x,
                            baseline,
                            &win.group_label,
                            FontSlot::Icon,
                            icon_font_size,
                            secondary_text,
                            max_text_w,
                        );
                        line_y += icon_font_size * 1.2 + TEXT_LINE_GAP;
                    }
                }
            }
        }

        // 3. Compact position indicator when virtualized (e.g., "12 / 500").
        if plan.show_footer && !windows.is_empty() {
            let footer_text = format!(
                "{} / {}",
                focus_index.min(windows.len() - 1) + 1,
                windows.len()
            );
            let sz = (text_size * 0.72).clamp(10.0, 14.0);
            let baseline = plan.height as f32 - PANEL_PAD * 0.65;
            self.fonts.draw_text(
                &mut pixmap,
                PANEL_PAD + stroke_w + 4.0,
                baseline,
                &footer_text,
                FontSlot::Text,
                sz,
                secondary_text,
                (plan.width as f32 - PANEL_PAD * 2.0).max(0.0),
            );
        }

        self.pixmap = Some(pixmap);
        Some((plan, self.pixmap.as_ref()?))
    }

    /// Release the backing pixmap buffer and transient oversized fallback font buffers when idle
    /// to minimize resident memory.
    pub fn release_surface_memory(&mut self) {
        self.pixmap = None;
        self.fonts.release_oversized_fallbacks();
    }
}

/// Convert premultiplied RGBA8888 (`tiny-skia`) to Wayland `ARGB8888` (BGRA byte order on LE).
pub fn rgba_to_argb8888(src_rgba: &[u8], dst_bgra: &mut [u8]) {
    debug_assert_eq!(src_rgba.len(), dst_bgra.len());
    for (s, d) in src_rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst_bgra.as_chunks_mut::<4>().0.iter_mut())
    {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_windows(n: usize) -> Vec<WindowEntry> {
        (0..n)
            .map(|i| WindowEntry {
                id: (100 + i).to_string(),
                name: format!("Firefox Window #{i}"),
                class: "firefox".into(),
                group_name: "www".into(),
                group_label: "W".into(),
            })
            .collect()
    }

    #[test]
    fn truncate_short_name_unchanged() {
        assert_eq!(truncate_window_name("hello", 31), "hello");
    }

    #[test]
    fn truncate_at_exact_limit_unchanged() {
        let name = "a".repeat(31);
        assert_eq!(truncate_window_name(&name, 31), name);
    }

    #[test]
    fn truncate_over_limit() {
        let name = "a".repeat(40);
        let result = truncate_window_name(&name, 31);
        assert_eq!(result.chars().count(), 31);
        assert_eq!(result, "a".repeat(31));
    }

    #[test]
    fn truncate_multibyte_unicode() {
        let name = "😀".repeat(40);
        let result = truncate_window_name(&name, 10);
        assert_eq!(result.chars().count(), 10);
        assert_eq!(result, "😀".repeat(10));
    }

    #[test]
    fn truncate_zero_max() {
        assert_eq!(truncate_window_name("anything", 0), "");
    }

    #[test]
    fn hex_color_parses_rgb_and_rgba() {
        let c = Rgba8::from_hex(
            "#1E1E2E",
            Rgba8 {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
        );
        assert_eq!((c.r, c.g, c.b, c.a), (0x1E, 0x1E, 0x2E, 255));
        let c2 = Rgba8::from_hex(
            "#B4BEFE80",
            Rgba8 {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
        );
        assert_eq!((c2.r, c2.g, c2.b, c2.a), (0xB4, 0xBE, 0xFE, 0x80));
    }

    #[test]
    fn renderer_draws_500_windows_within_bounds_and_virtualizes() {
        let cfg = Config::default();
        let mut renderer = Renderer::new(cfg);
        let wins = sample_windows(500);
        let (plan, pm) = renderer.render(&wins, 250, None).expect("render failed");
        assert!(plan.show_footer);
        assert!(plan.cards.len() < 30);
        assert!(plan.cards.iter().any(|c| c.window_index == 250));
        assert!(pm.height() <= 1000);
        assert!(pm.data().iter().any(|&b| b > 0));
    }

    #[test]
    fn missing_glyph_uses_system_fallback_and_draws_visible_box_when_absent() {
        let mut cfg = Config::default();
        cfg.fonts.text_font.fonts = Vec::new();
        cfg.fonts.icon_font.fonts = Vec::new();
        let mut atlas = FontAtlas::from_config(&cfg);
        // Simulate a configured primary font that lacks Greek (non-empty text_fonts)
        // so the lazy system fallback path must trigger for Greek text.
        atlas.text_fonts = vec![Vec::new()];
        atlas.loaded_fallback_paths.clear();
        let white = Rgba8 {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        };

        // Query an unmapped codepoint BEFORE Greek so fallback discovery must not
        // permanently skip static candidate fonts after a single miss.
        let tofu = rasterize_tofu_box(18.0);
        let missing_glyph = atlas.get_glyph(FontSlot::Text, '\u{10FFFD}', 18.0).clone();
        assert_eq!(
            missing_glyph.alpha, tofu.alpha,
            "unmapped glyph must render the fallback tofu box"
        );
        let reads_after_first_miss = atlas.fallback_disk_reads;

        // A second distinct unsupported codepoint must NOT reread cached candidate fonts.
        let missing_glyph_2 = atlas.get_glyph(FontSlot::Text, '\u{10FFFC}', 18.0).clone();
        assert_eq!(missing_glyph_2.alpha, tofu.alpha);
        assert_eq!(
            atlas.fallback_disk_reads, reads_after_first_miss,
            "second unsupported glyph must not reread static candidate fonts from disk"
        );

        let alpha_glyph = atlas.get_glyph(FontSlot::Text, 'Α', 18.0).clone();
        assert!(
            alpha_glyph.alpha.iter().any(|&a| a > 0),
            "Greek glyph must have visible pixels"
        );
        assert_ne!(
            (alpha_glyph.width, alpha_glyph.height, &alpha_glyph.alpha),
            (tofu.width, tofu.height, &tofu.alpha),
            "Greek glyph must render a real glyph from fallback font, not the tofu box"
        );

        let mut pm_greek = Pixmap::new(140, 40).unwrap();
        atlas.draw_text(
            &mut pm_greek,
            4.0,
            24.0,
            "Αλφα",
            FontSlot::Text,
            18.0,
            white,
            130.0,
        );
        let greek_pixels = pm_greek
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0)
            .count();
        assert!(greek_pixels > 0, "Greek text must render via fallback font");

        // An unmapped codepoint not present in any font must draw a visible tofu box.
        let mut pm_missing = Pixmap::new(60, 40).unwrap();
        atlas.draw_text(
            &mut pm_missing,
            4.0,
            24.0,
            "\u{10FFFD}",
            FontSlot::Text,
            18.0,
            white,
            50.0,
        );
        let box_pixels = pm_missing
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0)
            .count();
        assert!(box_pixels > 0, "unmapped glyph must draw a visible box");
    }

    #[test]
    fn memory_capped_fallback_uses_coverage_cache_without_rereading_on_misses() {
        let mut cfg = Config::default();
        cfg.fonts.text_font.fonts = Vec::new();
        cfg.fonts.icon_font.fonts = Vec::new();
        let mut atlas = FontAtlas::from_config(&cfg);
        atlas.text_fonts = vec![Vec::new()];
        atlas.loaded_fallback_paths.clear();
        // Force 0-byte RAM cap so all readable fallback fonts index via compact coverage only.
        atlas.max_fallback_font_bytes = 0;

        let tofu = rasterize_tofu_box(18.0);
        let m1 = atlas.get_glyph(FontSlot::Text, '\u{10FFFD}', 18.0).clone();
        assert_eq!(m1.alpha, tofu.alpha);
        assert!(
            atlas.fallback_fonts.is_empty(),
            "memory cap must prevent retaining oversized font buffers in RAM"
        );
        assert!(
            atlas.oversized_fallback_lru.is_empty(),
            "unsupported miss scan must not retain oversized font buffers in the LRU"
        );
        let reads_after_index = atlas.fallback_disk_reads;

        // Repeated unsupported glyphs hit coverage ranges in RAM with zero disk reads.
        let m2 = atlas.get_glyph(FontSlot::Text, '\u{10FFFC}', 18.0).clone();
        assert_eq!(m2.alpha, tofu.alpha);
        assert_eq!(
            atlas.fallback_disk_reads, reads_after_index,
            "unsupported glyph must not reread coverage-indexed fonts from disk"
        );

        // Supported Greek glyphs match coverage: first glyph loads the oversized fallback into the
        // bounded LRU source (at most 1 disk read), and subsequent distinct uncached glyphs reuse
        // it with zero additional disk reads.
        let greek = atlas.get_glyph(FontSlot::Text, 'Α', 18.0).clone();
        assert!(greek.alpha.iter().any(|&a| a > 0));
        assert_ne!(
            (greek.width, greek.height, &greek.alpha),
            (tofu.width, tofu.height, &tofu.alpha),
            "coverage-indexed fallback must still render real glyphs"
        );
        let reads_after_first_supported = atlas.fallback_disk_reads;
        assert!(
            reads_after_first_supported <= reads_after_index + 1,
            "first supported glyph should require at most one disk read"
        );
        assert!(
            atlas.oversized_fallback_lru.len() <= MAX_OVERSIZED_FALLBACK_LRU,
            "oversized fallback LRU must remain bounded"
        );

        for ch in ['Β', 'Γ', 'Δ', 'Ω'] {
            let g = atlas.get_glyph(FontSlot::Text, ch, 18.0).clone();
            assert!(g.alpha.iter().any(|&a| a > 0));
            assert_ne!(
                (g.width, g.height, &g.alpha),
                (tofu.width, tofu.height, &tofu.alpha),
                "distinct supported glyph {ch} must render a real glyph"
            );
        }
        assert_eq!(
            atlas.fallback_disk_reads, reads_after_first_supported,
            "subsequent distinct uncached supported glyphs must reuse the bounded LRU font source without rereading from disk"
        );

        atlas.release_oversized_fallbacks();
        assert!(atlas.oversized_fallback_lru.is_empty());
    }

    #[test]
    fn frame_hit_map_binds_to_painted_frame_and_discards_stale_destructive_clicks() {
        let card0 = CardRect {
            window_index: 0,
            x: 10.0,
            y: 10.0,
            w: 200.0,
            h: 40.0,
        };
        let card1 = CardRect {
            window_index: 1,
            x: 10.0,
            y: 60.0,
            w: 200.0,
            h: 40.0,
        };

        let mut map = FrameHitMap::new();
        // Staged frame is NOT active for hit-testing until paint commits it.
        map.stage_frame(vec![(card0, "10".into()), (card1, "20".into())]);
        assert!(
            map.hit_test(20.0, 20.0, 100.0).is_none(),
            "hit map must not be published before paint"
        );

        // Commit frame 1 at t = 100.0.
        map.commit_painted_frame(100.0);
        let hit_win10 = map
            .hit_test(20.0, 20.0, 100.1)
            .expect("painted frame must hit-test");
        assert_eq!(hit_win10.wid, "10");
        assert!(map.accepts_destructive_click(&hit_win10));

        // Hover-only redraw with identical cards preserves layout generation and timestamp.
        map.stage_frame(vec![(card0, "10".into()), (card1, "20".into())]);
        assert!(map.accepts_destructive_click(&hit_win10));
        map.commit_painted_frame(100.2);
        assert!(map.accepts_destructive_click(&hit_win10));
        assert_eq!(
            map.hit_test(20.0, 20.0, 100.15).map(|t| t.wid),
            Some("10".into())
        );

        // MRU wake stages a layout shift (window 10 closed -> window 20 shifts into card0),
        // NOT painted yet: displayed hit map still reports "10", while destructive clicks are held.
        map.stage_frame(vec![(card0, "20".into())]);
        assert_eq!(
            map.hit_test(20.0, 20.0, 100.3).map(|t| t.wid),
            Some("10".into()),
            "unpainted layout update must not swap the displayed hit map"
        );
        assert!(
            !map.accepts_destructive_click(&hit_win10),
            "destructive click must be discarded while a layout-changing frame is pending"
        );

        // Paint commits the shifted layout at t = 100.5.
        map.commit_painted_frame(100.5);
        // Click generated at t = 100.4 (before the shifted layout painted) must be discarded.
        assert!(
            map.hit_test(20.0, 20.0, 100.4).is_none(),
            "click predating painted layout change must not hit newly shifted window 20"
        );
        // Earlier captured target from generation 1 is also rejected as stale.
        assert!(!map.accepts_destructive_click(&hit_win10));

        // Fresh click at t = 100.6 on the new painted frame hits window 20 cleanly.
        let hit_win20 = map
            .hit_test(20.0, 20.0, 100.6)
            .expect("fresh click after paint must hit new card");
        assert_eq!(hit_win20.wid, "20");
        assert!(map.accepts_destructive_click(&hit_win20));
    }

    #[test]
    fn short_multibyte_title_fits_without_ellipsis() {
        let mut renderer = Renderer::new(Config::default());
        let title = "日本語のウィンドウ名😀🚀";

        assert_eq!(renderer.wrap_title(title, 500.0), [title]);
    }

    #[test]
    fn long_title_wraps_onto_two_lines_and_keeps_small_screen_layout_valid() {
        let mut cfg = Config::default();
        cfg.sizes.window_size.width = 300.0;
        let mut renderer = Renderer::new(cfg);

        let lines = renderer.wrap_title("Alpha Terminal - Coding Group", 300.0);
        assert_eq!(lines.len(), 2, "expected 2 wrapped lines, got {lines:?}");
        assert!(
            !lines[1].ends_with("..."),
            "2-line title should not be cut: {lines:?}"
        );
        assert_eq!(lines.join(" "), "Alpha Terminal - Coding Group");

        let very_long =
            "Alpha Terminal - Coding Group With An Extra Long Window Title That Needs Cutting";
        let clipped = renderer.wrap_title(very_long, 300.0);
        assert_eq!(clipped.len(), 2);
        assert!(
            clipped[1].ends_with("..."),
            "3+ line title should truncate on line 2: {clipped:?}"
        );

        // Verify 40 long-title windows stay strictly within 90% of a 1280x720 screen
        // with non-overlapping cards and focus visible.
        renderer.set_output_bounds(Some((1280, 720)));
        let wins: Vec<_> = (0..40)
            .map(|i| WindowEntry {
                id: (100 + i).to_string(),
                name: format!("Alpha Terminal - Coding Group #{i}"),
                class: "firefox".into(),
                group_name: "code".into(),
                group_label: "C".into(),
            })
            .collect();
        let (plan, pm) = renderer.render(&wins, 1, None).expect("render failed");
        assert!(plan.show_footer);
        assert!(
            pm.height() <= 648,
            "height {} exceeded 90% of 720p",
            pm.height()
        );
        assert!(plan.cards.iter().any(|c| c.window_index == 1));
        for pair in plan.cards.windows(2) {
            assert!(
                pair[0].y + pair[0].h <= pair[1].y + 0.01,
                "cards overlap: {:?} vs {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn renderer_clamps_to_small_output_bounds() {
        let cfg = Config::default();
        let mut renderer = Renderer::new(cfg);
        renderer.set_output_bounds(Some((1280, 720)));
        let wins = sample_windows(500);
        let (plan, pm) = renderer.render(&wins, 42, None).expect("render failed");
        assert!(plan.show_footer);
        assert!(
            pm.height() <= 648,
            "height {} exceeded 90% of 720p",
            pm.height()
        );
        assert!(plan.cards.iter().any(|c| c.window_index == 42));
    }

    #[test]
    fn renderer_supports_horizontal_orientation() {
        let mut cfg = Config::default();
        cfg.ui.orientation = Orientation::Horizontal;
        let mut renderer = Renderer::new(cfg);
        let wins = sample_windows(20);
        let (plan, _pm) = renderer.render(&wins, 5, Some(5)).expect("render failed");
        assert!(!plan.cards.is_empty());
        assert!(plan.cards.iter().any(|c| c.window_index == 5));
    }
}
