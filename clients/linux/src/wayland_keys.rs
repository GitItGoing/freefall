//! What the keyboard layout can type on Wayland. The RemoteDesktop portal takes
//! a keysym, looks for it in the active layout and says nothing when no key has
//! it, so a character would just be missing. Xwayland knows the layout (the
//! compositor gives it to every client), so before a line goes out each of its
//! characters gets a way to be typed, or the line is refused.

use crate::keysyms::{char_keysym, keysym_char};
use crate::legacy_keysyms::layout_keysym;

/// Accents that wait for the next key, each with the characters they make:
/// pairs of the character and the letter to press after it.
#[rustfmt::skip]
const DEAD: [(u32, &str); 13] = [
    (0xfe50, "` ÀAÈEÌIÒOÙUàaèeìiòoùuǸNǹnЀЕЍИѐеѝиẀWẁwỲYỳy"), // grave
    (0xfe51, "' ÁAÉEÍIÓOÚUÝYáaéeíióoúuýyĆCćcĹLĺlŃNńnŔRŕrŚSśsŹZźzǴGǵgǼÆǽæǾØǿøΆΑΈΕΉΗΊΙΌΟΎΥΏΩάαέεήηίιόούυώωϓϒЃГЌКѓгќкḰKḱkḾMḿmṔPṕpẂWẃw"), // acute
    (0xfe52, "^ ÂAÊEÎIÔOÛUâaêeîiôoûuĈCĉcĜGĝgĤHĥhĴJĵjŜSŝsŴWŵwŶYŷyẐZẑz"), // circumflex
    (0xfe53, "~ ÃAÑNÕOãañnõoĨIĩiŨUũuṼVṽvẼEẽeỸYỹy"), // tilde
    (0xfe54, "ĀAāaĒEēeĪIīiŌOōoŪUūuǢÆǣæȲYȳyӢИӣиӮУӯуḠGḡg"), // macron
    (0xfe55, "ĂAăaĔEĕeĞGğgĬIĭiŎOŏoŬUŭuЎУЙИйиўуӁЖӂжӐАӑаӖЕӗе"), // breve
    (0xfe56, "ĊCċcĖEėeĠGġgİIŻZżzȦAȧaȮOȯoḂBḃbḊDḋdḞFḟfḢHḣhṀMṁmṄNṅnṖPṗpṘRṙrṠSṡsṪTṫtẆWẇwẊXẋxẎYẏyẛſ"), // dot above
    (0xfe57, "\" ÄAËEÏIÖOÜUäaëeïiöoüuÿyŸYΪΙΫΥϊιϋυϔϒЁЕЇІёеїіӒАӓаӚӘӛәӜЖӝжӞЗӟзӤИӥиӦОӧоӪӨӫөӬЭӭэӰУӱуӴЧӵчӸЫӹыḦHḧhẄWẅwẌXẍxẗt"), // diaeresis
    (0xfe58, "ÅAåaŮUůuẘwẙy"), // ring above
    (0xfe59, "ŐOőoŰUűuӲУӳу"), // double acute
    (0xfe5a, "ČCčcĎDďdĚEěeĽLľlŇNňnŘRřrŠSšsŤTťtŽZžzǍAǎaǏIǐiǑOǒoǓUǔuǦGǧgǨKǩkǮƷǯʒǰjȞHȟh"), // caron
    (0xfe5b, "ÇCçcĢGģgĶKķkĻLļlŅNņnŖRŗrŞSşsŢTţtȨEȩeḐDḑdḨHḩh"), // cedilla
    (0xfe5c, "ĄAąaĘEęeĮIįiŲUųuǪOǫo"), // ogonek
];

pub const NOT_ON_LAYOUT: &str =
    "bad_command: nothing was typed, because the keyboard layout in use has no key for some of these characters";

/// One key to press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Keysym(u32),
    /// A key by its place (evdev code), whatever it types in this layout, with
    /// the Shift and AltGr keys to hold for it.
    Place(i32, [Option<i32>; 2]),
}

/// How one keysym goes to the portal: an accent key first for some.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub accent: Option<Key>,
    pub key: Key,
}

impl From<Key> for Stroke {
    fn from(key: Key) -> Stroke {
        Stroke { accent: None, key }
    }
}

const SHIFT: u32 = 0xffe1;
const ALTGR: u32 = 0xfe03;

/// One key: its place (evdev code), and for each layout what it types plain,
/// with Shift, with AltGr and with both.
#[derive(Debug, Clone, PartialEq)]
pub struct Cap {
    pub place: i32,
    pub layouts: Vec<Vec<u32>>,
}

