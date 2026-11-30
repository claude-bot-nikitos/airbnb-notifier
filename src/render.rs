//! Pictures of a `/prices` scan for Telegram.
//!
//! The overview answers first (Value and Budget stays as cards), then shows
//! a price calendar by check-in day — for any length, or for one length —
//! and every length's best stay on a timeline of the month. The grid is
//! the full check-in × nights table. One colour scale (€/night, green =
//! low, amber = high) is used everywhere; numbers and badge shapes carry
//! the meaning, colour only helps.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use fontdue::{Font, FontSettings, Metrics};

use crate::airbnb;
use crate::prices::{Cell, Scan, eur, weekday};

static REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.otf");
static SEMI: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.otf");
static BOLD: &[u8] = include_bytes!("../assets/fonts/Inter-Bold.otf");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum F {
    Regular,
    Semi,
    Bold,
}

fn font(f: F) -> &'static Font {
    static FONTS: OnceLock<[Font; 3]> = OnceLock::new();
    let fonts = FONTS.get_or_init(|| {
        [REGULAR, SEMI, BOLD]
            .map(|b| Font::from_bytes(b, FontSettings::default()).expect("bundled font"))
    });
    &fonts[f as usize]
}

type Rgb = [u8; 3];

const BG: Rgb = [22, 24, 34];
const PANEL: Rgb = [34, 37, 51];
const PANEL_HI: Rgb = [46, 50, 68];
/// A free day no stay starts on.
const FREE: Rgb = [40, 44, 60];
/// A booked day.
const BOOKED: Rgb = [28, 30, 42];
const WEEKEND: Rgb = [27, 29, 41];
const TEXT: Rgb = [236, 238, 246];
const MUTED: Rgb = [146, 152, 176];
const FAINT: Rgb = [86, 91, 112];
const ACCENT: Rgb = [168, 176, 255];
const WARN: Rgb = [236, 190, 90];
const REFUSED: Rgb = [236, 150, 90];
const WHITE: Rgb = [255, 255, 255];
const DARK: Rgb = [20, 22, 30];
/// ★ Value: lowest €/night.
const STAR: Rgb = [250, 204, 21];
/// ● Budget: lowest total.
const COIN: Rgb = [94, 214, 196];

const LOW: Rgb = [34, 150, 94];
const MID: Rgb = [88, 96, 120];
const HIGH: Rgb = [196, 124, 46];

/// The price colour for `f` in 0..=1: green (low) → slate → amber (high).
pub fn heat(f: f64) -> Rgb {
    let f = f.clamp(0.0, 1.0);
    let lerp = |a: Rgb, b: Rgb, t: f64| -> Rgb {
        [0, 1, 2].map(|i| (a[i] as f64 + (b[i] as f64 - a[i] as f64) * t).round() as u8)
    };
    if f < 0.5 {
        lerp(LOW, MID, f * 2.0)
    } else {
        lerp(MID, HIGH, (f - 0.5) * 2.0)
    }
}

fn frac(v: f64, (lo, hi): (f64, f64)) -> f64 {
    if hi > lo { (v - lo) / (hi - lo) } else { 0.0 }
}

/// The €/night range of the scan (cheapest per check-in day).
fn scale(scan: &Scan) -> (f64, f64) {
    let vals: Vec<f64> = scan.by_arrival().values().map(|b| b.0).collect();
    let lo = vals.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if lo.is_finite() { (lo, hi) } else { (0.0, 0.0) }
}

struct Canvas {
    w: i32,
    h: i32,
    px: Vec<u8>,
    glyphs: HashMap<(F, char, u32), (Metrics, Vec<u8>)>,
}

impl Canvas {
    fn new(w: i32, h: i32) -> Canvas {
        let mut px = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..w * h {
            px.extend_from_slice(&BG);
        }
        Canvas {
            w,
            h,
            px,
            glyphs: HashMap::new(),
        }
    }

