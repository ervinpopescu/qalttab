use std::collections::HashMap;
use std::path::Path;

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
const FOOTER_HEIGHT: f32 = 22.0;
const MAX_GLYPH_CACHE: usize = 2048;

const FALLBACK_SYSTEM_FONTS: &[&str] = &[
    "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/gnu-free/FreeSans.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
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
    cache: HashMap<(FontSlot, char, u16), GlyphBitmap>,
}

impl FontAtlas {
    pub fn from_config(config: &Config) -> Self {
        let mut text_fonts = load_font_list(&config.fonts.text_font.fonts);
        let icon_fonts = load_font_list(&config.fonts.icon_font.fonts);

        if text_fonts.is_empty() {
            for candidate in FALLBACK_SYSTEM_FONTS {
                if let Ok(bytes) = std::fs::read(candidate)
                    && Face::parse(&bytes, 0).is_ok()
                {
                    log::info!("Using fallback system font: {candidate}");
                    text_fonts.push(bytes);
                    break;
                }
            }
        }

        Self {
            text_fonts,
            icon_fonts,
            cache: HashMap::with_capacity(256),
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

    fn rasterize_glyph(&self, slot: FontSlot, ch: char, size_px: f32) -> GlyphBitmap {
        let primary = match slot {
            FontSlot::Text => &self.text_fonts,
            FontSlot::Icon => &self.icon_fonts,
        };
        let secondary = match slot {
            FontSlot::Text => &self.icon_fonts,
            FontSlot::Icon => &self.text_fonts,
        };

        for font_bytes in primary.iter().chain(secondary.iter()) {
            let Ok(face) = Face::parse(font_bytes, 0) else {
                continue;
            };
            let Some(gid) = face.glyph_index(ch) else {
                continue;
            };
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
                return GlyphBitmap {
                    width: 0,
                    height: 0,
                    bearing_x: 0,
                    bearing_y: 0,
                    advance,
                    alpha: Vec::new(),
                };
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
                return GlyphBitmap {
                    width: 0,
                    height: 0,
                    bearing_x: 0,
                    bearing_y: 0,
                    advance,
                    alpha: Vec::new(),
                };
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

            // Extract single alpha channel (~4x smaller than RGBA).
            let alpha: Vec<u8> = pm.data().as_chunks::<4>().0.iter().map(|p| p[3]).collect();
            return GlyphBitmap {
                width,
                height,
                bearing_x: x0,
                bearing_y: y1,
                advance,
                alpha,
            };
        }

        // Fallback advance if no font contains the glyph.
        GlyphBitmap {
            width: 0,
            height: 0,
            bearing_x: 0,
            bearing_y: 0,
            advance: if ch.is_whitespace() {
                size_px * 0.35
            } else {
                size_px * 0.5
            },
            alpha: Vec::new(),
        }
    }

    /// Pre-rasterize printable ASCII glyphs at the configured text sizes so the very
    /// first Alt+Tab press does zero cold glyph rasterization (~25 KB RAM).
    pub fn prewarm_ascii(&mut self, text_size: f32) {
        for ch in ' '..='~' {
            let _ = self.get_glyph(FontSlot::Text, ch, text_size);
        }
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

        // Measure full width first; if it overflows `max_width`, reserve room for "...".
        let mut total_w = 0.0f32;
        for ch in text.chars() {
            total_w += self.get_glyph(slot, ch, size_px).advance;
        }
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
            if cursor_x - x + glyph.advance > draw_limit {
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

fn format_card_name(name: &str) -> String {
    if name.chars().count() > 35 {
        let mut s = truncate_window_name(name, 35);
        s.push_str("...");
        s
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
        let has_icon = self.config.ui.items.contains(&UiItem::Icon);
        let text_size = self.config.fonts.text_font.size.max(8.0);
        let icon_font_size = self.config.fonts.icon_font.size.max(8.0);

        let mut text_h = 0.0f32;
        let mut lines = 0usize;
        for item in &self.config.ui.items {
            match item {
                UiItem::Icon => {}
                UiItem::Name => {
                    text_h += text_size * 1.2;
                    lines += 1;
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

    /// Compute layout dimensions and O(1) visible window slice for `windows`.
    pub fn compute_layout(&self, total_windows: usize, focus_index: usize) -> LayoutPlan {
        let spacing = self.config.sizes.group_spacing.max(0.0);
        let stroke = self.config.sizes.group_rect_stroke_width.max(0.0);
        let card_h = self.card_height();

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

            let width = (PANEL_PAD * 2.0
                + stroke * 2.0
                + count as f32 * card_w
                + count.saturating_sub(1) as f32 * spacing)
                .ceil() as u32;
            let height = (PANEL_PAD * 2.0
                + stroke * 2.0
                + card_h
                + if show_footer { FOOTER_HEIGHT } else { 0.0 })
            .min(self.config.sizes.window_size.height.max(100.0))
            .ceil() as u32;

            let mut cards = Vec::with_capacity(visible.len());
            for (slot, win_idx) in visible.clone().enumerate() {
                cards.push(CardRect {
                    window_index: win_idx,
                    x: PANEL_PAD + stroke + slot as f32 * (card_w + spacing),
                    y: PANEL_PAD + stroke,
                    w: card_w,
                    h: card_h,
                });
            }

            return LayoutPlan {
                width: width.max(100),
                height: height.max(60),
                visible_range: visible,
                cards,
                show_footer,
            };
        }

        // Vertical orientation (default).
        let min_panel_h = card_h + PANEL_PAD * 2.0 + stroke * 2.0;
        let mut max_h = self.config.sizes.window_size.height.max(min_panel_h);
        if let Some((_, out_h)) = self.output_bounds {
            max_h = max_h.min((out_h as f32 * 0.90).max(min_panel_h));
        }
        let mut card_w = self.config.sizes.window_size.width.clamp(180.0, 1160.0);
        if let Some((out_w, _)) = self.output_bounds {
            card_w = card_w.min((out_w as f32 * 0.90 - PANEL_PAD * 2.0 - stroke * 2.0).max(180.0));
        }

        // Compute how many cards fit cleanly inside configured max height.
        let avail_no_footer = (max_h - PANEL_PAD * 2.0 - stroke * 2.0).max(card_h);
        let fit_no_footer =
            (((avail_no_footer + spacing) / (card_h + spacing)).floor() as usize).max(1);

        let (visible, show_footer) = if total_windows <= fit_no_footer {
            (0..total_windows, false)
        } else {
            let avail_with_footer =
                (max_h - PANEL_PAD * 2.0 - stroke * 2.0 - FOOTER_HEIGHT).max(card_h);
            let max_vis =
                (((avail_with_footer + spacing) / (card_h + spacing)).floor() as usize).max(1);
            (visible_slice(total_windows, focus_index, max_vis), true)
        };

        let count = visible.len().max(1);
        let width = (card_w + PANEL_PAD * 2.0 + stroke * 2.0).ceil() as u32;
        let height = (PANEL_PAD * 2.0
            + stroke * 2.0
            + count as f32 * card_h
            + count.saturating_sub(1) as f32 * spacing
            + if show_footer { FOOTER_HEIGHT } else { 0.0 })
        .min(max_h)
        .ceil() as u32;

        let mut cards = Vec::with_capacity(visible.len());
        for (slot, win_idx) in visible.clone().enumerate() {
            cards.push(CardRect {
                window_index: win_idx,
                x: PANEL_PAD + stroke,
                y: PANEL_PAD + stroke + slot as f32 * (card_h + spacing),
                w: card_w,
                h: card_h,
            });
        }

        LayoutPlan {
            width: width.max(120),
            height: height.max(60),
            visible_range: visible,
            cards,
            show_footer,
        }
    }

    /// Render the visible slice of `windows` into our reusable `Pixmap` and return
    /// `(layout, rgba_pixmap)`. Only touches the O(1) visible cards.
    pub fn render(
        &mut self,
        windows: &[WindowEntry],
        focus_index: usize,
        hovered_index: Option<usize>,
    ) -> Option<(LayoutPlan, &Pixmap)> {
        let plan = self.compute_layout(windows.len(), focus_index);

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
        for card in &plan.cards {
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
                        let name = format_card_name(&win.name);
                        let color = if is_selected {
                            self.hover_color
                        } else {
                            self.text_color
                        };
                        let baseline = line_y + text_size;
                        self.fonts.draw_text(
                            &mut pixmap,
                            content_x,
                            baseline,
                            &name,
                            FontSlot::Text,
                            text_size,
                            color,
                            max_text_w,
                        );
                        line_y += text_size * 1.2 + TEXT_LINE_GAP;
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

    /// Release the backing pixmap buffer when idle to minimize resident memory.
    pub fn release_surface_memory(&mut self) {
        self.pixmap = None;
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
