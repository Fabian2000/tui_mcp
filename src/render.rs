//! Render a `vt100` screen to a PNG image, so colors and attributes can be
//! visually inspected. Text reading (`read_screen`) is cheaper and preferred.
//! screenshots are for when color / layout actually matters.

use std::sync::mpsc;
use std::time::Duration;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::{ImageBuffer, Rgba, RgbaImage};
use num_traits::ToPrimitive;

static REGULAR_BYTES: &[u8] = include_bytes!("../assets/DejaVuSansMono.ttf");
static BOLD_BYTES: &[u8] = include_bytes!("../assets/DejaVuSansMono-Bold.ttf");
static OBLIQUE_BYTES: &[u8] = include_bytes!("../assets/DejaVuSansMono-Oblique.ttf");
static BOLD_OBLIQUE_BYTES: &[u8] = include_bytes!("../assets/DejaVuSansMono-BoldOblique.ttf");

const CELL_W: u32 = 9;
const CELL_H: u32 = 18;
const CELL_W_F: f32 = 9.0;
const CELL_H_F: f32 = 18.0;
const FONT_PX: f32 = 16.0;

/// Pixel row of the underline within a cell: just below the letters'
/// descenders, with one free row left above the next line.
const UNDERLINE_ROW: u32 = 16;

/// How much of the text color dim text keeps, out of 256 (about two thirds);
/// the rest is the cell's background.
const DIM_ALPHA: u16 = 170;

/// The embedded fonts. All four share the same ascent, descent and advance, so
/// text of any style sits on the same baseline and cell grid.
struct Fonts {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
    oblique: FontRef<'static>,
    bold_oblique: FontRef<'static>,
}

impl Fonts {
    /// Parses all four fonts, failing if any of them is invalid. They are
    /// embedded, and every rendering test loads them, so an invalid one fails the
    /// tests. For fonts from outside the executable, an invalid styled font
    /// should fall back to the regular one instead.
    fn load() -> anyhow::Result<Self> {
        let parse = |bytes| {
            FontRef::try_from_slice(bytes)
                .map_err(|e| anyhow::anyhow!("embedded font failed to load: {e}"))
        };
        Ok(Self {
            regular: parse(REGULAR_BYTES)?,
            bold: parse(BOLD_BYTES)?,
            oblique: parse(OBLIQUE_BYTES)?,
            bold_oblique: parse(BOLD_OBLIQUE_BYTES)?,
        })
    }

    /// The font to draw `ch` with: the one matching the style, or the regular
    /// one when that has no glyph for `ch`. Bold italic tries bold in between,
    /// which covers hundreds of characters that bold oblique lacks; oblique has
    /// no visible character that both of them lack.
    fn pick(&self, ch: char, bold: bool, italic: bool) -> &FontRef<'static> {
        let styled: &[&FontRef<'static>] = match (bold, italic) {
            (true, true) => &[&self.bold_oblique, &self.bold],
            (true, false) => &[&self.bold],
            (false, true) => &[&self.oblique],
            (false, false) => &[],
        };
        // Glyph 0 is the font's "missing character" box.
        styled
            .iter()
            .find(|font| font.glyph_id(ch).0 != 0)
            .unwrap_or(&&self.regular)
    }
}

/// The classic xterm 256-color palette entry for an indexed color.
fn idx_to_rgb(idx: u8) -> (u8, u8, u8) {
    match idx {
        0 => (0, 0, 0),
        1 => (205, 0, 0),
        2 => (0, 205, 0),
        3 => (205, 205, 0),
        4 => (0, 0, 238),
        5 => (205, 0, 205),
        6 => (0, 205, 205),
        7 => (229, 229, 229),
        8 => (127, 127, 127),
        9 => (255, 0, 0),
        10 => (0, 255, 0),
        11 => (255, 255, 0),
        12 => (92, 92, 255),
        13 => (255, 0, 255),
        14 => (0, 255, 255),
        15 => (255, 255, 255),
        16..=231 => {
            let c = idx.saturating_sub(16);
            let r = c / 36;
            let g = (c % 36) / 6;
            let b = c % 6;
            let conv = |v: u8| {
                if v == 0 {
                    0
                } else {
                    v.saturating_mul(40).saturating_add(55)
                }
            };
            (conv(r), conv(g), conv(b))
        }
        _ => {
            let v = idx.saturating_sub(232).saturating_mul(10).saturating_add(8);
            (v, v, v)
        }
    }
}