    fn blend(&mut self, x: i32, y: i32, c: Rgb, alpha: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || alpha <= 0.0 {
            return;
        }
        let i = ((y * self.w + x) * 3) as usize;
        for (p, &new) in self.px[i..i + 3].iter_mut().zip(&c) {
            let old = *p as f32;
            *p = (old + (new as f32 - old) * alpha.min(1.0)).round() as u8;
        }
    }

    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        for yy in y.max(0)..(y + h).min(self.h) {
            for xx in x.max(0)..(x + w).min(self.w) {
                let i = ((yy * self.w + xx) * 3) as usize;
                self.px[i..i + 3].copy_from_slice(&c);
            }
        }
    }

    /// A filled rectangle with anti-aliased round corners.
    fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, c: Rgb) {
        let r = r.min(w / 2).min(h / 2);
        if r <= 0 {
            return self.rect(x, y, w, h, c);
        }
        let rf = r as f32;
        for yy in y..y + h {
            for xx in x..x + w {
                let (fx, fy) = (xx as f32 + 0.5, yy as f32 + 0.5);
                let cx = fx.clamp(x as f32 + rf, (x + w) as f32 - rf);
                let cy = fy.clamp(y as f32 + rf, (y + h) as f32 - rf);
                let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                self.blend(xx, yy, c, (rf - d + 0.5).clamp(0.0, 1.0));
            }
        }
    }

    fn circle(&mut self, cx: i32, cy: i32, r: i32, c: Rgb) {
        for yy in cy - r - 1..=cy + r + 1 {
            for xx in cx - r - 1..=cx + r + 1 {
                let d = ((xx - cx) as f32).hypot((yy - cy) as f32);
                self.blend(xx, yy, c, (r as f32 - d + 0.5).clamp(0.0, 1.0));
            }
        }
    }

    /// A five-pointed star (supersampled polygon).
    fn star(&mut self, cx: i32, cy: i32, r: i32, c: Rgb) {
        let pts: Vec<(f32, f32)> = (0..10)
            .map(|i| {
                let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let rr = if i % 2 == 0 {
                    r as f32
                } else {
                    r as f32 * 0.45
                };
                (cx as f32 + rr * a.cos(), cy as f32 + rr * a.sin())
            })
            .collect();
        let inside = |px: f32, py: f32| {
            let mut odd = false;
            let mut j = pts.len() - 1;
            for i in 0..pts.len() {
                let ((xi, yi), (xj, yj)) = (pts[i], pts[j]);
                if (yi > py) != (yj > py) && px < (xj - xi) * (py - yi) / (yj - yi) + xi {
                    odd = !odd;
                }
                j = i;
            }
            odd
        };
        for yy in cy - r - 1..=cy + r + 1 {
            for xx in cx - r - 1..=cx + r + 1 {
                let mut n = 0;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let (px, py) = (
                            xx as f32 + (sx as f32 + 0.5) / 4.0,
                            yy as f32 + (sy as f32 + 0.5) / 4.0,
                        );
                        n += inside(px, py) as u32;
                    }
                }
                self.blend(xx, yy, c, n as f32 / 16.0);
            }
        }
    }

    /// Diagonal stripes: booked nights.
    fn hatch(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        for yy in y.max(0)..(y + h).min(self.h) {
            for xx in x.max(0)..(x + w).min(self.w) {
                if (xx + yy).rem_euclid(8) < 2 {
                    let i = ((yy * self.w + xx) * 3) as usize;
                    self.px[i..i + 3].copy_from_slice(&c);
                }
            }
        }
    }

    fn text_width(f: F, size: f32, s: &str) -> i32 {
        s.chars()
            .map(|ch| font(f).metrics(ch, size).advance_width)
            .sum::<f32>()
            .round() as i32
    }

    /// Draws `s` with its baseline at `y`; returns the x after it.
    fn text(&mut self, x: i32, y: i32, size: f32, f: F, c: Rgb, s: &str) -> i32 {
        let mut pen = x as f32;
        for ch in s.chars() {
            let key = (f, ch, (size * 10.0) as u32);
            let (m, bitmap) = self
                .glyphs
                .entry(key)
                .or_insert_with(|| font(f).rasterize(ch, size))
                .clone();
            let gx = pen.round() as i32 + m.xmin;
            let gy = y - m.height as i32 - m.ymin;
            for row in 0..m.height {
                for col in 0..m.width {
                    let a = bitmap[row * m.width + col] as f32 / 255.0;
                    self.blend(gx + col as i32, gy + row as i32, c, a);
                }
            }
            pen += m.advance_width;
        }
        pen.round() as i32
    }

    fn text_c(&mut self, cx: i32, y: i32, size: f32, f: F, c: Rgb, s: &str) {
        let w = Self::text_width(f, size, s);
        self.text(cx - w / 2, y, size, f, c, s);
    }

    fn text_r(&mut self, rx: i32, y: i32, size: f32, f: F, c: Rgb, s: &str) {
        let w = Self::text_width(f, size, s);
        self.text(rx - w, y, size, f, c, s);
    }

    /// Drops everything below `h`.
    fn crop(&mut self, h: i32) {
        let h = h.clamp(1, self.h);
        self.px.truncate((self.w * h * 3) as usize);
        self.h = h;
    }

    fn png(&self) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, self.w as u32, self.h as u32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer.write_image_data(&self.px).expect("png data");
        }
        out
    }
}

/// Splits `s` into lines no wider than `max` px.
fn wrap(s: &str, f: F, size: f32, max: i32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in s.split(' ') {
        let next = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if Canvas::text_width(f, size, &next) > max && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            line = word.to_string();
        } else {
            line = next;
        }
    }
    lines.push(line);
    lines
}

/// `s` shortened with "…" to fit `max` px.
fn ellipsize(s: &str, f: F, size: f32, max: i32) -> String {
    if Canvas::text_width(f, size, s) <= max {
        return s.to_string();
    }
    let mut chars: Vec<char> = s.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let t: String = chars.iter().collect::<String>().trim_end().to_string() + "…";
        if Canvas::text_width(f, size, &t) <= max {
            return t;
        }
    }
    "…".into()
}

const W: i32 = 1080;
const PAD: i32 = 40;

/// What the overview shows: every length or one, and a chosen check-in day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct View {
    pub nights: Option<u32>,
    pub day: Option<i64>,
}

#[derive(Clone, Copy, PartialEq)]
enum Badge {
    Value,
    Budget,
    Both,
}

impl Badge {
    fn label(self) -> &'static str {
        match self {
            Badge::Value => "VALUE",
            Badge::Budget => "BUDGET",
            Badge::Both => "BOTH",
        }
    }
    fn what(self) -> &'static str {
        match self {
            Badge::Value => "lowest €/night",
            Badge::Budget => "lowest total",
            Badge::Both => "lowest total and lowest €/night",
        }
    }
    fn color(self) -> Rgb {
        match self {
            Badge::Value | Badge::Both => STAR,
            Badge::Budget => COIN,
        }
    }
}

/// Draws the badge icon(s) centred at (cx, cy); returns the width used.
fn icon(c: &mut Canvas, badge: Badge, x: i32, cy: i32, r: i32) -> i32 {
    let coin = |c: &mut Canvas, x: i32| {
        c.circle(x + r, cy, r, COIN);
        let size = r as f32 * 1.5;
        c.text_c(x + r, cy + (size * 0.36) as i32, size, F::Bold, DARK, "€");
    };
    match badge {
        Badge::Value => {
            c.star(x + r, cy, r + 2, STAR);
            2 * r
        }
        Badge::Budget => {
            coin(c, x);
            2 * r
        }
        Badge::Both => {
            c.star(x + r, cy, r + 2, STAR);
            coin(c, x + 2 * r + 6);
            4 * r + 6
        }
    }
}

