//! Draws the tray icon design with GDI+: track ring, battery arc from 12 o'clock
//! clockwise with round caps, the device glyph (or a bolt while charging), and the mic dot cut out of everything with a
//! gap. Each rendition (16, 20, 24, 32 px) has its own geometry (the largest one that fits the size is used), scaled so
//! the ring's outer edge touches the icon's edges: Windows adds the tray padding itself.
use std::sync::Once;
use windows::Win32::{
    Graphics::{Gdi::*, GdiPlus::*},
    UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TrayDevice {
    #[default]
    Buds,
    Case,
    Max,
}

/// Everything the tray glyph depends on; a new icon is drawn only when this changes.
/// `size`: icon size in physical pixels (SM_CXSMICON at the taskbar's DPI). `level`: ring level 0-100; -1 = not
/// reported (track only).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct TrayGlyph {
    pub size: i32,
    pub light_taskbar: bool,
    pub connected: bool,
    pub device: TrayDevice,
    pub level: i32,
    pub charging: bool,
    pub mic: bool,
}

struct Geometry {
    c: f32, r: f32, w: f32, gap: f32, dot_x: f32, dot_y: f32, dot_r: f32,
    head_y: f32, head_r: f32, head_left_x: f32, head_right_x: f32, stem_w: f32, stem_left_x: f32, stem_right_x: f32, stem_bottom: f32,
    case_x: f32, case_y: f32, case_w: f32, case_h: f32, case_radius: f32, seam_y: f32, seam_h: f32,
    band_y: f32, band_r: f32, band_w: f32, cup_left_x: f32, cup_right_x: f32, cup_y: f32, cup_h: f32, cup_w: f32,
    bolt_x: f32, bolt_y: f32, bolt_w: f32, bolt_h: f32,
}

struct Palette {
    ink: u32,
    track: u32,
    faint: u32,
    green: u32,
    red: u32,
    orange: u32,
}

#[rustfmt::skip]
const RENDITIONS: [Geometry; 4] = [
    Geometry { c: 8., r: 6.75, w: 1.5, gap: 1., dot_x: 13.5, dot_y: 2.5, dot_r: 2.,
        head_y: 5.5, head_r: 1.6, head_left_x: 5.5, head_right_x: 10.5, stem_w: 1.2, stem_left_x: 5.9, stem_right_x: 8.9, stem_bottom: 11.6,
        case_x: 4., case_y: 4.5, case_w: 8., case_h: 7., case_radius: 2.25, seam_y: 6.5, seam_h: 1.,
        band_y: 8.5, band_r: 3.5, band_w: 1., cup_left_x: 3.75, cup_right_x: 9.75, cup_y: 7.75, cup_h: 4.5, cup_w: 2.5,
        bolt_x: 5.5, bolt_y: 3.75, bolt_w: 5., bolt_h: 8.5 },
    Geometry { c: 10., r: 8.5, w: 1.75, gap: 1., dot_x: 16.75, dot_y: 3.25, dot_r: 2.5,
        head_y: 7., head_r: 2., head_left_x: 7., head_right_x: 13., stem_w: 1.5, stem_left_x: 7.5, stem_right_x: 11., stem_bottom: 14.5,
        case_x: 5., case_y: 5.5, case_w: 10., case_h: 9., case_radius: 2.75, seam_y: 8., seam_h: 1.,
        band_y: 10.5, band_r: 4.4, band_w: 1.25, cup_left_x: 4.75, cup_right_x: 12.25, cup_y: 9.5, cup_h: 5.75, cup_w: 3.,
        bolt_x: 7., bolt_y: 4.75, bolt_w: 6., bolt_h: 10.5 },
    Geometry { c: 12., r: 10.25, w: 2., gap: 1.25, dot_x: 20., dot_y: 4., dot_r: 3.,
        head_y: 8.5, head_r: 2.5, head_left_x: 8.5, head_right_x: 15.5, stem_w: 1.75, stem_left_x: 9.25, stem_right_x: 13., stem_bottom: 17.5,
        case_x: 6., case_y: 6.5, case_w: 12., case_h: 11., case_radius: 3.25, seam_y: 9.5, seam_h: 1.25,
        band_y: 12.5, band_r: 5.3, band_w: 1.5, cup_left_x: 5.75, cup_right_x: 14.5, cup_y: 11.5, cup_h: 7., cup_w: 3.75,
        bolt_x: 8.5, bolt_y: 5.75, bolt_w: 7., bolt_h: 12.5 },
    Geometry { c: 16., r: 13.75, w: 2.5, gap: 1.5, dot_x: 26.75, dot_y: 5.25, dot_r: 4.,
        head_y: 11.5, head_r: 3.5, head_left_x: 11.5, head_right_x: 20.5, stem_w: 2.25, stem_left_x: 12.5, stem_right_x: 17.25, stem_bottom: 23.5,
        case_x: 8., case_y: 9., case_w: 16., case_h: 14., case_radius: 4.25, seam_y: 12.5, seam_h: 1.5,
        band_y: 16.5, band_r: 7.25, band_w: 1.75, cup_left_x: 7.5, cup_right_x: 19.5, cup_y: 15.25, cup_h: 9.5, cup_w: 5.,
        bolt_x: 11.5, bolt_y: 7.75, bolt_w: 9., bolt_h: 16.5 },
];