impl Cap {
    /// The first of the four levels that types `sym` in a layout. A key with
    /// fewer layouts than the keyboard has the same ones again.
    fn level(&self, layout: usize, sym: u32) -> Option<usize> {
        let levels = self.layouts.get(layout % self.layouts.len().max(1))?;
        levels.iter().take(4).position(|s| *s != 0 && layout_keysym(*s) == sym)
    }
}

/// The keys of the desktop's layouts.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout(pub Vec<Cap>);

impl Layout {
    /// The key for `sym`; None when no key has it. The compositor takes the
    /// first key that has it, and GNOME's then leaves out Shift+AltGr, which
    /// types another character: for such a one the key is chosen here.
    fn key(&self, sym: u32) -> Option<Key> {
        let sym = layout_keysym(sym);
        let mut place = None;
        for layout in 0..self.0.iter().map(|k| k.layouts.len()).max()? {
            let mut found = self
                .0
                .iter()
                .filter_map(|k| Some((k.place, k.level(layout, sym)?)))
                .peekable();
            match found.peek() {
                None => continue,
                Some((_, 0..=2)) => return Some(Key::Keysym(sym)),
                Some(_) => place = place.or(found.min_by_key(|(_, level)| *level)),
            }
        }
        let (place, level) = place?;
        let modifier = |sym| self.0.iter().find(|k| k.level(0, sym) == Some(0)).map(|k| k.place);
        Some(match (modifier(SHIFT), modifier(ALTGR)) {
            (Some(shift), Some(altgr)) => Key::Place(
                place,
                [(level & 1 == 1).then_some(shift), (level >= 2).then_some(altgr)],
            ),
            _ => Key::Keysym(sym),
        })
    }

    /// How to type `sym`; None when no key does.
    pub fn stroke(&self, sym: u32) -> Option<Stroke> {
        let Some(c) = keysym_char(sym) else {
            return Some(Key::Keysym(sym).into());
        };
        if let Some(key) = self.key(sym) {
            return Some(key.into());
        }
        DEAD.iter().find_map(|(dead, pairs)| {
            let accent = self.key(*dead)?;
            let letters: Vec<char> = pairs.chars().collect();
            let letter = letters.chunks(2).find(|p| p[0] == c)?[1];
            Some(Stroke {
                accent: Some(accent),
                key: self.key(char_keysym(letter)?)?,
            })
        })
    }

    /// The key of a shortcut (Ctrl+C) by its place, so that it works while a
    /// layout without Latin letters is active, as it does for the user. None
    /// where the place would be another letter in another layout.
    pub fn shortcut(&self, sym: u32) -> Option<Key> {
        let latin = |s: &&u32| (0x21..=0x7e).contains(*s);
        self.0.iter().find_map(|k| {
            let mut plain = k
                .layouts
                .iter()
                .filter_map(|levels| levels.first())
                .filter(latin)
                .peekable();
            plain.peek()?;
            plain.all(|s| *s == sym).then_some(Key::Place(k.place, [None, None]))
        })
    }
}

