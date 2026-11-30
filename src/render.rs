//! Pictures of a `/prices` scan for Telegram, in the style of the scanner
//! script's terminal tables: an overview (price calendar by check-in day and
//! a chart of every night) and the full check-in × nights grid.

use std::collections::HashMap;
use std::sync::OnceLock;

use fontdue::{Font, FontSettings, Metrics};

use crate::airbnb;
use crate::prices::{Cell, Scan, weekday};

static REGULAR: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono.ttf");
static BOLD: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono-Bold.ttf");

struct Fonts {
    regular: Font,
    bold: Font,
}

fn fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();
    FONTS.get_or_init(|| Fonts {
        regular: Font::from_bytes(REGULAR, FontSettings::default()).expect("bundled font"),
        bold: Font::from_bytes(BOLD, FontSettings::default()).expect("bundled font"),
    })
}

type Rgb = [u8; 3];

const BG: Rgb = [24, 24, 37];
const FG: Rgb = [222, 224, 236];
const DIM: Rgb = [118, 120, 148];
const FAINT: Rgb = [70, 72, 96];
const LINE: Rgb = [66, 68, 104];
const ACCENT: Rgb = [170, 170, 240];
const FREE: Rgb = [46, 50, 68];
const BOOKED: Rgb = [34, 34, 48];
const WEEKEND: Rgb = [30, 30, 46];
const WARN: Rgb = [230, 190, 90];
const REFUSED: Rgb = [235, 140, 80];
const WHITE: Rgb = [250, 250, 250];
/// Marks the stay with the lowest total.
const BUDGET: Rgb = [240, 196, 80];
/// Marks the stay with the lowest €/night.
const VALUE: Rgb = [110, 225, 180];
const CARD: Rgb = [36, 37, 56];

/// The scanner script's scale: green (cheap) to red (dear).
pub fn heat(frac: f64) -> Rgb {
    let f = frac.clamp(0.0, 1.0);
    [(30.0 + 150.0 * f) as u8, (120.0 - 65.0 * f) as u8, 45]
}

/// Where `v` sits between the scan's cheapest and dearest €/night.
fn frac(v: f64, (lo, hi): (f64, f64)) -> f64 {
    if hi > lo { (v - lo) / (hi - lo) } else { 0.0 }
}

/// Cheapest and dearest per-night average of all priced stays.
pub fn scale(scan: &Scan) -> Option<(f64, f64)> {
    let avgs: Vec<f64> = scan
        .quotes
        .iter()
        .filter_map(|(_, n, q)| match q {
            crate::prices::Quote::Total { eur, .. } => Some(eur / *n as f64),
            _ => None,
        })
        .collect();
    let lo = avgs.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = avgs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    lo.is_finite().then_some((lo, hi))
}

struct Canvas {
    w: i32,
    h: i32,
    px: Vec<u8>,
    glyphs: HashMap<(bool, char, u32), (Metrics, Vec<u8>)>,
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

    fn advance(size: f32) -> f32 {
        fonts().regular.metrics('0', size).advance_width
    }

    fn text_width(size: f32, s: &str) -> i32 {
        (Self::advance(size) * s.chars().count() as f32).round() as i32
    }

    /// Draws `s` with its baseline at `y`; returns the x after it.
    fn text(&mut self, x: i32, y: i32, size: f32, bold: bool, c: Rgb, s: &str) -> i32 {
        let adv = Self::advance(size);
        let mut pen = x as f32;
        for ch in s.chars() {
            let key = (bold, ch, (size * 10.0) as u32);
            let (m, bitmap) = self
                .glyphs
                .entry(key)
                .or_insert_with(|| {
                    let font = if bold {
                        &fonts().bold
                    } else {
                        &fonts().regular
                    };
                    font.rasterize(ch, size)
                })
                .clone();
            let gx = pen.round() as i32 + m.xmin;
            let gy = y - m.height as i32 - m.ymin;
            for row in 0..m.height {
                for col in 0..m.width {
                    let a = bitmap[row * m.width + col] as f32 / 255.0;
                    self.blend(gx + col as i32, gy + row as i32, c, a);
                }
            }
            pen += adv;
        }
        pen.round() as i32
    }

    fn text_centered(&mut self, cx: i32, y: i32, size: f32, bold: bool, c: Rgb, s: &str) {
        let w = Self::text_width(size, s);
        self.text(cx - w / 2, y, size, bold, c, s);
    }