fn resolve(color: vt100::Color, default: (u8, u8, u8)) -> (u8, u8, u8) {
    match color {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => idx_to_rgb(i),
        vt100::Color::Rgb(r, g, b) => (r, g, b),
    }
}

/// Screenshots waiting for the render thread before new ones are refused.
const RENDER_QUEUE: usize = 8;

/// Longest wait for the render thread to deliver a screenshot.
const RENDER_TIMEOUT: Duration = Duration::from_secs(30);

/// Copy of the visible cells of a screen, enough to render it.
pub struct ScreenSnapshot {
    rows: u16,
    cols: u16,
    cells: Vec<Option<vt100::Cell>>,
}

impl ScreenSnapshot {
    pub fn of(screen: &vt100::Screen) -> Self {
        let (rows, cols) = screen.size();
        let cells = (0..rows)
            .flat_map(|row| (0..cols).map(move |col| screen.cell(row, col).cloned()))
            .collect();
        Self { rows, cols, cells }
    }

    fn cell(&self, row: u16, col: u16) -> Option<&vt100::Cell> {
        let index = usize::from(row)
            .checked_mul(usize::from(self.cols))?
            .checked_add(usize::from(col))?;
        self.cells.get(index)?.as_ref()
    }
}

struct RenderJob {
    snapshot: ScreenSnapshot,
    base64: bool,
    reply: tokio::sync::oneshot::Sender<anyhow::Result<Vec<u8>>>,
}

/// Handle to a dedicated thread that renders screenshots off the async runtime.
#[derive(Clone)]
pub struct Renderer {
    jobs: mpsc::SyncSender<RenderJob>,
}

impl Renderer {
    /// Starts the render thread; it ends when the last handle is dropped.
    pub fn start() -> anyhow::Result<Self> {
        let (jobs, queue) = mpsc::sync_channel::<RenderJob>(RENDER_QUEUE);
        std::thread::Builder::new()
            .name("render".to_owned())
            .spawn(move || {
                for job in queue {
                    let mut out = screen_to_png(&job.snapshot);
                    if job.base64 {
                        out = out.map(|png| STANDARD.encode(png).into_bytes());
                    }
                    if job.reply.send(out).is_err() {
                        tracing::debug!("screenshot finished after its caller gave up");
                    }
                }
            })
            .context("failed to start the render thread")?;
        Ok(Self { jobs })
    }

    /// Renders `snapshot` to PNG bytes on the render thread.
    pub async fn png(&self, snapshot: ScreenSnapshot) -> anyhow::Result<Vec<u8>> {
        self.run(snapshot, false).await
    }

    /// Renders `snapshot` to a base64-encoded PNG on the render thread.
    pub async fn png_base64(&self, snapshot: ScreenSnapshot) -> anyhow::Result<String> {
        let bytes = self.run(snapshot, true).await?;
        String::from_utf8(bytes).context("base64 screenshot is not valid UTF-8")
    }

    async fn run(&self, snapshot: ScreenSnapshot, base64: bool) -> anyhow::Result<Vec<u8>> {
        let (reply, result) = tokio::sync::oneshot::channel();
        let job = RenderJob {
            snapshot,
            base64,
            reply,
        };
        self.jobs.try_send(job).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => anyhow::anyhow!("too many screenshots pending"),
            mpsc::TrySendError::Disconnected(_) => anyhow::anyhow!("render thread is gone"),
        })?;
        tokio::time::timeout(RENDER_TIMEOUT, result)
            .await
            .context("screenshot rendering timed out")?
            .context("render thread stopped before finishing the screenshot")?
    }
}