fn badge_for(scan: &Scan, d: i64, n: u32) -> Option<Badge> {
    let is_b = scan.budget().is_some_and(|b| (b.0, b.1) == (d, n));
    let is_v = scan.value().is_some_and(|v| (v.0, v.1) == (d, n));
    match (is_b, is_v) {
        (true, true) => Some(Badge::Both),
        (true, false) => Some(Badge::Budget),
        (false, true) => Some(Badge::Value),
        _ => None,
    }
}

fn star_if(exact: bool) -> &'static str {
    if exact { "" } else { "*" }
}

fn date_parts(d: i64) -> (i64, u32, u32) {
    airbnb::parse_date(&airbnb::date_string(d)).expect("valid date")
}

fn mon(m: u32) -> &'static str {
    &MONTH_NAMES[m as usize - 1][..3]
}

/// "8–13 Dec" or "28 Dec–3 Jan" for a stay of `n` nights.
pub fn stay_dates(d: i64, n: u32) -> String {
    let (_, m1, d1) = date_parts(d);
    let (_, m2, d2) = date_parts(d + n as i64);
    if m1 == m2 {
        format!("{d1}–{d2} {}", mon(m2))
    } else {
        format!("{d1} {}–{d2} {}", mon(m1), mon(m2))
    }
}

/// "Tue 8 → Sun 13 Dec".
pub fn stay_arrow(d: i64, n: u32) -> String {
    let (_, m1, d1) = date_parts(d);
    let (_, m2, d2) = date_parts(d + n as i64);
    let (w1, w2) = (weekday(d), weekday(d + n as i64));
    if m1 == m2 {
        format!("{w1} {d1} → {w2} {d2} {}", mon(m2))
    } else {
        format!("{w1} {d1} {} → {w2} {d2} {}", mon(m1), mon(m2))
    }
}

fn subtitle(scan: &Scan) -> String {
    format!(
        "{} · {}",
        airbnb::flex_label(&scan.job.flex),
        scan.job.guests.label()
    )
}

fn stats_line(scan: &Scan) -> String {
    let count = |f: fn(&Cell) -> bool| {
        scan.quotes
            .iter()
            .filter(|(d, n, _)| f(&scan.cell(*d, *n)))
            .count()
    };
    let refused = count(|c| matches!(c, Cell::Refused));
    let errors = count(|c| matches!(c, Cell::Error));
    let mut s = format!(
        "{} of {} possible stays priced",
        scan.quotes.len() - refused - errors,
        scan.candidates
    );
    if refused > 0 {
        s.push_str(&format!(" · {refused} refused by Airbnb"));
    }
    if errors > 0 {
        s.push_str(&format!(" · {errors} errors"));
    }
    if scan.unfiltered {
        s.push_str(" · calendar unavailable");
    }
    s
}

/// "30 Nov 2026, 19:52 UTC".
pub fn checked_at(ts: i64) -> String {
    let (y, m, d) = date_parts(ts.div_euclid(86_400));
    let secs = ts.rem_euclid(86_400);
    format!(
        "{d} {} {y}, {:02}:{:02} UTC",
        mon(m),
        secs / 3600,
        secs % 3600 / 60
    )
}

/// Title, months/guests, the listing's address and when it was checked.
/// Returns the y below.
fn header(c: &mut Canvas, scan: &Scan) -> i32 {
    let title = scan
        .name
        .clone()
        .unwrap_or_else(|| format!("Listing {}", scan.job.listing));
    let max = c.w - 2 * PAD;
    let lines = wrap(&title, F::Bold, 38.0, max);
    let mut y = PAD + 2;
    for (i, line) in lines.iter().take(2).enumerate() {
        let line = if i == 1 && lines.len() > 2 {
            ellipsize(&format!("{line} {}", lines[2]), F::Bold, 38.0, max)
        } else {
            line.clone()
        };
        y += 44;
        c.text(PAD, y, 38.0, F::Bold, TEXT, &line);
    }
    y += 38;
    c.text(
        PAD,
        y,
        23.0,
        F::Regular,
        MUTED,
        &ellipsize(&subtitle(scan), F::Regular, 23.0, max),
    );
    y += 32;
    let address = format!(
        "{}/rooms/{}",
        scan.job.host.trim_start_matches("www."),
        scan.job.listing
    );
    let e = c.text(PAD, y, 20.0, F::Semi, ACCENT, &address);
    c.text(
        e,
        y,
        20.0,
        F::Regular,
        FAINT,
        &ellipsize(
            &format!(" · checked {}", checked_at(scan.at)),
            F::Regular,
            20.0,
            max - (e - PAD),
        ),
    );
    y += 30;
    c.text(
        PAD,
        y,
        20.0,
        F::Regular,
        FAINT,
        &ellipsize(&stats_line(scan), F::Regular, 20.0, max),
    );
    if let Some(why) = &scan.stopped {
        y += 30;
        c.text(
            PAD,
            y,
            20.0,
            F::Regular,
            WARN,
            &ellipsize(&format!("⚠ {why}"), F::Regular, 20.0, max),
        );
    }
    y
}