    fn text_right(&mut self, rx: i32, y: i32, size: f32, bold: bool, c: Rgb, s: &str) {
        let w = Self::text_width(size, s);
        self.text(rx - w, y, size, bold, c, s);
    }

    /// Drops everything below `h` (layouts reserve a little too much).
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

/// Cuts `s` to `max` characters with an ellipsis.
fn fit(s: &str, max: usize) -> String {
    crate::util::truncate(s, max.max(1))
}

const W: i32 = 1080;
const PAD: i32 = 36;

fn header(c: &mut Canvas, scan: &Scan, y: &mut i32, what: &str) {
    let title = scan
        .name
        .clone()
        .unwrap_or_else(|| format!("Listing {}", scan.job.listing));
    let max_chars = ((c.w - 2 * PAD) as f32 / Canvas::advance(34.0)) as usize;
    *y += 56;
    c.text(PAD, *y, 34.0, true, FG, &fit(&title, max_chars));
    *y += 34;
    c.text(PAD, *y, 22.0, false, DIM, &subtitle(scan));
    *y += 30;
    c.text(PAD, *y, 22.0, false, DIM, &stats_line(scan));
    if let Some(why) = &scan.stopped {
        *y += 30;
        let max = ((c.w - 2 * PAD) as f32 / Canvas::advance(20.0)) as usize;
        c.text(PAD, *y, 20.0, false, WARN, &fit(why, max));
    }
    *y += 46;
    c.text(PAD, *y, 26.0, true, ACCENT, what);
}

fn subtitle(scan: &Scan) -> String {
    format!(
        "{} · {} · EUR",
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
        "{} of {} stays priced",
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
        s.push_str(" · no calendar");
    }
    s
}

/// The overview: a price calendar by check-in day (cheapest €/night of a
/// stay starting that day, its length) and a chart of each night (cheapest
/// €/night of a priced stay that includes it; × for booked nights).
pub fn overview_png(scan: &Scan) -> Vec<u8> {
    let scale = scale(scan).unwrap_or((0.0, 0.0));
    let arrivals = scan.by_arrival();
    let cover = scan.best_cover();
    let budget = scan.budget();
    let value = scan.value();
    let best = scan.best_per_length();
    let multi = scan.job.flex.months.len() > 1;

    // Layout: header, per month a weekday row + week rows, chart, legend.
    let gap = 6;
    let cell_w = (W - 2 * PAD - 6 * gap) / 7;
    let cell_h = 92;
    let mut month_rows = Vec::new();
    for &(y, m) in &scan.job.flex.months {
        let (first, next) = airbnb::month_bounds(y, m);
        let offset = (first + 3).rem_euclid(7);
        let weeks = (offset + (next - first) + 6) / 7;
        month_rows.push((y, m, first, next, offset, weeks));
    }
    let calendar_h: i32 = month_rows
        .iter()
        .map(|r| (if multi { 40 } else { 0 }) + 34 + r.5 as i32 * (cell_h + gap))
        .sum();
    let chart_h = 230;
    let stopped_h = if scan.stopped.is_some() { 30 } else { 0 };
    let ladder_h = 70 + 34 * best.len() as i32;
    let height = 240 + stopped_h + 120 + calendar_h + 70 + chart_h + ladder_h + 200;
    let mut c = Canvas::new(W, height);
    let mut y = 0;
    header(&mut c, scan, &mut y, "");
    y -= 20;
    y = cards(&mut c, scan, y);
    y += 46;
    c.text(
        PAD,
        y,
        26.0,
        true,
        ACCENT,
        "Cheapest €/night by check-in day",
    );
    y += 18;

    for &(yy, m, first, next, offset, weeks) in &month_rows {
        if multi {
            y += 32;
            c.text(
                PAD,
                y,
                24.0,
                true,
                FG,
                &format!("{} {yy}", MONTH_NAMES[m as usize - 1]),
            );
            y += 8;
        }
        y += 24;
        for (i, wd) in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
            .iter()
            .enumerate()
        {
            let x = PAD + i as i32 * (cell_w + gap);
            let color = if i >= 5 { ACCENT } else { DIM };
            c.text_centered(x + cell_w / 2, y, 20.0, false, color, wd);
        }
        y += 10;
        for week in 0..weeks {
            for col in 0..7 {
                let d = first + week * 7 + col - offset;
                if d < first || d >= next {
                    continue;
                }
                let x = PAD + col as i32 * (cell_w + gap);
                let top = y + week as i32 * (cell_h + gap);
                let (_, _, day) = airbnb::parse_date(&airbnb::date_string(d)).expect("valid");
                if d < scan.today {
                    c.text(x + 8, top + 26, 20.0, false, FAINT, &day.to_string());
                    continue;
                }
                match arrivals.get(&d) {
                    Some(&(avg, n, exact)) => {
                        c.rect(x, top, cell_w, cell_h, heat(frac(avg, scale)));
                        c.text(x + 8, top + 26, 20.0, false, WHITE, &day.to_string());
                        let price = format!("€{:.0}{}", avg, if exact { "" } else { "*" });
                        c.text_centered(x + cell_w / 2, top + 60, 28.0, true, WHITE, &price);
                        c.text_right(
                            x + cell_w - 8,
                            top + 24,
                            18.0,
                            false,
                            WHITE,
                            &format!("{n}n"),
                        );
                    }
                    None => {
                        let booked = scan.nights.get(&d) == Some(&false);
                        c.rect(x, top, cell_w, cell_h, if booked { BOOKED } else { FREE });
                        c.text(x + 8, top + 26, 20.0, false, DIM, &day.to_string());
                        let mark = if booked { "×" } else { "–" };
                        c.text_centered(x + cell_w / 2, top + 62, 28.0, false, FAINT, mark);
                    }
                }
                // The Budget / Value stays as bands over their nights.
                let mut band_y = top + cell_h - 8;
                for (stay, color) in [(budget, BUDGET), (value, VALUE)] {
                    if let Some((sd, sn, _, _)) = stay
                        && (sd..sd + sn as i64).contains(&d)
                    {
                        c.rect(x, band_y, cell_w + if col < 6 { gap } else { 0 }, 8, color);
                        band_y -= 8;
                    }
                    if budget.map(|b| (b.0, b.1)) == value.map(|v| (v.0, v.1)) {
                        // Both: one stay, drawn once in both colours.
                        if let Some((sd, sn, _, _)) = stay
                            && (sd..sd + sn as i64).contains(&d)
                        {
                            c.rect(x, band_y, cell_w + if col < 6 { gap } else { 0 }, 8, VALUE);
                        }
                        break;
                    }
                }
            }
        }
        y += weeks as i32 * (cell_h + gap);
    }

    // Chart of the nights.
    y += 50;
    c.text(
        PAD,
        y,
        26.0,
        true,
        ACCENT,
        "Nights: lowest €/night of a stay including it",
    );
    y += 20;
    let days = scan.job.flex.days();
    let axis_w = 70;
    let left = PAD + axis_w;
    let width = W - PAD - left;
    let bar_w = (width as f32 / days.len().max(1) as f32).max(2.0);
    let bottom = y + chart_h - 40;
    let top = y + 10;
    let values: Vec<f64> = days.iter().filter_map(|d| cover.get(d).copied()).collect();
    let (clo, chi) = (
        values.iter().copied().fold(f64::INFINITY, f64::min),
        values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
    );
    let bar_h = |v: f64| -> i32 {
        let span = (bottom - top) as f64;
        let f = if chi > clo {
            (v - clo) / (chi - clo)
        } else {
            1.0
        };
        (span * (0.25 + 0.75 * f)) as i32
    };
    // Axis labels for the cheapest and dearest night.
    if clo.is_finite() {
        c.text_right(
            left - 10,
            bottom - bar_h(clo) + 8,
            18.0,
            false,
            DIM,
            &format!("€{clo:.0}"),
        );
        if chi > clo {
            c.text_right(
                left - 10,
                bottom - bar_h(chi) + 8,
                18.0,
                false,
                DIM,
                &format!("€{chi:.0}"),
            );
        }
    }
    c.rect(left, bottom, width, 2, LINE);
    for (i, &d) in days.iter().enumerate() {
        let x0 = left + (i as f32 * bar_w) as i32;
        let x1 = left + ((i + 1) as f32 * bar_w) as i32;
        let wd = weekday(d);
        if wd == "Sat" || wd == "Sun" {
            c.rect(x0, top, x1 - x0, bottom - top, WEEKEND);
        }
        let inner = (x1 - x0 - 3).max(1);
        if let Some(&v) = cover.get(&d) {
            let h = bar_h(v);
            c.rect(x0 + 1, bottom - h, inner, h, heat(frac(v, scale)));
        } else if scan.nights.get(&d) == Some(&false) {
            c.text_centered(x0 + (x1 - x0) / 2, bottom - 8, 16.0, false, FAINT, "×");
        } else if d >= scan.today {
            c.rect(x0 + 1, bottom - 4, inner, 4, FREE);
        }
        let (_, _, day) = airbnb::parse_date(&airbnb::date_string(d)).expect("valid");
        if day == 1 || day % 5 == 0 {
            c.text_centered(
                x0 + (x1 - x0) / 2,
                bottom + 24,
                16.0,
                false,
                DIM,
                &day.to_string(),
            );
        }
    }
    y += chart_h + 20;

    // Best stay per length, on the same day axis as the chart.
    c.text(PAD, y, 26.0, true, ACCENT, "Best stay per length");
    y += 22;
    let x_of = |d: i64| left + ((d - days[0]) as f32 * bar_w) as i32;
    let row_h = 34;
    let rows_top = y;
    for (i, &d) in days.iter().enumerate() {
        let wd = weekday(d);
        if wd == "Sat" || wd == "Sun" {
            let x0 = left + (i as f32 * bar_w) as i32;
            let x1 = left + ((i + 1) as f32 * bar_w) as i32;
            c.rect(x0, rows_top, x1 - x0, row_h * best.len() as i32, WEEKEND);
        }
    }
    for b in &best {
        let d = b.days[0];
        let per = b.total / b.nights as f64;
        let x0 = x_of(d);
        let x1 = x_of(d + b.nights as i64);
        c.text_right(left - 10, y + 24, 20.0, true, FG, &format!("{}n", b.nights));
        c.rect(
            x0 + 1,
            y + 6,
            (x1 - x0 - 2).max(2),
            row_h - 12,
            heat(frac(per, scale)),
        );
        let mut label = format!(
            "{} · {}{} · {}/n",
            stay_dates(d, b.nights),
            crate::prices::eur(b.total),
            if b.exact { "" } else { "*" },
            crate::prices::eur(per)
        );
        if b.days.len() > 1 {
            label.push_str(&format!(" · +{} dates", b.days.len() - 1));
        }
        let is_budget = budget.is_some_and(|s| s.1 == b.nights && s.0 == d);
        let is_value = value.is_some_and(|s| s.1 == b.nights && s.0 == d);
        let tag = match (is_budget, is_value) {
            (true, true) => Some(("BOTH", VALUE)),
            (true, false) => Some(("BUDGET", BUDGET)),
            (false, true) => Some(("VALUE", VALUE)),
            _ => None,
        };
        let size = 17.0;
        let tag_w = tag.map_or(0, |(t, _)| Canvas::text_width(15.0, t) + 22);
        let w = Canvas::text_width(size, &label) + tag_w;
        let (tx, after) = if x1 + 10 + w <= W - PAD {
            (x1 + 10, true)
        } else {
            (x0 - 10 - w, false)
        };
        let _ = after;
        let end = c.text(tx, y + 23, size, false, FG, &label);
        if let Some((t, color)) = tag {
            let pw = Canvas::text_width(15.0, t) + 12;
            c.rect(end + 10, y + 6, pw, row_h - 12, color);
            c.text(end + 16, y + 23, 15.0, true, BG, t);
        }
        y += row_h;
    }
    y += 16;

    // Legend: the price scale, then the marks.
    let (lo, hi) = scale;
    c.text(PAD, y + 20, 18.0, false, DIM, "€/night");
    let gx = PAD
        + Canvas::text_width(18.0, "€/night  ")
        + Canvas::text_width(18.0, &format!("€{lo:.0} "));
    c.text_right(gx - 6, y + 20, 18.0, true, FG, &format!("€{lo:.0}"));
    let gw = 240;
    for i in 0..gw {
        c.rect(gx + i, y + 6, 1, 18, heat(i as f64 / (gw - 1) as f64));
    }
    c.text(gx + gw + 8, y + 20, 18.0, true, FG, &format!("€{hi:.0}"));
    let bx = gx + gw + 8 + Canvas::text_width(18.0, &format!("€{hi:.0}")) + 30;
    c.rect(bx, y + 9, 26, 10, BUDGET);
    let bx = c.text(bx + 34, y + 20, 18.0, false, DIM, "Budget");
    c.rect(bx + 20, y + 9, 26, 10, VALUE);
    c.text(bx + 54, y + 20, 18.0, false, DIM, "Value");
    y += 28;
    let end = legend(
        &mut c,
        y,
        "× booked · – free, but no stay starts then · Nn = length of that day's cheapest stay · * fees/taxes unconfirmed",
    );
    c.crop(end + PAD);
    c.png()
}

/// "11–16 Dec" (or "28 Dec–3 Jan").
fn stay_dates(d: i64, n: u32) -> String {
    let (_, m1, d1) = airbnb::parse_date(&airbnb::date_string(d)).expect("valid");
    let (_, m2, d2) = airbnb::parse_date(&airbnb::date_string(d + n as i64)).expect("valid");
    let mon = |m: u32| &MONTH_NAMES[m as usize - 1][..3];
    if m1 == m2 {
        format!("{d1}–{d2} {}", mon(m2))
    } else {
        format!("{d1} {}–{d2} {}", mon(m1), mon(m2))
    }
}

/// The answer first: the Budget and Value stays as cards. Returns the y below.
fn cards(c: &mut Canvas, scan: &Scan, y: i32) -> i32 {
    let (Some(b), Some(v)) = (scan.budget(), scan.value()) else {
        return y;
    };
    let line = |s: (i64, u32, f64, bool)| {
        format!(
            "{} · {}n · {}{} · {}/night",
            stay_dates(s.0, s.1),
            s.1,
            crate::prices::eur(s.2),
            if s.3 { "" } else { "*" },
            crate::prices::eur(s.2 / s.1 as f64)
        )
    };
    let h = 74;
    let card = |c: &mut Canvas, x: i32, w: i32, tag: &str, color: Rgb, what: &str, text: &str| {
        c.rect(x, y, w, h, CARD);
        c.rect(x, y, 6, h, color);
        let e = c.text(x + 20, y + 26, 16.0, true, color, tag);
        c.text(e + 10, y + 26, 16.0, false, DIM, what);
        c.text(x + 20, y + 58, 22.0, true, WHITE, text);
    };
    if (b.0, b.1) == (v.0, v.1) {
        card(
            c,
            PAD,
            W - 2 * PAD,
            "BOTH",
            VALUE,
            "lowest total and lowest €/night",
            &line(b),
        );
    } else {
        let w = (W - 2 * PAD - 12) / 2;
        let short = |s: (i64, u32, f64, bool), per: bool| {
            if per {
                format!(
                    "{} · {}n · {}/night{}",
                    stay_dates(s.0, s.1),
                    s.1,
                    crate::prices::eur(s.2 / s.1 as f64),
                    if s.3 { "" } else { "*" }
                )
            } else {
                format!(
                    "{} · {}n · {}{}",
                    stay_dates(s.0, s.1),
                    s.1,
                    crate::prices::eur(s.2),
                    if s.3 { "" } else { "*" }
                )
            }
        };
        card(
            c,
            PAD,
            w,
            "BUDGET",
            BUDGET,
            "lowest total",
            &short(b, false),
        );
        card(
            c,
            PAD + w + 12,
            w,
            "VALUE",
            VALUE,
            "lowest €/night",
            &short(v, true),
        );
    }
    y + h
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

/// Wrapped small print; returns the y below it.
fn legend(c: &mut Canvas, y: i32, s: &str) -> i32 {
    let max = ((c.w - 2 * PAD) as f32 / Canvas::advance(18.0)) as usize;
    let mut line = String::new();
    let mut yy = y + 20;
    for word in s.split(' ') {
        if line.chars().count() + word.chars().count() + 1 > max && !line.is_empty() {
            c.text(PAD, yy, 18.0, false, DIM, &line);
            yy += 26;
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    c.text(PAD, yy, 18.0, false, DIM, &line);
    yy + 8
}

/// Every check-in day × stay length, like the scanner script's matrix:
/// €/night on the price colour, × booked, n/a refused by Airbnb, ! error,
/// · not checked, — outside the month or in the past. Days and lengths
/// with nothing bookable are left out; a line marks skipped days.
pub fn matrix_png(scan: &Scan) -> Vec<u8> {
    let scale = scale(scan).unwrap_or((0.0, 0.0));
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
        // Nothing bookable at all: show the whole (crossed-out) grid.
        days = all_days;
        lengths = (flex.min_nights..=flex.max_nights).collect();
    }
    let size = 20.0;
    let adv = Canvas::advance(size);
    let label_w = (adv * 11.0) as i32;
    let col_w = ((adv * 5.0) as i32).max(56);
    let row_h = 32;
    let gap_h = 12;
    let what = "€/night by check-in day × nights";
    let content = label_w + col_w * lengths.len() as i32;
    let width = [
        content,
        Canvas::text_width(22.0, &subtitle(scan)),
        Canvas::text_width(22.0, &stats_line(scan)),
        Canvas::text_width(26.0, what),
        560,
    ]
    .into_iter()
    .max()
    .expect("non-empty")
        + 2 * PAD;
    let stopped_h = if scan.stopped.is_some() { 30 } else { 0 };
    let height = 240 + stopped_h + 50 + (row_h + gap_h) * days.len() as i32 + 160;
    let mut c = Canvas::new(width, height);
    let mut y = 0;
    header(&mut c, scan, &mut y, what);
    y += 40;
    c.text(PAD, y, size, true, DIM, "Check-in");
    for (i, n) in lengths.iter().enumerate() {
        let x = PAD + label_w + i as i32 * col_w;
        c.text_centered(x + col_w / 2, y, size, true, FG, &format!("{n}n"));
    }
    y += 12;
    c.rect(PAD, y, content, 2, LINE);
    y += 4;
    let mut prev: Option<i64> = None;
    for &d in &days {
        if prev.is_some_and(|p| d > p + 1) {
            // Days without a bookable stay in between.
            c.rect(PAD, y + gap_h / 2 - 1, content, 2, BOOKED);
            y += gap_h;
        }
        prev = Some(d);
        let wd = weekday(d);
        let (_, m, dd) = airbnb::parse_date(&airbnb::date_string(d)).expect("valid");
        let label = format!("{wd} {dd:>2} {}", &MONTH_NAMES[m as usize - 1][..3]);
        let color = if d < scan.today {
            FAINT
        } else if wd == "Sat" || wd == "Sun" {
            ACCENT
        } else {
            FG
        };
        c.text(PAD + 4, y + row_h - 9, size, false, color, &label);
        for (i, &n) in lengths.iter().enumerate() {
            let x = PAD + label_w + i as i32 * col_w;
            let (text, fg, bg) = match scan.cell(d, n) {
                Cell::Price { per_night, exact } => (
                    format!("{:.0}{}", per_night, if exact { "" } else { "*" }),
                    WHITE,
                    Some(heat(frac(per_night, scale))),
                ),
                Cell::Booked => ("×".to_string(), FAINT, None),
                Cell::Refused => ("n/a".to_string(), REFUSED, None),
                Cell::Error => ("!".to_string(), WARN, None),
                Cell::Unchecked => ("·".to_string(), DIM, None),
                Cell::Outside => ("—".to_string(), BOOKED_TEXT, None),
            };
            if let Some(bg) = bg {
                c.rect(x + 2, y + 2, col_w - 4, row_h - 4, bg);
            }
            c.text_centered(x + col_w / 2, y + row_h - 9, size, bg.is_some(), fg, &text);
        }
        y += row_h;
    }
    y += 10;
    let mut note = String::from(
        "€/night · green = cheaper, red = dearer · × not bookable per calendar · n/a refused by Airbnb's booking box · ! error · · not checked · — leaves the month · * fees/taxes unconfirmed",
    );
    if trimmed && !days.is_empty() {
        note.push_str(" · days and lengths with nothing bookable are left out");
    }
    let end = legend(&mut c, y, &note);
    c.crop(end + PAD);
    c.png()
}

const BOOKED_TEXT: Rgb = [52, 54, 74];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heat_scale_matches_the_script() {
        assert_eq!(heat(0.0), [30, 120, 45]);
        assert_eq!(heat(1.0), [180, 55, 45]);
        assert_eq!(heat(2.0), heat(1.0));
        assert_eq!(frac(5.0, (5.0, 5.0)), 0.0);
        assert_eq!(frac(7.5, (5.0, 10.0)), 0.5);
    }

    #[test]
    fn draws_text_and_shapes() {
        let mut c = Canvas::new(200, 60);
        c.rect(0, 0, 10, 10, WHITE);
        c.rect(190, 50, 50, 50, WHITE); // clipped
        let end = c.text(60, 40, 24.0, true, WHITE, "€125*");
        assert!(end > 60 + 4 * 10);
        assert_eq!(
            Canvas::text_width(24.0, "ab"),
            (Canvas::advance(24.0) * 2.0).round() as i32
        );
        // Some pixels became (nearly) white where the text is.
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
        assert_eq!(fit("abcdef", 4), "abc…");
    }
}