/// Render the visible screen to PNG bytes.
fn screen_to_png(screen: &ScreenSnapshot) -> anyhow::Result<Vec<u8>> {
    let fonts = Fonts::load()?;
    // Distance in pixels from a cell's top to the baseline the letters sit on,
    // the same for every style (see `Fonts`).
    let ascent = fonts.regular.as_scaled(PxScale::from(FONT_PX)).ascent();

    let (rows, cols) = (screen.rows, screen.cols);
    let width = u32::from(cols).saturating_mul(CELL_W);
    let height = u32::from(rows).saturating_mul(CELL_H);
    let mut img: RgbaImage = ImageBuffer::from_pixel(width, height, Rgba([0, 0, 0, 255]));

    let ink = (229, 229, 229);
    let paper = (0, 0, 0);

    for row in 0..rows {
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            let mut fg = resolve(cell.fgcolor(), ink);
            let mut bg = resolve(cell.bgcolor(), paper);
            // Dim applies before inverse, so inverse text gets a dimmed background
            // and keeps its text color, as in most terminals.
            if cell.dim() {
                fg = (
                    blend_channel(fg.0, bg.0, DIM_ALPHA),
                    blend_channel(fg.1, bg.1, DIM_ALPHA),
                    blend_channel(fg.2, bg.2, DIM_ALPHA),
                );
            }
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
            }

            let x0 = u32::from(col).saturating_mul(CELL_W);
            let y0 = u32::from(row).saturating_mul(CELL_H);

            // Background fill.
            if bg != paper {
                for y in y0..y0.saturating_add(CELL_H).min(height) {
                    for x in x0..x0.saturating_add(CELL_W).min(width) {
                        img.put_pixel(x, y, Rgba([bg.0, bg.1, bg.2, 255]));
                    }
                }
            }

            // Underline, under written spaces too. Erased cells are empty and
            // get none: `vt100` keeps the attribute on them, but terminals erase
            // with the colors only. A wide character draws the line for both its
            // cells, as `vt100` keeps no attributes on the second.
            if cell.underline() && cell.has_contents() {
                let y = y0.saturating_add(UNDERLINE_ROW);
                let cells = if cell.is_wide() { 2 } else { 1 };
                let x1 = x0.saturating_add(CELL_W.saturating_mul(cells));
                for x in x0..x1.min(width) {
                    img.put_pixel(x, y, Rgba([fg.0, fg.1, fg.2, 255]));
                }
            }

            // Glyph.
            let text = cell.contents();
            let Some(ch) = text.chars().next() else {
                continue;
            };
            if ch == ' ' || ch == '\0' {
                continue;
            }
            let params = GlyphParams {
                x0: f32::from(col) * CELL_W_F,
                y0: f32::from(row) * CELL_H_F,
                ascent,
                fg,
                width,
                height,
            };
            let font = fonts.pick(ch, cell.bold(), cell.italic());
            draw_glyph(&mut img, font, ch, &params);
        }
    }

    let mut out = Vec::new();
    {
        use image::ImageEncoder;
        let encoder = image::codecs::png::PngEncoder::new(&mut out);
        encoder.write_image(&img, width, height, image::ExtendedColorType::Rgba8)?;
    }
    Ok(out)
}

/// Placement and color for rasterizing a single glyph into the image.
/// `x0`/`y0` are the cell's top-left pixel position (already in `f32`).
struct GlyphParams {
    x0: f32,
    y0: f32,
    ascent: f32,
    fg: (u8, u8, u8),
    width: u32,
    height: u32,
}

/// Clamp an integer pixel coordinate into `0..max`, or `None` if out of range.
fn pixel_index(coord: i64, max: u32) -> Option<u32> {
    let i = u32::try_from(coord).ok()?;
    (i < max).then_some(i)
}

/// Round a float pixel value to the nearest whole pixel, or `None` if it is
/// NaN or outside the `i64` range.
fn round_f32(v: f32) -> Option<i64> {
    v.round().to_i64()
}

/// Alpha-blend one 8-bit color channel using integer math (`alpha` is 0..=256).
fn blend_channel(fg: u8, bg: u8, alpha: u16) -> u8 {
    let alpha = alpha.min(256);
    let mixed = u16::from(fg)
        .saturating_mul(alpha)
        .saturating_add(u16::from(bg).saturating_mul(256u16.saturating_sub(alpha)))
        / 256;
    u8::try_from(mixed.min(255)).unwrap_or(255)
}