/// The answer first: Value and Budget (or one card when one stay is both).
fn cards(c: &mut Canvas, scan: &Scan, y: i32) -> i32 {
    let (Some(b), Some(v)) = (scan.budget(), scan.value()) else {
        return y;
    };
    let h = 120;
    let card = |c: &mut Canvas, x: i32, w: i32, badge: Badge, s: (i64, u32, f64, bool)| {
        c.rrect(x, y, w, h, 18, PANEL);
        let iw = icon(c, badge, x + 22, y + 32, 11);
        let e = c.text(
            x + 22 + iw + 12,
            y + 39,
            19.0,
            F::Bold,
            badge.color(),
            badge.label(),
        );
        c.text(e + 10, y + 39, 19.0, F::Regular, MUTED, badge.what());
        c.text(x + 22, y + 78, 29.0, F::Bold, TEXT, &stay_arrow(s.0, s.1));
        let line = format!(
            "{} nights · {}{} · {}/night",
            s.1,
            eur(s.2),
            star_if(s.3),
            eur(s.2 / s.1 as f64)
        );
        c.text(x + 22, y + 106, 21.0, F::Regular, MUTED, &line);
    };
    if (b.0, b.1) == (v.0, v.1) {
        card(c, PAD, W - 2 * PAD, Badge::Both, b);
        return y + h;
    }
    let w = (W - 2 * PAD - 16) / 2;
    card(c, PAD, w, Badge::Value, v);
    card(c, PAD + w + 16, w, Badge::Budget, b);
    if v.1 <= b.1 {
        return y + h;
    }
    // What the better €/night costs on top of the cheapest stay.
    let extra = v.1 - b.1;
    let base = y + h + 34;
    let e = c.text(PAD, base, 21.0, F::Regular, MUTED, "Value vs Budget: ");
    let e = c.text(
        e,
        base,
        21.0,
        F::Bold,
        TEXT,
        &format!(
            "+{} for {extra} more night{}",
            eur(v.2 - b.2),
            if extra == 1 { "" } else { "s" }
        ),
    );
    c.text(
        e,
        base,
        21.0,
        F::Regular,
        MUTED,
        &format!(" ({} each)", eur((v.2 - b.2) / extra as f64)),
    );
    base
}

/// A priced check-in day in the calendar.
struct DayPrice {
    /// What the cell shows: €/night (any length) or the total (one length).
    shown: f64,
    per_night: f64,
    nights: u32,
    exact: bool,
}

fn day_prices(scan: &Scan, view: &View) -> BTreeMap<i64, DayPrice> {
    match view.nights {
        None => scan
            .by_arrival()
            .into_iter()
            .map(|(d, (per, n, exact))| {
                (
                    d,
                    DayPrice {
                        shown: per,
                        per_night: per,
                        nights: n,
                        exact,
                    },
                )
            })
            .collect(),
        Some(n) => scan
            .quotes
            .iter()
            .filter_map(|(d, qn, q)| match q {
                crate::prices::Quote::Total { eur, exact } if *qn == n => Some((
                    *d,
                    DayPrice {
                        shown: *eur,
                        per_night: eur / n as f64,
                        nights: n,
                        exact: *exact,
                    },
                )),
                _ => None,
            })
            .collect(),
    }
}

/// The stay drawn as a band: the chosen day's (cheapest per night, or of
/// the chosen length).
fn selected_stay(scan: &Scan, view: &View) -> Option<(i64, u32)> {
    let d = view.day?;
    day_prices(scan, view).get(&d).map(|p| (d, p.nights))
}

const CELL_H: i32 = 112;
const COMPACT_H: i32 = 46;
const GAP: i32 = 8;

