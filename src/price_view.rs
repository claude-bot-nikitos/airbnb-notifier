//! A `/prices` result in Telegram: the price picture with a calendar of
//! check-in days as buttons, plus the full table and the CSV on request.
//!
//! Tapping a day swaps the caption for every stay length from that day
//! (with booking links); "↩ Overview" swaps it back. Scans are kept in
//! memory for the buttons; after a restart they answer "run /prices again".

use std::collections::VecDeque;
use std::sync::Mutex;

use crate::airbnb;
use crate::bot::Api;
use crate::prices::{Cell, Scan, day_label};
use crate::render;
use crate::telegram::Keyboard;
use crate::util::{esc, strip_html};

/// Visible characters Telegram allows in a caption is 1024; keep a margin.
pub const CAPTION_MAX: usize = 1000;
/// How many recent scans keep working buttons.
const KEEP: usize = 10;
/// Taller pictures go as files: Telegram shrinks photos to 2560 px.
const PHOTO_MAX_H: u32 = 2560;
/// Telegram allows 100 buttons per message.
const MAX_BUTTONS: usize = 100;

pub const HINT: &str = "👇 Tap a check-in day for every stay from it.";
const EXPIRED: &str = "This price list has expired. Run /prices again.";

/// Recent scans by key (the key is in the buttons' data).
#[derive(Default)]
pub struct Scans {
    last: u32,
    list: VecDeque<(u32, Scan)>,
}

impl Scans {
    /// Keeps `scan` and returns its key. Keys follow the clock, so buttons
    /// from before a restart never reach a newer scan.
    pub fn add(&mut self, scan: Scan, now: i64) -> u32 {
        let key = (now.clamp(0, u32::MAX as i64) as u32).max(self.last.saturating_add(1));
        self.last = key;
        self.list.push_back((key, scan));
        while self.list.len() > KEEP {
            self.list.pop_front();
        }
        key
    }

    pub fn get(&self, key: u32) -> Option<&Scan> {
        self.list.iter().find(|(k, _)| *k == key).map(|(_, s)| s)
    }
}

/// Length of the text Telegram counts (UTF-16 units of the visible text).
pub fn visible_len(html: &str) -> usize {
    strip_html(html).encode_utf16().count()
}

/// Keeps whole lines of `html` (each line closes its own tags) so that the
/// visible text fits in `max`.
pub fn fit(html: &str, max: usize) -> String {
    if visible_len(html) <= max {
        return html.to_string();
    }
    let mut out = String::new();
    for line in html.lines() {
        let next = format!("{out}{line}\n");
        if visible_len(&next) + 1 > max {
            break;
        }
        out = next;
    }
    out.push('…');
    out
}

fn title(scan: &Scan) -> String {
    scan.name
        .clone()
        .unwrap_or_else(|| format!("listing {}", scan.job.listing))
}

/// The photo's caption, and the full report as a separate message when it
/// is too long for a caption.
pub fn overview_caption(scan: &Scan) -> (String, Option<String>) {
    let report = scan.html();
    let full = format!("{}\n\n{HINT}", report.trim_end());
    if visible_len(&full) <= CAPTION_MAX {
        return (full, None);
    }
    let head = report.split("\n\n").next().unwrap_or_default();
    let short = fit(
        &format!("{head}\n\nBest dates per length: in the next message.\n{HINT}"),
        CAPTION_MAX,
    );
    (short, Some(report))
}

/// Caption for one check-in day.
pub fn day_caption(scan: &Scan, d: i64) -> String {
    let mut out = format!("💶 <b>{}</b>\n{}", esc(&title(scan)), scan.day_html(d));
    if out.contains("*</b>") {
        out.push_str("* fees or taxes may be missing\n");
    }
    fit(&out, CAPTION_MAX)
}

/// Why a day without a price has no stays (a button toast, ≤ 200 chars).
fn day_toast(scan: &Scan, d: i64) -> String {
    let label = day_label(d);
    let flex = &scan.job.flex;
    if d < scan.today {
        return format!("{label} has passed");
    }
    if scan.nights.get(&d) == Some(&false) {
        return format!("{label}: booked");
    }
    let cells: Vec<Cell> = (flex.min_nights..=flex.max_nights)
        .map(|n| scan.cell(d, n))
        .collect();
    if cells.contains(&Cell::Unchecked) {
        format!("{label}: not checked, the scan stopped early")
    } else if cells.contains(&Cell::Refused) {
        format!("{label}: Airbnb refuses every stay from this day")
    } else if cells.contains(&Cell::Error) {
        format!("{label}: Airbnb's price could not be read")
    } else if flex.min_nights == flex.max_nights {
        format!("No {}-night stay can start on {label}", flex.min_nights)
    } else {
        format!(
            "No {}–{}-night stay can start on {label}",
            flex.min_nights, flex.max_nights
        )
    }
}

