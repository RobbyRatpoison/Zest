//! AVIF stills, the only form Steam serves the pictures in its descriptions in. The container is read by `avif-parse`, the AV1 picture inside decoded by `rav1d` (dav1d in Rust), and
//! its planes turned into RGBA here. The decoder's interface is dav1d's C one: every unsafe call is in `planes`.
use image::RgbaImage;
use rav1d::include::dav1d::{data::Dav1dData, dav1d::{Dav1dContext, Dav1dSettings}, picture::Dav1dPicture};
use rav1d::src::lib::{dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture, dav1d_open, dav1d_picture_unref, dav1d_send_data};
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// Larger than any picture on a store page; a file claiming more is not decoded.
const MAX_PIXELS: u32 = 4096 * 4096;

/// One decoded picture: its samples as 8 bit, row by row. Without color, `u` and `v` are empty.
struct Planes { w: usize, h: usize, y: Vec<u8>, u: Vec<u8>, v: Vec<u8>, /// The color planes' size.
    cw: usize, ch: usize, matrix: u32, full: bool }

pub fn is_avif(b: &[u8]) -> bool { b.len() > 12 && &b[4..8] == b"ftyp" && (&b[8..12] == b"avif" || &b[8..12] == b"avis" || &b[8..12] == b"mif1") }

pub fn decode(bytes: &[u8]) -> Option<RgbaImage> {
    let file = avif_parse::AvifData::from_reader(&mut std::io::Cursor::new(bytes)).ok()?;
    let p = planes(&file.primary_item)?;
    let alpha = file.alpha_item.as_ref().and_then(|a| planes(a)).filter(|a| a.w == p.w && a.h == p.h);
    let mut out = RgbaImage::new(p.w as u32, p.h as u32);
    for (i, px) in out.pixels_mut().enumerate() {
        let (x, y) = (i % p.w, i / p.w);
        let c = if p.u.is_empty() { None } else { let k = (y * p.ch / p.h) * p.cw + x * p.cw / p.w; Some((p.u[k], p.v[k])) };
        let [r, g, b] = rgb(p.y[i], c, p.matrix, p.full);
        px.0 = [r, g, b, alpha.as_ref().map_or(255, |a| if a.full { a.y[i] } else { ((a.y[i] as f32 - 16.0) * 255.0 / 219.0).clamp(0.0, 255.0) as u8 })];
    }
    Some(out)
}

fn rgb(y: u8, c: Option<(u8, u8)>, matrix: u32, full: bool) -> [u8; 3] {
    let (ky, kc) = if full { (1.0, 1.0) } else { (255.0 / 219.0, 255.0 / 224.0) };
    let l = (y as f32 - if full { 0.0 } else { 16.0 }) * ky;
    let to = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    let Some((u, v)) = c else { return [to(l); 3] };
    if matrix == 0 { return [v, y, u]; }   // the planes are G, B and R themselves
    let (u, v) = ((u as f32 - 128.0) * kc, (v as f32 - 128.0) * kc);
    // what red and blue weigh in the brightness: BT.709, BT.2020, else BT.601
    let (kr, kb) = match matrix { 1 => (0.2126, 0.0722), 9 | 10 => (0.2627, 0.0593), _ => (0.299, 0.114) };
    let (r, b) = (l + 2.0 * (1.0 - kr) * v, l + 2.0 * (1.0 - kb) * u);
    [to(r), to((l - kr * r - kb * b) / (1.0 - kr - kb)), to(b)]
}