/// The calendar of check-in days; returns the y below.
fn calendar(c: &mut Canvas, scan: &Scan, view: &View, mut y: i32) -> i32 {
    let title = match view.nights {
        None => "Cheapest €/night by check-in day".to_string(),
        Some(n) => format!("{n} nights · total by check-in day"),
    };
    let tag = match view.nights {
        None => "any length".to_string(),
        Some(_) => "colour = €/night".to_string(),
    };
    c.text(PAD, y, 26.0, F::Semi, ACCENT, &title);
    c.text_r(W - PAD, y, 19.0, F::Regular, FAINT, &tag);
    let prices = day_prices(scan, view);
    let scale = scale(scan);
    let best_of_length = match view.nights {
        Some(_) => prices
            .iter()
            .min_by(|a, b| a.1.shown.total_cmp(&b.1.shown).then(a.0.cmp(b.0)))
            .map(|(d, _)| *d),
        None => None,
    };
    let chosen = selected_stay(scan, view);
    let cell_w = (W - 2 * PAD - 6 * GAP) / 7;
    let multi = scan.job.flex.months.len() > 1;
    for &(yy, m) in &scan.job.flex.months {
        let (first, next) = airbnb::month_bounds(yy, m);
        if multi {
            y += 44;
            c.text(
                PAD,
                y,
                23.0,
                F::Semi,
                TEXT,
                &format!("{} {yy}", MONTH_NAMES[m as usize - 1]),
            );
        }
        y += 40;
        for (i, wd) in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
            .iter()
            .enumerate()
        {
            let x = PAD + i as i32 * (cell_w + GAP);
            c.text_c(
                x + cell_w / 2,
                y,
                18.0,
                F::Semi,
                if i >= 5 { ACCENT } else { MUTED },
                wd,
            );
        }
        y += 14;
        let monday = first - (first + 3).rem_euclid(7);
        for week in (monday..next).step_by(7) {
            let full = (week..week + 7).any(|d| prices.contains_key(&d));
            let row_h = if full { CELL_H } else { COMPACT_H };
            for (col, d) in (week..week + 7).enumerate() {
                if d < first || d >= next {
                    continue;
                }
                let x = PAD + col as i32 * (cell_w + GAP);
                let (_, _, dd) = date_parts(d);
                let num = dd.to_string();
                if view.day == Some(d) {
                    c.rrect(x - 5, y - 5, cell_w + 10, row_h + 10, 17, TEXT);
                }
                match prices.get(&d) {
                    Some(p) => {
                        c.rrect(x, y, cell_w, row_h, 14, heat(frac(p.per_night, scale)));
                        c.text(x + 12, y + 30, 21.0, F::Semi, WHITE, &num);
                        let badge = match view.nights {
                            None => {
                                let b = scan.budget().is_some_and(|b| b.0 == d);
                                let v = scan.value().is_some_and(|v| v.0 == d);
                                match (b, v) {
                                    (true, true) => Some(Badge::Both),
                                    (true, false) => Some(Badge::Budget),
                                    (false, true) => Some(Badge::Value),
                                    _ => None,
                                }
                            }
                            Some(_) => (best_of_length == Some(d)).then_some(Badge::Value),
                        };
                        if let Some(b) = badge {
                            let w = if b == Badge::Both { 4 * 9 + 6 } else { 18 };
                            icon(c, b, x + cell_w - 12 - w, y + 22, 9);
                        }
                        let (big, small) = match view.nights {
                            None => (
                                format!("{}{}", eur(p.shown), star_if(p.exact)),
                                format!("/night · {}n", p.nights),
                            ),
                            Some(_) => (
                                format!("{}{}", eur(p.shown), star_if(p.exact)),
                                format!("{}/night", eur(p.per_night)),
                            ),
                        };
                        let size = if Canvas::text_width(F::Bold, 31.0, &big) > cell_w - 12 {
                            25.0
                        } else {
                            31.0
                        };
                        c.text_c(x + cell_w / 2, y + 70, size, F::Bold, WHITE, &big);
                        c.text_c(x + cell_w / 2, y + 95, 17.0, F::Regular, TEXT, &small);
                    }
                    None => {
                        let booked = scan.nights.get(&d) == Some(&false);
                        let past = d < scan.today;
                        let (bg, fg) = if booked || past {
                            (BOOKED, FAINT)
                        } else {
                            (FREE, MUTED)
                        };
                        c.rrect(x, y, cell_w, row_h, 12, bg);
                        let ny = y + 30;
                        let end = c.text(x + 12, ny, 20.0, F::Regular, fg, &num);
                        if booked {
                            c.rect(x + 9, ny - 7, end - x - 6, 2, FAINT);
                        }
                    }
                }
                // The chosen stay: a band over its nights, "out" on check-out.
                if let Some((sd, sn)) = chosen {
                    let out = sd + sn as i64;
                    if (sd..out).contains(&d) {
                        let joins = col < 6 && d + 1 < out;
                        c.rect(
                            x,
                            y + row_h - 8,
                            cell_w + if joins { GAP } else { 0 },
                            8,
                            STAR,
                        );
                    } else if d == out {
                        c.text_r(x + cell_w - 12, y + 30, 17.0, F::Bold, STAR, "out");
                    }
                }
            }
            y += row_h + GAP;
        }
    }
    y
}

/// Free nights that no stay of the lengths uses, e.g. "1–3 Dec".
fn unused_free_nights(scan: &Scan) -> Vec<String> {
    let used: std::collections::HashSet<i64> = scan
        .planned
        .iter()
        .flat_map(|&(d, n)| d..d + n as i64)
        .collect();
    let free: Vec<i64> = scan
        .nights
        .iter()
        .filter(|(d, f)| **f && **d >= scan.today && !used.contains(d))
        .map(|(d, _)| *d)
        .collect();
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for d in free {
        match runs.last_mut() {
            Some(r) if r.1 + 1 == d => r.1 = d,
            _ => runs.push((d, d)),
        }
    }
    runs.into_iter()
        .map(|(a, b)| {
            let (_, ma, da) = date_parts(a);
            let (_, mb, db) = date_parts(b);
            if a == b {
                format!("{da} {}", mon(ma))
            } else if ma == mb {
                format!("{da}–{db} {}", mon(mb))
            } else {
                format!("{da} {}–{db} {}", mon(ma), mon(mb))
            }
        })
        .collect()
}

