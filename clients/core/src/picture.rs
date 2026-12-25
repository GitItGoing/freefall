//! A screen picture as pixels, for a brain that takes them
//! (`session.created.pixels`): only what changed since the last one is sent,
//! as it is. A JPEG took longer to make here and to decode there than all the
//! rest between an action and the next request.

use crate::media::{self, MediaKind};

/// RGB, rows top first.
#[derive(Debug, Clone, PartialEq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// The brain takes no longer message (max_size in server/__init__.py).
const MAX_BYTES: usize = 8 << 20;
/// Fewer equal rows than this between two changes do not make two areas.
const GAP: usize = 16;

impl Pixels {
    /// Whether all of it fits in one message.
    pub fn fits(&self) -> bool {
        let sides = self.width.max(self.height) <= u32::from(u16::MAX);
        sides && self.rgb.len() + media::HEADER_BYTES + 64 <= MAX_BYTES
    }

    /// The media frame `seq`: what changed since `before` (its seq and
    /// pixels), or everything without one of the same size.
    pub fn message(&self, ts: f64, seq: u32, before: Option<&(u32, Pixels)>) -> Vec<u8> {
        let (w, h) = (self.width as usize, self.height as usize);
        let before = before.filter(|(_, p)| (p.width, p.height) == (self.width, self.height));
        let areas = match before {
            Some((_, p)) => changed_areas(&p.rgb, &self.rgb, w),
            None => vec![[0, 0, w, h]],
        };
        let short = |v: usize| (v as u16).to_be_bytes();
        let mut head = before.map_or(0, |(base, _)| *base).to_be_bytes().to_vec();
        head.extend([w, h].map(short).concat());
        let mut out = media::encode(MediaKind::ScreenPixels, ts, seq, &head);
        out.reserve_exact(areas.iter().map(|[_, _, w, h]| 8 + w * h * 3).sum());
        for area @ [x, y, width, height] in areas {
            out.extend(area.map(short).concat());
            for row in y..y + height {
                let at = (row * w + x) * 3;
                out.extend_from_slice(&self.rgb[at..at + width * 3]);
            }
        }
        out
    }
}

/// The areas `[x, y, w, h]` that hold every pixel in which two pictures of the
/// same size differ, top first: one for each band of rows.
fn changed_areas(before: &[u8], now: &[u8], width: usize) -> Vec<[usize; 4]> {
    let mut bands: Vec<[usize; 4]> = Vec::new(); // left, top, right, bottom
    let rows = before.chunks_exact(width * 3).zip(now.chunks_exact(width * 3));
    for (y, (a, b)) in rows.enumerate().filter(|(_, (a, b))| a != b) {
        if bands.last().is_none_or(|band| y >= band[3] + GAP) {
            bands.push([width, y, 0, y]);
        }
        let Some([left, _, right, bottom]) = bands.last_mut() else {
            continue;
        };
        *bottom = y + 1;
        // Only what lies outside the band so far can make it wider.
        let differs = |(p, q): (&u8, &u8)| p != q;
        if let Some(i) = a[..*left * 3].iter().zip(&b[..*left * 3]).position(differs) {
            *left = i / 3;
        }
        if let Some(i) = a[*right * 3..].iter().zip(&b[*right * 3..]).rposition(differs) {
            *right += i / 3 + 1;
        }
    }
    bands.iter().map(|[l, t, r, b]| [*l, *t, r - l, b - t]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the brain has after `message`, laid over what it had.
    fn lay_over(message: &[u8], before: Option<&Pixels>) -> (u32, Pixels, usize) {
        let (kind, _, _, data) = media::decode(message).unwrap();
        assert_eq!(kind, MediaKind::ScreenPixels);
        let short = |at: usize| usize::from(u16::from_be_bytes([data[at], data[at + 1]]));
        let base = u32::from_be_bytes(data[..4].try_into().unwrap());
        let (w, h) = (short(4), short(6));
        let mut rgb = before.map_or(vec![0; w * h * 3], |p| p.rgb.clone());
        let (mut at, mut areas) = (8, 0);
        while at < data.len() {
            let [x, y, width, height] = [0, 2, 4, 6].map(|i| short(at + i));
            at += 8;
            for row in y..y + height {
                let to = (row * w + x) * 3;
                rgb[to..to + width * 3].copy_from_slice(&data[at..at + width * 3]);
                at += width * 3;
            }
            areas += 1;
        }
        let (width, height) = (w as u32, h as u32);
        (base, Pixels { width, height, rgb }, areas)
    }

    fn picture(width: u32, height: u32, marks: &[[usize; 4]]) -> Pixels {
        let mut rgb: Vec<u8> = (0..width * height * 3).map(|i| (i % 251) as u8).collect();
        for [x, y, w, h] in marks {
            for row in *y..y + h {
                let at = (row * width as usize + x) * 3;
                rgb[at..at + w * 3].iter_mut().for_each(|v| *v = v.wrapping_add(1));
            }
        }
        Pixels { width, height, rgb }
    }

    #[test]
    fn the_first_picture_and_one_of_another_size_are_whole() {
        let p = picture(64, 40, &[]);
        let m = p.message(1.5, 7, None);
        assert_eq!(m.len(), media::HEADER_BYTES + 8 + 8 + 64 * 40 * 3);
        assert_eq!(lay_over(&m, None), (0, p.clone(), 1));
        // As many bytes, another shape.
        let turned = picture(40, 64, &[]);
        assert_eq!(
            lay_over(&turned.message(2.0, 8, Some(&(7, p))), None),
            (0, turned.clone(), 1)
        );
    }

    #[test]
    fn only_what_changed_is_sent_and_nothing_is_left_out() {
        let before = (3, picture(200, 150, &[]));
        for (marks, areas) in [
            (vec![], 0),
            (vec![[0, 0, 1, 1]], 1),
            (vec![[199, 149, 1, 1]], 1),
            (vec![[0, 0, 200, 150]], 1),
            // A text line and the status bar under it, far apart.
            (vec![[20, 10, 50, 12], [150, 140, 40, 8]], 2),
            // Fifteen equal rows between them, then sixteen.
            (vec![[20, 10, 5, 5], [100, 30, 5, 5]], 1),
            (vec![[20, 10, 5, 5], [100, 31, 5, 5]], 2),
            // Wider on both sides further down.
            (vec![[90, 50, 2, 2], [40, 52, 5, 2], [160, 54, 9, 2]], 1),
        ] {
            let now = picture(200, 150, &marks);
            let m = now.message(1.0, 4, Some(&before));
            assert_eq!(lay_over(&m, Some(&before.1)), (3, now, areas), "{marks:?}");
        }
        let one = picture(200, 150, &[[20, 10, 5, 5]]).message(1.0, 4, Some(&before));
        assert_eq!(one.len(), media::HEADER_BYTES + 8 + 8 + 5 * 5 * 3);
    }

    #[test]
    fn a_picture_too_large_for_one_message_does_not_fit() {
        let of = |width: u32, height: u32| Pixels {
            width,
            height,
            rgb: vec![0; width as usize * height as usize * 3],
        };
        assert!(of(1920, 1200).fits());
        assert!(!of(3840, 2160).fits());
        assert!(!of(70_000, 1).fits());
        assert!(of(1920, 1200).message(1.0, 1, None).len() <= MAX_BYTES);
    }
}