/// Green → red by where `v` lies between the cheapest and dearest day.
fn tier(v: f64, lo: f64, hi: f64) -> &'static str {
    let f = if hi > lo { (v - lo) / (hi - lo) } else { 0.0 };
    ["🟢", "🟡", "🟠", "🔴"][((f * 4.0) as usize).min(3)]
}

/// The buttons under the picture: check-in days (coloured by their cheapest
/// €/night), then the table and the CSV. `selected` is the day shown.
pub fn keyboard(scan: &Scan, key: u32, selected: Option<i64>) -> Keyboard {
    let best = scan.by_arrival();
    let lo = best.values().map(|b| b.0).fold(f64::INFINITY, f64::min);
    let hi = best.values().map(|b| b.0).fold(f64::NEG_INFINITY, f64::max);
    let label = |d: i64, with_month: bool| {
        let (_, m, dd) = airbnb::parse_date(&airbnb::date_string(d)).expect("valid");
        let mark = match best.get(&d) {
            _ if selected == Some(d) => "📍",
            Some(b) => tier(b.0, lo, hi),
            None => "",
        };
        if with_month {
            format!("{mark}{dd} {}", &render::MONTH_NAMES[m as usize - 1][..3])
        } else {
            format!("{mark}{dd}")
        }
    };
    let day_button = |d: i64, with_month: bool| (label(d, with_month), format!("pd:{key}:{d}"));
    let mut kb = Keyboard::new();
    let months = &scan.job.flex.months;
    if months.len() <= 2 {
        // A calendar per month, weeks without any priced day left out.
        for &(y, m) in months {
            let (first, next) = airbnb::month_bounds(y, m);
            let monday = first - weekday_index(first);
            let mut rows = Vec::new();
            for week in (monday..next).step_by(7) {
                if !(week..week + 7).any(|d| best.contains_key(&d)) {
                    continue;
                }
                rows.push(
                    (week..week + 7)
                        .map(|d| {
                            if (first..next).contains(&d) {
                                day_button(d, false)
                            } else {
                                ("·".to_string(), "px".to_string())
                            }
                        })
                        .collect(),
                );
            }
            if !rows.is_empty() {
                let name = format!("{} {y}", render::MONTH_NAMES[m as usize - 1]);
                kb.push(vec![(name, "px".to_string())]);
                kb.extend(rows);
            }
        }
    } else {
        // Many months: just the priced days, four to a row.
        let days: Vec<i64> = best.keys().copied().take(MAX_BUTTONS - 4).collect();
        for chunk in days.chunks(4) {
            kb.push(chunk.iter().map(|&d| day_button(d, true)).collect());
        }
    }
    let mut actions = Vec::new();
    if selected.is_some() {
        actions.push(("↩ Overview".to_string(), format!("pb:{key}")));
    }
    actions.push(("🔢 All stays".to_string(), format!("pm:{key}")));
    actions.push(("📄 CSV".to_string(), format!("pv:{key}")));
    kb.push(actions);
    kb
}

/// Monday = 0 … Sunday = 6.
fn weekday_index(d: i64) -> i64 {
    (d + 3).rem_euclid(7)
}

/// Sends a finished scan: the picture with its buttons, or plain text when
/// nothing could be priced (or the picture can't be sent).
pub fn deliver(api: &dyn Api, chat_id: i64, scans: &Mutex<Scans>, scan: Scan, now: i64) {
    let report = scan.html();
    if scan.by_arrival().is_empty() {
        send_or_log(api.send(chat_id, &report, None), chat_id);
        return;
    }
    let png = render::overview_png(&scan, &render::View::default());
    let (caption, rest) = overview_caption(&scan);
    let key = scans.lock().unwrap().add(scan.clone(), now);
    let kb = keyboard(&scan, key, None);
    match api.send_photo_png(chat_id, &png, &caption, Some(&kb)) {
        Ok(()) => {
            if let Some(rest) = rest {
                send_or_log(api.send(chat_id, &rest, None), chat_id);
            }
        }
        Err(e) => {
            log::error!("sending the price picture to {chat_id} failed: {e:#}");
            let extras: Keyboard = vec![
                kb.last()
                    .expect("action row")
                    .iter()
                    .filter(|(_, d)| !d.starts_with("pb:"))
                    .cloned()
                    .collect(),
            ];
            send_or_log(api.send(chat_id, &report, Some(&extras)), chat_id);
        }
    }
}