/// Best stay per length on the month's timeline, under a strip of nights
/// (colour = cheapest €/night of a stay including it; stripes = booked).
fn timeline(c: &mut Canvas, scan: &Scan, view: &View, mut y: i32) -> i32 {
    let best = scan.best_per_length();
    if best.is_empty() {
        return y;
    }
    c.text(PAD, y, 26.0, F::Semi, ACCENT, "Best stay per length");
    let e = c.text(PAD, y + 30, 18.0, F::Bold, ACCENT, "+€");
    c.text(
        e + 4,
        y + 30,
        18.0,
        F::Regular,
        FAINT,
        "= what one more night adds",
    );
    y += 30;
    c.text_r(
        W - PAD,
        y,
        19.0,
        F::Regular,
        FAINT,
        "bar = check-in → check-out",
    );
    y += 22;
    let days = scan.job.flex.days();
    let x0 = PAD + 62;
    let dw = (W - PAD - x0) as f32 / days.len().max(1) as f32;
    let xd = |d: i64| x0 + ((d - days[0]) as f32 * dw).round() as i32;
    let row_h = 42;
    let strip_h = 26;
    let total_h = strip_h + 34 + row_h * best.len() as i32;
    for &d in &days {
        if matches!(weekday(d), "Sat" | "Sun") {
            c.rect(xd(d), y, xd(d + 1) - xd(d), total_h, WEEKEND);
        }
    }
    let scale = scale(scan);
    let cover = scan.best_cover();
    c.text_r(x0 - 12, y + 19, 16.0, F::Regular, FAINT, "nights");
    for &d in &days {
        let (x, w) = (xd(d) + 1, xd(d + 1) - xd(d) - 2);
        if d < scan.today {
            continue;
        }
        match (scan.nights.get(&d), cover.get(&d)) {
            (Some(false), _) => c.hatch(x, y, w, strip_h, FAINT),
            (_, Some(&v)) => c.rrect(x, y, w, strip_h, 4, heat(frac(v, scale))),
            _ => c.rrect(x, y, w, strip_h, 4, FREE),
        }
    }
    for &d in &days {
        let (_, _, dd) = date_parts(d);
        if dd == 1 || dd % 5 == 0 {
            c.text_c(
                (xd(d) + xd(d + 1)) / 2,
                y + strip_h + 22,
                16.0,
                F::Regular,
                MUTED,
                &dd.to_string(),
            );
        }
    }
    y += strip_h + 34;
    let mut prev: Option<(u32, f64)> = None;
    for b in &best {
        let d = b.days[0];
        let per = b.total / b.nights as f64;
        if view.nights == Some(b.nights) {
            c.rrect(PAD - 10, y + 2, W - 2 * PAD + 20, row_h - 4, 10, PANEL_HI);
        }
        c.text_r(
            x0 - 12,
            y + 28,
            20.0,
            F::Semi,
            TEXT,
            &format!("{}n", b.nights),
        );
        let (bx0, bx1) = (xd(d) + 1, xd(d + b.nights as i64) - 1);
        c.rrect(
            bx0,
            y + 9,
            (bx1 - bx0).max(4),
            24,
            8,
            heat(frac(per, scale)),
        );
        let price = format!("{}{}", eur(b.total), star_if(b.exact));
        let step = match prev {
            Some((pn, pt)) if pn + 1 == b.nights => format!(" +{}", eur(b.total - pt)),
            Some((pn, pt)) => format!(" +{}/{}n", eur(b.total - pt), b.nights - pn),
            None => String::new(),
        };
        prev = Some((b.nights, b.total));
        let mut rest = format!(" · {} · {}/n", stay_dates(d, b.nights), eur(per));
        if b.days.len() > 1 {
            rest.push_str(&format!(" · +{} dates", b.days.len() - 1));
        }
        let badge = badge_for(scan, d, b.nights);
        let pill_w = badge.map_or(0, |bd| {
            let iw = if bd == Badge::Both { 4 * 8 + 6 } else { 16 };
            iw + 16 + Canvas::text_width(F::Bold, 15.0, bd.label()) + 14
        });
        let text_w = Canvas::text_width(F::Bold, 19.0, &price)
            + Canvas::text_width(F::Bold, 18.0, &step)
            + Canvas::text_width(F::Regular, 18.0, &rest)
            + if pill_w > 0 { pill_w + 10 } else { 0 };
        let tx = if bx1 + 12 + text_w <= W - PAD {
            bx1 + 12
        } else {
            bx0 - 12 - text_w
        };
        let e = c.text(tx, y + 28, 19.0, F::Bold, TEXT, &price);
        let e = c.text(e, y + 28, 18.0, F::Bold, ACCENT, &step);
        let e = c.text(e, y + 28, 18.0, F::Regular, MUTED, &rest);
        if let Some(bd) = badge {
            let px = e + 10;
            c.rrect(px, y + 8, pill_w, 26, 13, PANEL_HI);
            let iw = icon(c, bd, px + 9, y + 21, 8);
            c.text(
                px + 9 + iw + 7,
                y + 27,
                15.0,
                F::Bold,
                bd.color(),
                bd.label(),
            );
        }
        y += row_h;
    }
    y
}

/// The colour scale and the marks; returns the y below.
fn legend(c: &mut Canvas, scan: &Scan, y: i32) -> i32 {
    let (lo, hi) = scale(scan);
    let base = y + 22;
    let e = c.text(PAD, base, 18.0, F::Regular, MUTED, "€/night  ");
    let e = c.text(e, base, 18.0, F::Semi, TEXT, &format!("{} ", eur(lo)));
    let gw = 180;
    for i in 0..gw {
        c.rect(
            e + 4 + i,
            base - 13,
            1,
            14,
            heat(i as f64 / (gw - 1) as f64),
        );
    }
    let e = c.text(e + gw + 10, base, 18.0, F::Semi, TEXT, &eur(hi));
    let iw = icon(c, Badge::Value, e + 28, base - 6, 8);
    let e = c.text(e + 28 + iw + 8, base, 18.0, F::Regular, MUTED, "Value");
    let iw = icon(c, Badge::Budget, e + 22, base - 6, 8);
    let e = c.text(e + 22 + iw + 8, base, 18.0, F::Regular, MUTED, "Budget");
    // A booked-day sample.
    c.hatch(e + 24, base - 14, 22, 16, FAINT);
    c.text(e + 54, base, 18.0, F::Regular, MUTED, "booked");
    let mut notes =
        vec!["Struck-through days are booked; grey days are free but no stay starts there."];
    if scan
        .quotes
        .iter()
        .any(|(_, _, q)| matches!(q, crate::prices::Quote::Total { exact: false, .. }))
    {
        notes.push("* Airbnb's quote may leave out fees or taxes; check the final price.");
    }
    let mut yy = base + 6;
    for note in notes {
        for line in wrap(note, F::Regular, 17.0, W - 2 * PAD) {
            yy += 26;
            c.text(PAD, yy, 17.0, F::Regular, FAINT, &line);
        }
    }
    yy
}