/// The layout as Xwayland has it now. None: there is no Xwayland, or it does
/// not answer, so nothing is known.
#[cfg(target_os = "linux")]
pub fn read() -> Option<Layout> {
    use std::time::Duration;
    std::env::var_os("DISPLAY").filter(|d| !d.is_empty())?;
    let (tx, rx) = std::sync::mpsc::channel();
    // On its own thread: a server that hangs must not hang the run.
    std::thread::Builder::new()
        .name("freefall-layout".into())
        .spawn(move || tx.send(crate::x11::X11::connect().and_then(|x| x.wayland_layout())))
        .ok()?;
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(layout)) => layout,
        Ok(Err(why)) => {
            eprintln!("note: the keyboard layout could not be read: {why}");
            None
        }
        Err(_) => {
            eprintln!("note: the keyboard layout could not be read: Xwayland did not answer in 3 s");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keysyms::keysym;

    /// Keys from KEY_A (30) on: the levels of each, for each layout.
    fn layout(keys: &[&[&[u32]]]) -> Layout {
        let cap = |(i, layouts): (usize, &&[&[u32]])| Cap {
            place: 30 + i as i32,
            layouts: layouts.iter().map(|l| l.to_vec()).collect(),
        };
        Layout(keys.iter().enumerate().map(cap).collect())
    }
    fn of(l: &Layout, c: char) -> Option<Stroke> {
        l.stroke(char_keysym(c).unwrap())
    }

    #[test]
    fn a_character_is_typed_directly_with_an_accent_key_or_not_at_all() {
        let accent = |dead, letter| {
            Some(Stroke {
                accent: Some(Key::Keysym(dead)),
                key: Key::Keysym(letter),
            })
        };
        // Spanish: a, e with the euro on AltGr, the accent key, cedilla, space.
        let es = layout(&[
            &[&[0x61, 0x41, 0xe6, 0xc6]],
            &[&[0x65, 0x45, 0x20ac, 0]],
            &[&[0xfe51, 0xfe57, 0x7b, 0]],
            &[&[0xe7, 0xc7, 0x7d, 0]],
            &[&[0x20]],
        ]);
        for c in ['a', 'A', 'ç', '{', ' '] {
            assert_eq!(of(&es, c), Some(Key::Keysym(char_keysym(c).unwrap()).into()), "{c}");
        }
        let euro = Some(Key::Keysym(0x20ac).into());
        assert_eq!(of(&es, '€'), euro, "by the name the layout uses");
        assert_eq!(of(&es, 'á'), accent(0xfe51, 0x61));
        assert_eq!(of(&es, 'Ä'), accent(0xfe57, 0x41));
        for c in ['ê', 'í', 'ф', '\u{1f642}', '\u{2014}'] {
            assert_eq!(of(&es, c), None, "{c}: no accent key, or no letter for it");
        }
        // Keys without a character are not looked up.
        for key in ["return", "tab", "f5", "ctrl"] {
            let sym = keysym(key).unwrap();
            assert_eq!(es.stroke(sym), Some(Key::Keysym(sym).into()), "{key}");
        }
        // An international US layout: the plain quote is an accent key.
        let intl = layout(&[&[&[0xfe51, 0xfe57]], &[&[0x20]]]);
        assert_eq!(of(&intl, '\''), accent(0xfe51, 0x20));
        // No keys, a key without a layout, and a fifth level nobody can press.
        for none in [layout(&[]), layout(&[&[]]), layout(&[&[&[0, 0, 0, 0, 0x61]]])] {
            assert_eq!(of(&none, 'a'), None);
        }
    }

    #[test]
    fn a_character_the_compositor_would_get_wrong_goes_by_its_place() {
        // Spanish: the inverted question mark is Shift+AltGr on the first key
        // that has it, and Shift on the next.
        let keys: [&[&[u32]]; 6] = [
            &[&[0x27, 0x3f, 0x5c, 0xbf]],
            &[&[0xa1, 0xbf]],
            &[&[SHIFT]],
            &[&[ALTGR]],
            &[&[0x61, 0x41, 0, 0xfe5a]],
            &[&[0x63, 0x43]],
        ];
        let es = layout(&keys);
        assert_eq!(of(&es, '\u{bf}'), Some(Key::Place(31, [Some(32), None]).into()));
        assert_eq!(of(&es, '\\'), Some(Key::Keysym(0x5c).into()), "AltGr alone works");
        // An accent key on that level, and only there.
        let caron = Key::Place(34, [Some(32), Some(33)]);
        let want = Stroke {
            accent: Some(caron),
            key: Key::Keysym(0x63),
        };
        assert_eq!(of(&es, 'č'), Some(want));
        // Without the modifier keys the compositor has to try.
        assert_eq!(of(&layout(&keys[..2]), '\u{bf}'), Some(Key::Keysym(0xbf).into()));
    }

    #[test]
    fn a_shortcut_is_a_place_only_where_that_can_be_no_other_letter() {
        let (ef, be) = (0x6c6, 0x6c2);
        let at = |code| Some(Key::Place(code, [None, None]));
        let us_ru = layout(&[&[&[0x61, 0x41], &[ef, 0x6e6]], &[&[0x2c, 0x3c], &[be, 0x6e2]]]);
        assert_eq!(us_ru.shortcut(0x61), at(30), "KEY_A");
        assert_eq!(us_ru.shortcut(0x2c), at(31));
        assert_eq!(us_ru.shortcut(0x41), None, "only as it is without Shift");
        assert_eq!(us_ru.shortcut(ef), None);
        // As GNOME lists Russian before English: it adds English once more.
        let ru_us_us = layout(&[&[&[ef, 0x6e6], &[0x61, 0x41], &[0x61, 0x41]]]);
        assert_eq!(ru_us_us.shortcut(0x61), at(30));
        assert_eq!(of(&ru_us_us, 'ф'), Some(Key::Keysym(ef).into()));
        // us and fr: the key of a is q in the other one, and Ctrl+Q quits.
        let us_fr = layout(&[&[&[0x61], &[0x71]], &[&[0x71], &[0x61]]]);
        assert_eq!((us_fr.shortcut(0x61), us_fr.shortcut(0x71)), (None, None));
    }

    #[test]
    fn every_accent_pair_is_a_character_and_its_letter() {
        for (dead, pairs) in DEAD {
            let all: Vec<char> = pairs.chars().collect();
            assert!((0xfe50..=0xfe5c).contains(&dead) && all.len() % 2 == 0 && !all.is_empty());
            assert!(all.chunks(2).all(|p| p[0] != p[1]), "{dead:x}");
        }
    }
}