fn send_or_log(res: anyhow::Result<()>, chat_id: i64) {
    if let Err(e) = res {
        log::error!("send to {chat_id} failed: {e:#}");
    }
}

/// File name stem for a scan's files: prices-<listing>-<months>.
pub fn file_stem(scan: &Scan) -> String {
    let months: Vec<String> = scan
        .job
        .flex
        .months
        .iter()
        .map(|(y, m)| format!("{y}-{m:02}"))
        .collect();
    format!("prices-{}-{}", scan.job.listing, months.join("_"))
}

/// A picture as a photo, or as a file when Telegram would shrink it too much
/// (or refuses the photo).
fn send_picture(api: &dyn Api, chat_id: i64, png: &[u8], name: &str, caption: &str) {
    let (_, h) = render::png_size(png);
    if h <= PHOTO_MAX_H {
        match api.send_photo_png(chat_id, png, caption, None) {
            Ok(()) => return,
            Err(e) => log::warn!("photo refused, sending as a file: {e:#}"),
        }
    }
    send_or_log(api.send_document(chat_id, name, png, caption), chat_id);
}

/// Handles the price buttons (`pd`, `pb`, `pm`, `pv`, `px`); returns the
/// toast to show.
pub fn on_button(
    api: &dyn Api,
    chat_id: i64,
    message_id: i64,
    scans: &Mutex<Scans>,
    data: &str,
) -> String {
    let mut parts = data.split(':');
    let action = parts.next().unwrap_or_default();
    let Some(key) = parts.next().and_then(|k| k.parse::<u32>().ok()) else {
        return String::new();
    };
    let Some(scan) = scans.lock().unwrap().get(key).cloned() else {
        return EXPIRED.into();
    };
    let edit = |caption: &str, kb: &Keyboard| {
        if let Err(e) = api.edit_caption(chat_id, message_id, caption, Some(kb)) {
            log::warn!("caption edit failed: {e:#}");
        }
    };
    match action {
        "pd" => {
            let Some(d) = parts.next().and_then(|d| d.parse::<i64>().ok()) else {
                return String::new();
            };
            if !scan.by_arrival().contains_key(&d) {
                return day_toast(&scan, d);
            }
            edit(&day_caption(&scan, d), &keyboard(&scan, key, Some(d)));
            String::new()
        }
        "pb" => {
            edit(&overview_caption(&scan).0, &keyboard(&scan, key, None));
            String::new()
        }
        "pm" => {
            let caption = format!(
                "🔢 <b>{}</b>\nEvery stay: €/night by check-in day (rows) and nights (columns).",
                esc(&title(&scan))
            );
            let png = render::matrix_png(&scan);
            send_picture(
                api,
                chat_id,
                &png,
                &format!("{}-all.png", file_stem(&scan)),
                &caption,
            );
            "Sending the table…".into()
        }
        "pv" => {
            let caption = format!(
                "📄 <b>{}</b>\nEvery stay with its status, total, €/night and booking link.",
                esc(&title(&scan))
            );
            send_or_log(
                api.send_document(
                    chat_id,
                    &format!("{}.csv", file_stem(&scan)),
                    scan.csv().as_bytes(),
                    &caption,
                ),
                chat_id,
            );
            "Sending the CSV…".into()
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_whole_lines() {
        let html = "<b>a</b>\n<a href=\"https://very-long-url\">bb</a>\ncc\n";
        assert_eq!(fit(html, 100), html);
        assert_eq!(
            fit(html, 6),
            "<b>a</b>\n<a href=\"https://very-long-url\">bb</a>\n…"
        );
        assert_eq!(visible_len("🟢 &amp;"), 4);
    }

    #[test]
    fn tiers_go_green_to_red() {
        assert_eq!(tier(100.0, 100.0, 200.0), "🟢");
        assert_eq!(tier(130.0, 100.0, 200.0), "🟡");
        assert_eq!(tier(160.0, 100.0, 200.0), "🟠");
        assert_eq!(tier(200.0, 100.0, 200.0), "🔴");
        assert_eq!(tier(5.0, 5.0, 5.0), "🟢");
    }

    #[test]
    fn keys_never_repeat() {
        let mut s = Scans::default();
        let scan = crate::prices::tests::sample_scan();
        let a = s.add(scan.clone(), 1000);
        let b = s.add(scan.clone(), 1000);
        assert_eq!((a, b), (1000, 1001));
        for i in 0..KEEP {
            s.add(scan.clone(), 2000 + i as i64);
        }
        assert!(s.get(a).is_none(), "oldest dropped");
        assert!(s.get(2000).is_some());
        assert_eq!(s.add(scan, -5), 2000 + KEEP as u32);
    }
}