const fn argb(a: u32, r: u32, g: u32, b: u32) -> u32 {
    (a << 24) | (r << 16) | (g << 8) | b
}

const FOR_DARK_TASKBAR: Palette = Palette {
    ink: argb(0xFF, 0xFF, 0xFF, 0xFF),
    track: argb(61, 0xFF, 0xFF, 0xFF),
    faint: argb(128, 0xFF, 0xFF, 0xFF),
    green: argb(0xFF, 0x30, 0xD1, 0x58),
    red: argb(0xFF, 0xFF, 0x45, 0x3A),
    orange: argb(0xFF, 0xFF, 0x9F, 0x0A),
};

const FOR_LIGHT_TASKBAR: Palette = Palette {
    ink: argb(0xFF, 0x1B, 0x1B, 0x1B),
    track: argb(41, 0, 0, 0),
    faint: argb(107, 0, 0, 0),
    green: argb(0xFF, 0x24, 0x8A, 0x3D),
    red: argb(0xFF, 0xD7, 0x00, 0x15),
    orange: argb(0xFF, 0xC9, 0x34, 0x00),
};

// Bolt polygon in its box (fractions of width, height).
const BOLT: [(f32, f32); 7] = [(0.62, 0.), (0.04, 0.56), (0.46, 0.56), (0.36, 1.), (0.96, 0.42), (0.54, 0.42), (0.72, 0.)];

// GDI+ PixelFormat32bppARGB (straight alpha); the windows crate has no constant for it.
const PIXEL_FORMAT_32BPP_ARGB: i32 = 0x0026_200A;

// WinForms starts GDI+ on first use of System.Drawing; here the first render does.
fn start_gdiplus() {
    static START: Once = Once::new();
    START.call_once(|| unsafe {
        let mut token = 0usize;
        let input = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
        let _ = GdiplusStartup(&mut token, &input, std::ptr::null_mut());
    });
}

/// Draws the glyph; the caller owns the returned HICON (DestroyIcon).
pub fn render(glyph: TrayGlyph) -> HICON {
    start_gdiplus();
    let index = if glyph.size >= 32 { 3 } else if glyph.size >= 24 { 2 } else if glyph.size >= 20 { 1 } else { 0 };
    let g = &RENDITIONS[index];
    let size = glyph.size;
    let scale = size as f32 / 2. / (g.r + g.w / 2.);
    let k = if glyph.light_taskbar { &FOR_LIGHT_TASKBAR } else { &FOR_DARK_TASKBAR };
    let on = glyph.connected;
    let level = glyph.level.clamp(0, 100);
    let mic = on && glyph.mic;
    unsafe {
        let mut fit = std::ptr::null_mut();
        GdipCreateMatrix(&mut fit);
        GdipTranslateMatrix(fit, size as f32 / 2., size as f32 / 2., MatrixOrderPrepend);
        GdipScaleMatrix(fit, scale, scale, MatrixOrderPrepend);
        GdipTranslateMatrix(fit, -g.c, -g.c, MatrixOrderPrepend);

        let mut bitmap: *mut GpBitmap = std::ptr::null_mut();
        GdipCreateBitmapFromScan0(size, size, 0, PIXEL_FORMAT_32BPP_ARGB, None, &mut bitmap);
        let graphics = graphics_for(bitmap, fit);
        let (rx, ry, rd) = (g.c - g.r, g.c - g.r, 2. * g.r);
        let track = pen(k.track, g.w, false);
        GdipDrawEllipse(graphics, track, rx, ry, rd, rd);
        GdipDeletePen(track);
        if on && level > 0 {
            let arc_color = if glyph.charging { k.green } else if level < 10 { k.red } else { k.ink };
            let circumference = 2. * std::f32::consts::PI * g.r;
            let length = (circumference * level as f32 / 100.).max(g.w);
            let arc = pen(arc_color, g.w, true);
            if length >= circumference {
                GdipDrawEllipse(graphics, arc, rx, ry, rd, rd);
            } else {
                GdipDrawArc(graphics, arc, rx, ry, rd, rd, -90., 360. * length / circumference);
            }
            GdipDeletePen(arc);
        }
        let ink = if on { k.ink } else { k.faint };
        if on && glyph.charging {
            let brush = solid(k.green);
            let points: Vec<PointF> =
                BOLT.iter().map(|&(x, y)| PointF { X: g.bolt_x + x * g.bolt_w, Y: g.bolt_y + y * g.bolt_h }).collect();
            GdipFillPolygon(graphics, brush, points.as_ptr(), points.len() as i32, FillModeAlternate);
            GdipDeleteBrush(brush);
        } else {
            draw_device(graphics, g, glyph.device, ink);
        }
        GdipDeleteGraphics(graphics);
        if mic {
            let mut hole = std::ptr::null_mut();
            GdipCreatePath(FillModeAlternate, &mut hole);
            let r = g.dot_r + g.gap;
            GdipAddPathEllipse(hole, g.dot_x - r, g.dot_y - r, 2. * r, 2. * r);
            GdipTransformPath(hole, fit);
            erase(bitmap, size, hole);
            GdipDeletePath(hole);
            let graphics = graphics_for(bitmap, fit);
            let dot = solid(k.orange);
            GdipFillEllipse(graphics, dot, g.dot_x - g.dot_r, g.dot_y - g.dot_r, 2. * g.dot_r, 2. * g.dot_r);
            GdipDeleteBrush(dot);
            GdipDeleteGraphics(graphics);
        }
        GdipDeleteMatrix(fit);
        let icon = to_icon(bitmap, size);
        GdipDisposeImage(bitmap.cast());
        icon
    }
}