/// The overview picture for `view`.
pub fn overview_png(scan: &Scan, view: &View) -> Vec<u8> {
    let months = scan.job.flex.months.len() as i32;
    let lengths = (scan.job.flex.max_nights - scan.job.flex.min_nights + 1) as i32;
    let mut c = Canvas::new(W, 900 + months * 760 + lengths * 42);
    let mut y = header(&mut c, scan);
    y = cards(&mut c, scan, y + 24);
    y = calendar(&mut c, scan, view, y + 56);
    let unused = unused_free_nights(scan);
    if !unused.is_empty() {
        let flex = &scan.job.flex;
        let lengths = if flex.min_nights == flex.max_nights {
            format!("{}-night", flex.min_nights)
        } else {
            format!("{}–{}-night", flex.min_nights, flex.max_nights)
        };
        let s = format!("Free, but no {lengths} stay fits: {}", unused.join(" · "));
        for line in wrap(&s, F::Regular, 19.0, W - 2 * PAD) {
            y += 26;
            c.text(PAD, y, 19.0, F::Regular, MUTED, &line);
        }
    }
    y = timeline(&mut c, scan, view, y + 56);
    let end = legend(&mut c, scan, y + 20);
    c.crop(end + PAD);
    c.png()
}

/// (width, height) of a PNG made here.
pub fn png_size(png: &[u8]) -> (u32, u32) {
    let be = |i: usize| {
        png.get(i..i + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            .unwrap_or(0)
    };
    (be(16), be(20))
}

/// Full month names, for titles.
pub const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Every check-in day × stay length, like the scanner script's matrix:
/// €/night on the price colour, × not bookable, n/a refused by Airbnb,
/// ! error, · not checked, — leaves the month. Days and lengths with
/// nothing bookable are left out; a line marks skipped days.
pub fn matrix_png(scan: &Scan) -> Vec<u8> {
    let scale = scale(scan);
    let flex = &scan.job.flex;
    let open = |c: Cell| !matches!(c, Cell::Booked | Cell::Outside);
    let all_days = flex.days();
    let mut lengths: Vec<u32> = (flex.min_nights..=flex.max_nights)
        .filter(|&n| all_days.iter().any(|&d| open(scan.cell(d, n))))
        .collect();
    let mut days: Vec<i64> = all_days
        .iter()
        .copied()
        .filter(|&d| lengths.iter().any(|&n| open(scan.cell(d, n))))
        .collect();
    let trimmed =
        days.len() < all_days.len() || lengths.len() < (flex.min_nights..=flex.max_nights).count();
    if days.is_empty() {
        days = all_days;
        lengths = (flex.min_nights..=flex.max_nights).collect();
    }
    let label_w = 150;
    let col_w = 74;
    let row_h = 40;
    let gap_h = 14;
    let what = "€/night by check-in day × nights";
    let content = label_w + col_w * lengths.len() as i32;
    let width = [
        content,
        Canvas::text_width(F::Regular, 23.0, &subtitle(scan)),
        Canvas::text_width(F::Regular, 20.0, &stats_line(scan)),
        620,
    ]
    .into_iter()
    .max()
    .expect("non-empty")
        + 2 * PAD;
    let mut c = Canvas::new(width, 420 + (row_h + gap_h) * days.len() as i32 + 160);
    let mut y = header(&mut c, scan);
    y += 54;
    c.text(PAD, y, 26.0, F::Semi, ACCENT, what);
    y += 44;
    c.text(PAD, y, 18.0, F::Semi, MUTED, "Check-in");
    for (i, n) in lengths.iter().enumerate() {
        let x = PAD + label_w + i as i32 * col_w;
        c.text_c(x + col_w / 2, y, 19.0, F::Semi, TEXT, &format!("{n}n"));
    }
    y += 12;
    let budget = scan.budget().map(|b| (b.0, b.1));
    let value = scan.value().map(|v| (v.0, v.1));
    let mut prev: Option<i64> = None;
    for &d in &days {
        if prev.is_some_and(|p| d > p + 1) {
            c.rect(PAD, y + gap_h / 2 - 1, content, 2, PANEL_HI);
            y += gap_h;
        }
        prev = Some(d);
        let wd = weekday(d);
        let (_, m, dd) = date_parts(d);
        let color = if d < scan.today {
            FAINT
        } else if wd == "Sat" || wd == "Sun" {
            ACCENT
        } else {
            TEXT
        };
        let e = c.text(
            PAD + 4,
            y + row_h - 12,
            19.0,
            F::Semi,
            color,
            &format!("{wd} {dd}"),
        );
        c.text(e + 6, y + row_h - 12, 19.0, F::Regular, MUTED, mon(m));
        for (i, &n) in lengths.iter().enumerate() {
            let x = PAD + label_w + i as i32 * col_w;
            let (text, fg, bg) = match scan.cell(d, n) {
                Cell::Price { per_night, exact } => (
                    format!("{:.0}{}", per_night, star_if(exact)),
                    WHITE,
                    Some(heat(frac(per_night, scale))),
                ),
                Cell::Booked => ("×".to_string(), FAINT, None),
                Cell::Refused => ("n/a".to_string(), REFUSED, None),
                Cell::Error => ("!".to_string(), WARN, None),
                Cell::Unchecked => ("·".to_string(), MUTED, None),
                Cell::Outside => ("—".to_string(), PANEL_HI, None),
            };
            if let Some(bg) = bg {
                c.rrect(x + 3, y + 3, col_w - 6, row_h - 6, 8, bg);
            }
            let f = if bg.is_some() { F::Semi } else { F::Regular };
            c.text_c(x + col_w / 2, y + row_h - 13, 18.0, f, fg, &text);
            let mark = match (budget == Some((d, n)), value == Some((d, n))) {
                (true, true) => Some(Badge::Both),
                (true, false) => Some(Badge::Budget),
                (false, true) => Some(Badge::Value),
                _ => None,
            };
            if let Some(b) = mark {
                let ix = if b == Badge::Both {
                    x + col_w - 30
                } else {
                    x + col_w - 16
                };
                icon(&mut c, b, ix, y + 9, 5);
            }
        }
        y += row_h;
    }
    y += 6;
    let mut note = String::from(
        "€/night · × not bookable per calendar · n/a refused by Airbnb's booking box · ! error · · not checked · — leaves the month",
    );
    if trimmed {
        note.push_str(" · days and lengths with nothing bookable are left out");
    }
    for line in wrap(&note, F::Regular, 17.0, width - 2 * PAD) {
        y += 26;
        c.text(PAD, y, 17.0, F::Regular, FAINT, &line);
    }
    let base = y + 34;
    let iw = icon(&mut c, Badge::Value, PAD, base - 6, 8);
    let e = c.text(PAD + iw + 8, base, 17.0, F::Regular, MUTED, "Value");
    let iw = icon(&mut c, Badge::Budget, e + 20, base - 6, 8);
    c.text(e + 20 + iw + 8, base, 17.0, F::Regular, MUTED, "Budget");
    c.crop(base + PAD);
    c.png()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_scale() {
        assert_eq!(heat(0.0), LOW);
        assert_eq!(heat(0.5), MID);
        assert_eq!(heat(1.0), HIGH);
        assert_eq!(heat(2.0), heat(1.0));
        assert_eq!(frac(5.0, (5.0, 5.0)), 0.0);
        assert_eq!(frac(7.5, (5.0, 10.0)), 0.5);
    }

    #[test]
    fn draws_text_and_shapes() {
        let mut c = Canvas::new(200, 60);
        c.rect(0, 0, 10, 10, WHITE);
        c.rect(190, 50, 50, 50, WHITE); // clipped
        c.rrect(20, 20, 30, 30, 0, ACCENT);
        c.rrect(20, 20, 30, 30, 8, ACCENT);
        c.circle(150, 30, 6, COIN);
        c.star(170, 30, 8, STAR);
        c.hatch(100, 0, 20, 20, FAINT);
        let end = c.text(60, 40, 24.0, F::Bold, WHITE, "€125*");
        assert!(end > 60 + 40);
        assert_eq!(Canvas::text_width(F::Bold, 24.0, "€125*"), end - 60);
        let lit = (0..60 * 200)
            .filter(|i| {
                let i = (*i * 3) as usize;
                c.px[i] > 200 && c.px[i + 1] > 200
            })
            .count();
        assert!(lit > 150, "{lit}");
        c.crop(40);
        let png = c.png();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(png_size(&png), (200, 40));
        assert_eq!(png_size(b"short"), (0, 0));
    }

    /// Every view and edge of the overview and grid renders.
    #[test]
    fn renders_every_view() {
        use crate::prices::Quote;
        use crate::prices::tests::sample_scan;
        let day = |s: &str| airbnb::day_number(s).unwrap();
        let scan = sample_scan();
        let views = [
            View::default(),
            View {
                nights: Some(5),
                day: None,
            },
            View {
                nights: None,
                day: Some(day("2026-12-01")),
            },
            View {
                nights: Some(7),
                day: Some(day("2026-12-01")),
            },
        ];
        for v in &views {
            let png = overview_png(&scan, v);
            assert_eq!(png_size(&png).0, W as u32);
        }
        // Long title, stopped, no calendar, Dec–Jan with a stay across the
        // new year, a past day, a single length that is Budget and Value.
        let mut odd = scan.clone();
        odd.name = Some("A very long listing title that needs more than two lines to be shown in full on the picture".into());
        odd.stopped = Some("stopped early: price: HTTP 429".into());
        odd.unfiltered = true;
        odd.today = day("2026-12-02");
        odd.job.flex = airbnb::Flex {
            months: vec![(2026, 12), (2027, 1)],
            min_nights: 5,
            max_nights: 5,
        };
        odd.quotes = vec![
            (
                day("2026-12-30"),
                5,
                Quote::Total {
                    eur: 12_345.0,
                    exact: true,
                },
            ),
            (
                day("2026-12-10"),
                5,
                Quote::Total {
                    eur: 13_000.0,
                    exact: false,
                },
            ),
        ];
        odd.planned = odd.quotes.iter().map(|(d, n, _)| (*d, *n)).collect();
        odd.nights.insert(day("2027-01-20"), true);
        for v in &views {
            overview_png(&odd, v);
        }
        matrix_png(&odd);
        assert_eq!(stay_dates(day("2026-12-30"), 5), "30 Dec–4 Jan");
        assert_eq!(stay_arrow(day("2026-12-30"), 5), "Wed 30 Dec → Mon 4 Jan");
        assert_eq!(checked_at(1_796_068_320), "30 Nov 2026, 19:52 UTC");
        // Nothing priced or bookable at all.
        let mut none = scan.clone();
        none.quotes.clear();
        none.planned.clear();
        overview_png(&none, &View::default());
        let grid = matrix_png(&none);
        assert!(png_size(&grid).1 > 300);
    }

    #[test]
    fn text_fitting() {
        assert_eq!(wrap("a b", F::Regular, 20.0, 1000), vec!["a b"]);
        assert_eq!(
            wrap("aaaa bbbb", F::Regular, 20.0, 50),
            vec!["aaaa", "bbbb"]
        );
        assert_eq!(ellipsize("short", F::Regular, 20.0, 1000), "short");
        let e = ellipsize("a rather long title", F::Regular, 20.0, 80);
        assert!(
            e.ends_with('…') && Canvas::text_width(F::Regular, 20.0, &e) <= 80,
            "{e}"
        );
        assert_eq!(ellipsize("abc", F::Regular, 20.0, 1), "…");
    }
}