fn draw_glyph(img: &mut RgbaImage, font: &FontRef, ch: char, p: &GlyphParams) {
    let scaled = font.as_scaled(PxScale::from(FONT_PX));
    let glyph = scaled.scaled_glyph(ch);
    let Some(outlined) = font.outline_glyph(glyph) else {
        return;
    };
    let bounds = outlined.px_bounds();
    // Round the glyph origin to whole pixels once, then offset by the integer
    // coverage coordinates, keeping all per-pixel work in integer space.
    let (Some(base_x), Some(base_y)) = (
        round_f32(p.x0 + bounds.min.x),
        round_f32(p.y0 + p.ascent + bounds.min.y),
    ) else {
        return;
    };
    outlined.draw(|gx, gy, coverage| {
        if coverage <= 0.01 {
            return;
        }
        let Some(px) = pixel_index(base_x.saturating_add(i64::from(gx)), p.width) else {
            return;
        };
        let Some(py) = pixel_index(base_y.saturating_add(i64::from(gy)), p.height) else {
            return;
        };
        // Coverage 0.0..=1.0 -> integer alpha 0..=256 for integer blending.
        let alpha = round_f32(coverage.clamp(0.0, 1.0) * 256.0)
            .and_then(|a| u16::try_from(a.clamp(0, 256)).ok())
            .unwrap_or(256);
        let bg = img.get_pixel(px, py).0;
        img.put_pixel(
            px,
            py,
            Rgba([
                blend_channel(p.fg.0, bg[0], alpha),
                blend_channel(p.fg.1, bg[1], alpha),
                blend_channel(p.fg.2, bg[2], alpha),
                255,
            ]),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_f32_rounds_and_rejects_unrepresentable_values() {
        assert_eq!(round_f32(2.4), Some(2));
        assert_eq!(round_f32(2.5), Some(3));
        assert_eq!(round_f32(-1.5), Some(-2));
        assert_eq!(round_f32(f32::NAN), None);
        assert_eq!(round_f32(f32::INFINITY), None);
        assert_eq!(round_f32(f32::MAX), None);
    }

    const INK: [u8; 4] = [229, 229, 229, 255];
    const PAPER: [u8; 4] = [0, 0, 0, 255];

    /// PNG screenshot of a `rows` x `cols` screen after `input`.
    fn screenshot(rows: u16, cols: u16, input: &str) -> Vec<u8> {
        let mut parser = vt100::Parser::new(rows, cols, 0);
        parser.process(input.as_bytes());
        screen_to_png(&ScreenSnapshot::of(parser.screen())).expect("renders")
    }

    fn decode(png: &[u8]) -> RgbaImage {
        image::load_from_memory(png)
            .expect("valid png")
            .into_rgba8()
    }

    /// Screenshot of a one-row, four-column screen after `input`.
    fn render(input: &str) -> RgbaImage {
        decode(&screenshot(1, 4, input))
    }

    fn cell(img: &RgbaImage, col: u32) -> RgbaImage {
        image::imageops::crop_imm(img, col * CELL_W, 0, CELL_W, CELL_H).to_image()
    }

    #[test]
    fn each_style_looks_different_and_does_not_leak() {
        let plain = render("ag");
        let mut seen = vec![cell(&plain, 0)];
        for sgr in ["1", "3", "1;3", "4", "2"] {
            let img = render(&format!("\x1b[{sgr}ma\x1b[0mg"));
            let styled = cell(&img, 0);
            assert!(!seen.contains(&styled), "SGR {sgr} looks like another");
            seen.push(styled);
            assert_eq!(cell(&img, 1), cell(&plain, 1), "SGR {sgr} leaks");
        }
    }

    #[test]
    fn styled_fonts_share_the_regular_metrics() {
        let fonts = Fonts::load().expect("fonts load");
        let metrics = |font: &FontRef| {
            let scaled = font.as_scaled(PxScale::from(FONT_PX));
            let advance = scaled.h_advance(font.glyph_id('M'));
            [scaled.ascent(), scaled.descent(), advance].map(f32::to_bits)
        };
        for font in [&fonts.bold, &fonts.oblique, &fonts.bold_oblique] {
            assert_eq!(metrics(font), metrics(&fonts.regular));
        }
    }

    #[test]
    fn underline_covers_spaces_and_wide_characters_but_not_erased_cells() {
        // A space, a wide character (two cells) and an erased cell.
        let img = render("\x1b[4m 界\x1b[K");
        for x in 0..3 * CELL_W {
            assert_eq!(img.get_pixel(x, UNDERLINE_ROW).0, INK, "gap at x={x}");
        }
        assert!(cell(&img, 3).pixels().all(|p| p.0 == PAPER));
        let space = cell(&img, 0);
        let lit = space.pixels().filter(|p| p.0 != PAPER).count();
        assert_eq!(lit, 9, "the line is one pixel high");
    }

    #[test]
    fn dim_fades_the_text_color_and_on_inverse_text_the_bar() {
        // The full block fills the cell's center with the text color; the space
        // after it shows the background there, and the underline below.
        let colors = |sgr: &str| {
            let img = render(&format!("\x1b[{sgr}m█ "));
            [(4, 8), (13, 8), (13, UNDERLINE_ROW)].map(|(x, y)| img.get_pixel(x, y).0)
        };
        assert_eq!(colors("4"), [INK, PAPER, INK]);
        let [dimmed, back, line] = colors("4;2");
        assert!(INK[0].abs_diff(dimmed[0]) > 40, "visibly dimmed");
        assert!(dimmed[0].abs_diff(PAPER[0]) > 100, "still readable");
        assert_eq!((back, line), (PAPER, dimmed));

        assert_eq!(colors("4;7"), [PAPER, INK, PAPER]);
        assert_eq!(colors("4;7;2"), [PAPER, dimmed, PAPER]);
    }

    #[test]
    fn styled_text_falls_back_to_a_font_that_has_the_character() {
        // U+1D670 (monospace capital A) is only in the regular font.
        let regular = render("\u{1D670}");
        for sgr in ["1", "3", "1;3"] {
            assert_eq!(render(&format!("\x1b[{sgr}m\u{1D670}")), regular);
        }
        // U+0639 (Arabic ain) is in the regular and bold fonts, in no oblique one.
        let regular = render("\u{0639}");
        let bold = render("\x1b[1m\u{0639}");
        assert_ne!(bold, regular);
        assert_eq!(render("\x1b[3m\u{0639}"), regular);
        assert_eq!(render("\x1b[1;3m\u{0639}"), bold);
    }

    /// Every style and the common combinations, 10 rows of at most 36 columns.
    const STYLES_SCENE: &str = "\
        Regular  The quick fox gjpqy 0123 {}\r\n\
        \x1b[1mBold     The quick fox gjpqy 0123 {}\x1b[0m\r\n\
        \x1b[3mItalic   The quick fox gjpqy 0123 {}\x1b[0m\r\n\
        \x1b[1;3mBoth     The quick fox gjpqy 0123 {}\x1b[0m\r\n\
        \x1b[4mUnder    gjpqy_  \x1b[1mbold \x1b[3mboth \x1b[22mitalic\x1b[0m\r\n\
        \x1b[2mDim      text \x1b[4munder\x1b[24m \x1b[3mitalic\x1b[0m\r\n\
        \x1b[7mInverse  \x1b[1mbold\x1b[22m \x1b[4munder\x1b[24m \x1b[2mdim \x1b[4mboth\x1b[0m\r\n\
        \x1b[31mRed \x1b[1mbold \x1b[22;2mdim \x1b[22;4munder\x1b[0m \x1b[33;44;3mOn blue \x1b[2mdim\x1b[0m\r\n\
        Fallback \u{1D670}\x1b[1m\u{1D670}\x1b[22;3m\u{1D670}\x1b[1m\u{1D670}\x1b[0m \
        \u{0639}\x1b[1m\u{0639}\x1b[22;3m\u{0639}\x1b[1m\u{0639}\x1b[0m no glyph 界\x1b[1;3m界\x1b[0m\r\n\
        \x1b[4mWide 界 and an erased line end\x1b[K";

    /// The whole 256-color palette, some RGB colors, box drawing, and colors
    /// combined with bold, dim, underline, inverse and erasing. 15 rows of at
    /// most 36 columns.
    fn colors_scene() -> String {
        let mut lines = Vec::new();
        // The 16 named colors as text, then as background: plain, bold, dim.
        for (normal, bright) in [(30, 90), (40, 100)] {
            for style in 0..3 {
                let codes = (normal..normal + 8).chain(bright..bright + 8);
                let cells: Vec<_> = codes
                    .map(|code| format!("\x1b[0;{style};{code}mgy"))
                    .collect();
                lines.push(cells.concat());
            }
        }
        // The 256-color cube, one cell per color, then the grays and some RGB.
        let mut swatches: Vec<_> = (16..256)
            .map(|i| format!("\x1b[0;48;5;{i}m "))
            .chain((0..12).map(|i| format!("\x1b[0;48;2;{};{};128m ", 255 - i * 20, i * 20)))
            .collect();
        while !swatches.is_empty() {
            let rest = swatches.split_off(swatches.len().min(36));
            lines.push(swatches.concat());
            swatches = rest;
        }
        lines.push("\x1b[0m┌─┬─┐│ ├─┼─┤ ╔═╗║ ╚═╝ ░▒▓█ ▀▄▌▐".to_owned());
        // Fails if erased cells are underlined or lose their background.
        lines.push(
            "\x1b[4;44mUnder   \x1b[0m \x1b[4;7mInverse   \x1b[0m \x1b[4;42merased\x1b[K"
                .to_owned(),
        );
        lines.join("\r\n")
    }

    fn styles_snapshot() -> ScreenSnapshot {
        let mut parser = vt100::Parser::new(10, 36, 0);
        parser.process(STYLES_SCENE.as_bytes());
        ScreenSnapshot::of(parser.screen())
    }

    #[tokio::test]
    async fn the_render_thread_matches_the_reference_image() {
        let renderer = Renderer::start().expect("render thread starts");
        let png = renderer.png(styles_snapshot()).await.expect("renders");
        assert_matches_reference("screenshot-styles", &png);
    }

    #[tokio::test]
    async fn a_gone_render_thread_is_an_error() {
        let (jobs, queue) = mpsc::sync_channel(1);
        drop(queue);
        let err = Renderer { jobs }
            .png(styles_snapshot())
            .await
            .expect_err("no thread to render");
        assert!(err.to_string().contains("render thread is gone"), "{err}");
    }

    #[tokio::test]
    async fn a_render_thread_that_drops_the_job_is_an_error() {
        let (jobs, queue) = mpsc::sync_channel::<RenderJob>(1);
        let dropper = std::thread::spawn(move || drop(queue.recv()));
        let err = Renderer { jobs }
            .png(styles_snapshot())
            .await
            .expect_err("job dropped");
        dropper.join().expect("dropper ends");
        assert!(
            err.to_string().contains("stopped before finishing"),
            "{err}"
        );
    }

    #[test]
    fn styles_match_the_reference_image() {
        assert_matches_reference("screenshot-styles", &screenshot(10, 36, STYLES_SCENE));
    }

    #[test]
    fn colors_match_the_reference_image() {
        assert_matches_reference("screenshot-colors", &screenshot(15, 36, &colors_scene()));
    }

    /// Compares a screenshot with `tests/data/<name>.png`.
    ///
    /// After an intended change in rendering, run the tests once with
    /// `TUI_MCP_UPDATE_REFERENCE=1` to rewrite the files, then look at the
    /// pictures. A rewriting run always fails, so it can't pass for a comparison.
    ///
    /// The comparison is exact: rasterizing uses only basic `f32` arithmetic,
    /// square roots and rounding to whole numbers, which IEEE 754 defines to the
    /// last bit, so all 64-bit platforms produce the same pixels.
    fn assert_matches_reference(name: &str, png: &[u8]) {
        let reference_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/data/{name}.png"));
        if std::env::var_os("TUI_MCP_UPDATE_REFERENCE").is_some() {
            std::fs::write(&reference_path, png).expect("reference image is writable");
            panic!(
                "rewrote {}; unset TUI_MCP_UPDATE_REFERENCE and run again to compare",
                reference_path.display()
            );
        }

        let reference = std::fs::read(&reference_path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", reference_path.display()));
        let (reference, actual) = (decode(&reference), decode(png));
        if actual == reference {
            return;
        }

        let actual_path = std::env::temp_dir().join(format!("tui_mcp-{name}-actual.png"));
        std::fs::write(&actual_path, png).expect("temporary directory is writable");
        let actual_path = actual_path.display();
        assert_eq!(
            actual.dimensions(),
            reference.dimensions(),
            "image size differs from the reference; actual image: {actual_path}"
        );
        let differences: Vec<u8> = actual
            .pixels()
            .zip(reference.pixels())
            .filter(|(a, r)| a != r)
            .filter_map(|(a, r)| a.0.into_iter().zip(r.0).map(|(a, r)| a.abs_diff(r)).max())
            .collect();
        panic!(
            "{} pixels differ from the reference, by up to {} of 255; actual image: {actual_path}",
            differences.len(),
            differences.iter().max().unwrap_or(&0),
        );
    }
}