unsafe fn graphics_for(bitmap: *mut GpBitmap, transform: *mut Matrix) -> *mut GpGraphics {
    let mut graphics = std::ptr::null_mut();
    GdipGetImageGraphicsContext(bitmap.cast(), &mut graphics);
    GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(graphics, PixelOffsetModeHighQuality);
    if !transform.is_null() {
        GdipSetWorldTransform(graphics, transform);
    }
    graphics
}

unsafe fn pen(color: u32, width: f32, round: bool) -> *mut GpPen {
    let mut pen = std::ptr::null_mut();
    GdipCreatePen1(color, width, UnitWorld, &mut pen);
    if round {
        GdipSetPenStartCap(pen, LineCapRound);
        GdipSetPenEndCap(pen, LineCapRound);
    }
    pen
}

unsafe fn solid(color: u32) -> *mut GpBrush {
    let mut brush: *mut GpSolidFill = std::ptr::null_mut();
    GdipCreateSolidFill(color, &mut brush);
    brush.cast()
}

unsafe fn draw_device(graphics: *mut GpGraphics, g: &Geometry, device: TrayDevice, ink: u32) {
    let brush = solid(ink);
    match device {
        TrayDevice::Case => {
            // One rounded body with the lid seam cut out (even-odd).
            let mut path = std::ptr::null_mut();
            GdipCreatePath(FillModeAlternate, &mut path);
            add_rounded_rect(path, g.case_x, g.case_y, g.case_w, g.case_h, g.case_radius);
            GdipAddPathRectangle(path, g.case_x, g.seam_y, g.case_w, g.seam_h);
            GdipFillPath(graphics, brush, path);
            GdipDeletePath(path);
        }
        TrayDevice::Max => {
            let band = pen(ink, g.band_w, true);
            GdipDrawArc(graphics, band, g.c - g.band_r, g.band_y - g.band_r, 2. * g.band_r, 2. * g.band_r, 180., 180.);
            GdipDeletePen(band);
            let mut cups = std::ptr::null_mut();
            GdipCreatePath(FillModeWinding, &mut cups);
            add_rounded_rect(cups, g.cup_left_x, g.cup_y, g.cup_w, g.cup_h, g.cup_w * 0.42);
            add_rounded_rect(cups, g.cup_right_x, g.cup_y, g.cup_w, g.cup_h, g.cup_w * 0.42);
            GdipFillPath(graphics, brush, cups);
            GdipDeletePath(cups);
        }
        TrayDevice::Buds => {
            // Heads and stems in one clockwise path, so overlaps unite under the winding rule.
            let mut buds = std::ptr::null_mut();
            GdipCreatePath(FillModeWinding, &mut buds);
            add_circle(buds, g.head_left_x, g.head_y, g.head_r);
            add_rounded_rect(buds, g.stem_left_x, g.head_y, g.stem_w, g.stem_bottom - g.head_y, g.stem_w / 2.);
            add_circle(buds, g.head_right_x, g.head_y, g.head_r);
            add_rounded_rect(buds, g.stem_right_x, g.head_y, g.stem_w, g.stem_bottom - g.head_y, g.stem_w / 2.);
            GdipFillPath(graphics, brush, buds);
            GdipDeletePath(buds);
        }
    }
    GdipDeleteBrush(brush);
}