fn planes(av1: &[u8]) -> Option<Planes> {
    if av1.is_empty() { return None; }
    // SAFETY: dav1d's documented order of calls. Every out pointer is to a live local; `data` is filled by `dav1d_data_create` with room for `av1.len()` bytes before they are copied
    // there; the picture is read only after `dav1d_get_picture` succeeded and before it is released, and both it and the context are released on every path.
    unsafe {
        let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
        dav1d_default_settings(NonNull::new(settings.as_mut_ptr())?);
        let mut settings = settings.assume_init();
        settings.n_threads = 1; settings.max_frame_delay = 1; settings.frame_size_limit = MAX_PIXELS;
        let mut ctx: Option<Dav1dContext> = None;
        if dav1d_open(NonNull::new(&mut ctx), NonNull::new(&mut settings)).0 != 0 { return None; }
        let mut data = Dav1dData::default();
        let room = dav1d_data_create(NonNull::new(&mut data), av1.len());
        let mut out = None;
        if !room.is_null() {
            std::ptr::copy_nonoverlapping(av1.as_ptr(), room, av1.len());
            if dav1d_send_data(ctx, NonNull::new(&mut data)).0 == 0 {
                let mut pic: Dav1dPicture = std::mem::zeroed();
                if dav1d_get_picture(ctx, NonNull::new(&mut pic)).0 == 0 { out = copy(&pic); dav1d_picture_unref(NonNull::new(&mut pic)); }
            }
            dav1d_data_unref(NonNull::new(&mut data));
        }
        dav1d_close(NonNull::new(&mut ctx));
        out
    }
}

/// SAFETY: `pic` came from a successful `dav1d_get_picture` and is not released yet.
unsafe fn copy(pic: &Dav1dPicture) -> Option<Planes> {
    let (w, h, deep) = (usize::try_from(pic.p.w).ok()?, usize::try_from(pic.p.h).ok()?, pic.p.bpc > 8);
    if w == 0 || h == 0 { return None; }
    // 0: no color, 1: 4:2:0, 2: 4:2:2, 3: 4:4:4
    let (cw, ch) = match pic.p.layout { 1 => (w.div_ceil(2), h.div_ceil(2)), 2 => (w.div_ceil(2), h), 3 => (w, h), _ => (0, 0) };
    let plane = |i: usize, w: usize, h: usize| -> Option<Vec<u8>> {
        let (base, stride) = (pic.data[i]?.as_ptr() as *const u8, pic.stride[i.min(1)]);
        let mut v = Vec::with_capacity(w * h);
        for y in 0..h {
            let row = base.offset(y as isize * stride);
            if deep { let s = std::slice::from_raw_parts(row as *const u16, w); v.extend(s.iter().map(|p| (p >> (pic.p.bpc - 8)) as u8)); } else { v.extend_from_slice(std::slice::from_raw_parts(row, w)); }
        }
        Some(v)
    };
    let seq = pic.seq_hdr?.as_ref();
    Some(Planes { w, h, y: plane(0, w, h)?, u: if cw > 0 { plane(1, cw, ch)? } else { vec![] }, v: if cw > 0 { plane(2, cw, ch)? } else { vec![] }, cw, ch, matrix: seq.mtrx as u32, full: seq.color_range != 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn colors_come_back_from_their_planes() {
        assert_eq!(rgb(255, None, 6, true), [255; 3]); assert_eq!(rgb(16, Some((128, 128)), 1, false), [0; 3]); assert_eq!(rgb(235, Some((128, 128)), 1, false), [255; 3]);
        let [r, g, b] = rgb(76, Some((85, 255)), 6, true); assert!(r > 250 && g < 5 && b < 5, "BT.601 red: {r} {g} {b}");
        assert_eq!(rgb(10, Some((20, 30)), 0, true), [30, 10, 20]);
    }
    #[test] fn rubbish_is_refused() {
        assert!(!is_avif(b"\x89PNG")); assert!(decode(b"").is_none()); assert!(decode(b"\0\0\0\x1cftypavif\0\0\0\0").is_none()); assert!(planes(&[0x12, 0, 0xff, 0xff, 0xff]).is_none());
    }
    /// The decoder itself, on a small picture (left red, right blue) in the repository.
    #[test] fn a_real_file_decodes() {
        let b = include_bytes!("../tests/data/red_blue.avif");
        assert!(is_avif(b)); let im = decode(b).unwrap(); assert_eq!(im.dimensions(), (64, 32));
        let (l, r) = (im.get_pixel(8, 16).0, im.get_pixel(56, 16).0);
        assert!(l[0] > 220 && l[2] < 40, "{l:?}"); assert!(r[2] > 220 && r[0] < 40, "{r:?}"); assert_eq!(l[3], 255);
    }
}