unsafe fn add_circle(path: *mut GpPath, cx: f32, cy: f32, r: f32) {
    GdipStartPathFigure(path);
    GdipAddPathArc(path, cx - r, cy - r, 2. * r, 2. * r, 0., 360.);
    GdipClosePathFigure(path);
}

// Clockwise, like add_circle.
unsafe fn add_rounded_rect(path: *mut GpPath, x: f32, y: f32, w: f32, h: f32, r: f32) {
    let r = r.min((w / 2.).min(h / 2.));
    let d = 2. * r;
    GdipStartPathFigure(path);
    GdipAddPathArc(path, x, y, d, d, 180., 90.);
    GdipAddPathArc(path, x + w - d, y, d, d, 270., 90.);
    GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0., 90.);
    GdipAddPathArc(path, x, y + h - d, d, d, 90., 90.);
    GdipClosePathFigure(path);
}

// Multiplies alpha by (1 - antialiased coverage of hole), like the design's SVG mask.
unsafe fn erase(bitmap: *mut GpBitmap, size: i32, hole: *mut GpPath) {
    let mut mask: *mut GpBitmap = std::ptr::null_mut();
    GdipCreateBitmapFromScan0(size, size, 0, PIXEL_FORMAT_32BPP_ARGB, None, &mut mask);
    let graphics = graphics_for(mask, std::ptr::null_mut());
    let white = solid(argb(0xFF, 0xFF, 0xFF, 0xFF));
    GdipFillPath(graphics, white, hole);
    GdipDeleteBrush(white);
    GdipDeleteGraphics(graphics);
    let area = Rect { X: 0, Y: 0, Width: size, Height: size };
    let mut target = BitmapData::default();
    let mut source = BitmapData::default();
    GdipBitmapLockBits(bitmap, &area, (ImageLockModeRead.0 | ImageLockModeWrite.0) as u32, PIXEL_FORMAT_32BPP_ARGB, &mut target);
    GdipBitmapLockBits(mask, &area, ImageLockModeRead.0 as u32, PIXEL_FORMAT_32BPP_ARGB, &mut source);
    for y in 0..size as isize {
        let t = (target.Scan0 as *mut u8).offset(y * target.Stride as isize);
        let s = (source.Scan0 as *const u8).offset(y * source.Stride as isize);
        for x in 0..size as isize {
            let alpha = t.offset(x * 4 + 3);
            *alpha = (*alpha as u32 * (255 - *s.offset(x * 4 + 3) as u32) / 255) as u8;
        }
    }
    GdipBitmapUnlockBits(mask, &mut source);
    GdipBitmapUnlockBits(bitmap, &mut target);
    GdipDisposeImage(mask.cast());
}

// 32-bit icon with straight alpha (the AND mask is ignored for 32-bit colour bitmaps).
unsafe fn to_icon(bitmap: *mut GpBitmap, size: i32) -> HICON {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // GdiPlus exports a Status constant named `Ok`, hence the full path.
    let std::result::Result::Ok(color) = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
        return HICON::default();
    };
    let mask = CreateBitmap(size, size, 1, 1, None);
    let mut data = BitmapData::default();
    let area = Rect { X: 0, Y: 0, Width: size, Height: size };
    GdipBitmapLockBits(bitmap, &area, ImageLockModeRead.0 as u32, PIXEL_FORMAT_32BPP_ARGB, &mut data);
    let row = size as usize * 4;
    for y in 0..size as usize {
        std::ptr::copy_nonoverlapping(
            (data.Scan0 as *const u8).add(y * data.Stride as usize),
            (bits as *mut u8).add(y * row),
            row,
        );
    }
    GdipBitmapUnlockBits(bitmap, &mut data);
    let icon = CreateIconIndirect(&ICONINFO { fIcon: true.into(), hbmMask: mask, hbmColor: color, ..Default::default() })
        .unwrap_or_default();
    let _ = DeleteObject(color.into());
    let _ = DeleteObject(mask.into());
    icon
}
