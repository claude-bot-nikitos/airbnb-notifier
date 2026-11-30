//! A `/prices` result in Telegram.
//!
//! One photo message is the interactive view: the picture (see render.rs),
//! a caption that answers first, and buttons — stay lengths (Any, 5n, 6n…),
//! 📅 check-in day (the buttons turn into a calendar), 🔢 all stays (the
//! grid as its own message), 📤 share (picture and grid as one album with
//! links and no buttons, made to be forwarded), 📄 CSV and 🔄 re-scan.
//! Taps redraw the picture and caption in place. Scans are kept in memory
//! for the buttons; after a restart they answer "run /prices again".
//!
//! Button data (≤ 64 bytes): `q<op>:<key>[:<nights>:<day>]`, nights 0 =
//! any length, day 0 = none. Ops: v view, c calendar, d day without a
//! stay, n nothing, m grid, x CSV, s share, r re-scan.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use crate::airbnb;
use crate::bot::Api;
use crate::prices::{Cell, Job, Quote, Scan, day_label, eur};
use crate::render::{self, View};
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

/// Head lines, then `list` (optionally in an expandable quote), then tail
/// lines — dropping list lines from the end until it fits a caption.
fn compose(head: &[String], list: &[String], tail: &[String], quote: bool) -> String {
    let build = |keep: usize| {
        let mut parts = vec![head.join("\n")];
        if keep > 0 || !list.is_empty() {
            let mut body = list[..keep].join("\n");
            if keep < list.len() {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&format!("…and {} more", list.len() - keep));
            }
            parts.push(if quote {
                format!("<blockquote expandable>{body}</blockquote>")
            } else {
                body
            });
        }
        if !tail.is_empty() {
            parts.push(tail.join("\n"));
        }
        parts.join("\n")
    };
    for keep in (0..=list.len()).rev() {
        let s = build(keep);
        if visible_len(&s) <= CAPTION_MAX {
            return s;
        }
    }
    fit(&head.join("\n"), CAPTION_MAX)
}

fn title(scan: &Scan) -> String {
    scan.name
        .clone()
        .unwrap_or_else(|| format!("Listing {}", scan.job.listing))
}

fn star(exact: bool) -> &'static str {
    if exact { "" } else { "*" }
}

fn link(scan: &Scan, d: i64, n: u32, text: &str) -> String {
    format!("<a href=\"{}\">{}</a>", esc(&scan.link(d, n)), esc(text))
}

fn title_link(scan: &Scan) -> String {
    format!(
        "<a href=\"{}\">{}</a>",
        esc(&scan.listing_link()),
        esc(&title(scan))
    )
}

/// ⭐ (lowest €/night), 💰 (lowest total) marks for a stay.
fn marks(scan: &Scan, d: i64, n: u32) -> &'static str {
    let b = scan.budget().is_some_and(|s| (s.0, s.1) == (d, n));
    let v = scan.value().is_some_and(|s| (s.0, s.1) == (d, n));
    match (v, b) {
        (true, true) => " ⭐💰",
        (true, false) => " ⭐",
        (false, true) => " 💰",
        _ => "",
    }
}

/// " +€152" for one more night, " +€300 for 2 more nights" across a gap.
fn step(prev: Option<(u32, f64)>, n: u32, total: f64) -> String {
    match prev {
        Some((pn, pt)) if pn + 1 == n => format!(" <b>+{}</b>", eur(total - pt)),
        Some((pn, pt)) => format!(" <b>+{}</b> for {} more nights", eur(total - pt), n - pn),
        None => String::new(),
    }
}

/// The best stay of each length, with what each extra night adds.
fn length_lines(scan: &Scan) -> Vec<String> {
    let mut prev = None;
    scan.best_per_length()
        .into_iter()
        .map(|b| {
            let d = b.days[0];
            let mut line = format!(
                "{}n {} · {}{}{}{}",
                b.nights,
                link(scan, d, b.nights, &render::stay_dates(d, b.nights)),
                eur(b.total),
                star(b.exact),
                step(prev, b.nights, b.total),
                marks(scan, d, b.nights)
            );
            if b.days.len() > 1 {
                line.push_str(&format!(" (+{} dates)", b.days.len() - 1));
            }
            prev = Some((b.nights, b.total));
            line
        })
        .collect()
}

/// ⭐ Value and 💰 Budget (one line when one stay is both).
fn answer_lines(scan: &Scan) -> Vec<String> {
    let (Some(b), Some(v)) = (scan.budget(), scan.value()) else {
        return vec![];
    };
    let stay = |s: (i64, u32, f64, bool)| {
        format!(
            "{} · {}n · <b>{}{}</b> ({}/n)",
            link(scan, s.0, s.1, &render::stay_arrow(s.0, s.1)),
            s.1,
            eur(s.2),
            star(s.3),
            eur(s.2 / s.1 as f64)
        )
    };
    if (b.0, b.1) == (v.0, v.1) {
        return vec![format!(
            "⭐💰 <b>Best:</b> {} — lowest total and €/night",
            stay(b)
        )];
    }
    let mut out = vec![
        format!("⭐ <b>Value:</b> {}", stay(v)),
        format!("💰 <b>Budget:</b> {}", stay(b)),
    ];
    if v.1 > b.1 {
        let extra = v.1 - b.1;
        out.push(format!(
            "<i>Value = Budget +{} for {extra} more night{} ({} each).</i>",
            eur(v.2 - b.2),
            if extra == 1 { "" } else { "s" },
            eur((v.2 - b.2) / extra as f64)
        ));
    }
    out
}

/// Warnings and the fees note.
fn notes(scan: &Scan) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(why) = &scan.stopped {
        out.push(format!("⚠️ {}", esc(why)));
    }
    let totals: Vec<bool> = scan
        .quotes
        .iter()
        .filter_map(|(_, _, q)| match q {
            Quote::Total { exact, .. } => Some(*exact),
            _ => None,
        })
        .collect();
    if totals.iter().all(|e| !e) && !totals.is_empty() {
        out.push("<i>* No quote confirmed fees/taxes — check the final price.</i>".into());
    } else if totals.contains(&false) {
        out.push("<i>* Fees/taxes may be missing — check the final price.</i>".into());
    }
    out
}

/// The overview: who, the answer, every length (folded), notes.
pub fn overview_caption(scan: &Scan) -> String {
    let mut head = vec![format!(
        "💶 <b>{}</b> · {} · {}",
        title_link(scan),
        esc(&airbnb::flex_label(&scan.job.flex)),
        esc(&scan.job.guests.label())
    )];
    head.extend(answer_lines(scan));
    compose(&head, &length_lines(scan), &notes(scan), true)
}

/// Priced check-ins: for one length (totals), or any (cheapest per night).
/// Values: (total or €/night, nights, exact).
fn starts(scan: &Scan, nights: Option<u32>) -> BTreeMap<i64, (f64, u32, bool)> {
    match nights {
        None => scan.by_arrival(),
        Some(n) => scan
            .quotes
            .iter()
            .filter_map(|(d, qn, q)| match q {
                Quote::Total { eur, exact } if *qn == n => Some((*d, (*eur, n, *exact))),
                _ => None,
            })
            .collect(),
    }
}

/// Every check-in of one length, cheapest marked, with what it costs more.
pub fn length_caption(scan: &Scan, n: u32) -> String {
    let head = vec![format!(
        "💶 <b>{n} nights</b> · {} · {}",
        title_link(scan),
        esc(&airbnb::flex_label(&scan.job.flex))
    )];
    let days = starts(scan, Some(n));
    let best = days
        .iter()
        .min_by(|a, b| a.1.0.total_cmp(&b.1.0).then(a.0.cmp(b.0)))
        .map(|(d, v)| (*d, v.0));
    let list: Vec<String> = days
        .iter()
        .map(|(&d, &(total, _, exact))| {
            let delta = match best {
                Some((bd, _)) if bd == d => " ⭐".to_string(),
                Some((_, bt)) => format!(" +{}", eur(total - bt)),
                None => String::new(),
            };
            format!(
                "{} · {}{} ({}/n){delta}",
                link(scan, d, n, &render::stay_arrow(d, n)),
                eur(total),
                star(exact),
                eur(total / n as f64)
            )
        })
        .collect();
    let mut tail = Vec::new();
    let per_length = scan.best_per_length();
    let total_of = |k: u32| per_length.iter().find(|b| b.nights == k).map(|b| b.total);
    if let (Some(t), Some(p)) = (total_of(n), total_of(n.saturating_sub(1))) {
        tail.push(format!(
            "vs {}n: <b>+{}</b> for night {n} (best dates of each).",
            n - 1,
            eur(t - p)
        ));
    }
    if list.is_empty() {
        tail.push(format!("No {n}-night stay could be priced."));
    }
    tail.extend(notes(scan));
    compose(&head, &list, &tail, false)
}

/// Every length from one check-in day, with what each extra night adds;
/// the chosen length in bold.
pub fn day_caption(scan: &Scan, d: i64, chosen: Option<u32>) -> String {
    let head = vec![format!(
        "📅 <b>Check in {}</b> · {}",
        esc(&day_label(d)),
        title_link(scan)
    )];
    let flex = &scan.job.flex;
    let mut list = Vec::new();
    let mut prev = None;
    let mut first_booked = None;
    for n in flex.min_nights..=flex.max_nights {
        let out = day_label(d + n as i64);
        let line = match scan.cell(d, n) {
            Cell::Price { per_night, exact } => {
                let total = per_night * n as f64;
                let line = format!(
                    "{n}n → {} · {}{} ({}/n){}{}",
                    link(scan, d, n, &out),
                    eur(total),
                    star(exact),
                    eur(per_night),
                    step(prev, n, total),
                    marks(scan, d, n)
                );
                prev = Some((n, total));
                line
            }
            Cell::Refused => format!("{n}n → {}: not bookable (Airbnb)", esc(&out)),
            Cell::Error => format!("{n}n: the price could not be read"),
            Cell::Unchecked => format!("{n}n: not checked"),
            Cell::Booked => {
                first_booked.get_or_insert(n);
                continue;
            }
            Cell::Outside => continue,
        };
        list.push(if chosen == Some(n) {
            format!("<b>{line}</b>")
        } else {
            line
        });
    }
    let mut tail = Vec::new();
    if list.is_empty() {
        tail.push(day_toast(scan, d, None));
    } else if let Some(k) = first_booked {
        match (d..d + flex.max_nights as i64).find(|x| scan.nights.get(x) == Some(&false)) {
            Some(b) => tail.push(format!("{k}+ nights: {} is booked.", esc(&day_label(b)))),
            None => tail.push(format!("{k}+ nights: not bookable from this day.")),
        }
    }
    tail.extend(notes(scan));
    compose(&head, &list, &tail, false)
}

/// The caption of the shared album: everything needed without the bot.
pub fn share_caption(scan: &Scan) -> String {
    let mut head = vec![
        format!(
            "🏠 <b>{}</b> · {}/rooms/{}",
            title_link(scan),
            esc(scan.job.host.trim_start_matches("www.")),
            scan.job.listing
        ),
        format!(
            "<i>{} · {} · prices checked {}</i>",
            esc(&airbnb::flex_label(&scan.job.flex)),
            esc(&scan.job.guests.label()),
            render::checked_at(scan.at)
        ),
    ];
    head.extend(answer_lines(scan));
    compose(&head, &length_lines(scan), &notes(scan), true)
}

fn caption(scan: &Scan, view: &View) -> String {
    match (view.day, view.nights) {
        (Some(d), n) => day_caption(scan, d, n),
        (None, Some(n)) => length_caption(scan, n),
        (None, None) => overview_caption(scan),
    }
}

/// Why a day has no stay (a button toast, ≤ 200 chars).
fn day_toast(scan: &Scan, d: i64, nights: Option<u32>) -> String {
    let label = day_label(d);
    let flex = &scan.job.flex;
    if d < scan.today {
        return format!("{label} has passed");
    }
    if scan.nights.get(&d) == Some(&false) {
        return format!("{label} is booked");
    }
    let lengths: Vec<u32> = match nights {
        Some(n) => vec![n],
        None => (flex.min_nights..=flex.max_nights).collect(),
    };
    let cells: Vec<Cell> = lengths.iter().map(|&n| scan.cell(d, n)).collect();
    let what = match nights {
        Some(n) => format!("{n}-night"),
        None if flex.min_nights == flex.max_nights => format!("{}-night", flex.min_nights),
        None => format!("{}–{}-night", flex.min_nights, flex.max_nights),
    };
    if cells.contains(&Cell::Unchecked) {
        format!("{label}: not checked, the scan stopped early")
    } else if cells.contains(&Cell::Refused) {
        format!("{label}: Airbnb refuses {what} stays from this day")
    } else if cells.contains(&Cell::Error) {
        format!("{label}: Airbnb's price could not be read")
    } else {
        format!("No {what} stay can start on {label}")
    }
}

fn data(op: char, key: u32, view: &View) -> String {
    format!(
        "q{op}:{key}:{}:{}",
        view.nights.unwrap_or(0),
        view.day.unwrap_or(0)
    )
}

fn check(on: bool, label: &str) -> String {
    if on {
        format!("✓ {label}")
    } else {
        label.to_string()
    }
}

/// The buttons under the picture: lengths, then actions.
pub fn main_keyboard(scan: &Scan, key: u32, view: &View) -> Keyboard {
    let mut lengths = vec![(
        check(view.nights.is_none(), "Any"),
        data(
            'v',
            key,
            &View {
                nights: None,
                ..*view
            },
        ),
    )];
    for b in scan.best_per_length() {
        lengths.push((
            check(view.nights == Some(b.nights), &format!("{}n", b.nights)),
            data(
                'v',
                key,
                &View {
                    nights: Some(b.nights),
                    ..*view
                },
            ),
        ));
    }
    let mut kb: Keyboard = lengths.chunks(7).map(|c| c.to_vec()).collect();
    let mut row = vec![(
        if view.day.is_some() {
            "📅 Other day"
        } else {
            "📅 Check-in day"
        }
        .to_string(),
        data('c', key, view),
    )];
    if view.day.is_some() {
        row.push((
            "↩ Overview".to_string(),
            data('v', key, &View { day: None, ..*view }),
        ));
    }
    row.push(("🔢 All stays".to_string(), format!("qm:{key}")));
    kb.push(row);
    kb.push(vec![
        ("📤 Share".to_string(), data('s', key, view)),
        ("📄 CSV".to_string(), format!("qx:{key}")),
        ("🔄 Re-scan".to_string(), format!("qr:{key}")),
    ]);
    kb
}

/// The day picker: a month calendar (weeks with a check-in), Mon–Sun on
/// top; days without a stay answer why.
pub fn calendar_keyboard(scan: &Scan, key: u32, view: &View) -> Keyboard {
    let days = starts(scan, view.nights);
    let best_day = match view.nights {
        None => scan.value().map(|v| v.0),
        Some(_) => days
            .iter()
            .min_by(|a, b| a.1.0.total_cmp(&b.1.0).then(a.0.cmp(b.0)))
            .map(|(d, _)| *d),
    };
    let nothing = || "qn".to_string();
    let mut kb: Keyboard = vec![
        ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
            .iter()
            .map(|w| (w.to_string(), nothing()))
            .collect(),
    ];
    let multi = scan.job.flex.months.len() > 1;
    let mut count = 8;
    'months: for &(y, m) in &scan.job.flex.months {
        let (first, next) = airbnb::month_bounds(y, m);
        let monday = first - (first + 3).rem_euclid(7);
        let mut title_done = !multi;
        for week in (monday..next).step_by(7) {
            if !(week..week + 7).any(|d| days.contains_key(&d)) {
                continue;
            }
            if count + 8 > MAX_BUTTONS {
                break 'months;
            }
            if !title_done {
                kb.push(vec![(
                    format!("{} {y}", render::MONTH_NAMES[m as usize - 1]),
                    nothing(),
                )]);
                title_done = true;
                count += 1;
            }
            kb.push(
                (week..week + 7)
                    .map(|d| {
                        let (_, _, dd) =
                            airbnb::parse_date(&airbnb::date_string(d)).expect("valid");
                        if !(first..next).contains(&d) {
                            ("·".to_string(), nothing())
                        } else if days.contains_key(&d) {
                            let label = if view.day == Some(d) {
                                format!("✓ {dd}")
                            } else if best_day == Some(d) {
                                format!("⭐ {dd}")
                            } else {
                                dd.to_string()
                            };
                            (
                                label,
                                data(
                                    'v',
                                    key,
                                    &View {
                                        day: Some(d),
                                        ..*view
                                    },
                                ),
                            )
                        } else {
                            (
                                "·".to_string(),
                                data(
                                    'd',
                                    key,
                                    &View {
                                        day: Some(d),
                                        ..*view
                                    },
                                ),
                            )
                        }
                    })
                    .collect(),
            );
            count += 7;
        }
    }
    kb.push(vec![("↩ Back".to_string(), data('v', key, view))]);
    kb
}

/// Sends a finished scan: the picture with its caption and buttons, or the
/// text report when nothing could be priced (or the picture fails).
pub fn deliver(api: &dyn Api, chat_id: i64, scans: &Mutex<Scans>, scan: Scan, now: i64) {
    if scan.by_arrival().is_empty() {
        send_or_log(api.send(chat_id, &scan.html(), None), chat_id);
        return;
    }
    let view = View::default();
    let png = render::overview_png(&scan, &view);
    let key = scans.lock().unwrap().add(scan.clone(), now);
    let kb = main_keyboard(&scan, key, &view);
    if let Err(e) = api.send_photo_png(chat_id, &png, &overview_caption(&scan), Some(&kb)) {
        log::error!("sending the price picture to {chat_id} failed: {e:#}");
        let extras: Keyboard = vec![vec![
            ("🔢 All stays".to_string(), format!("qm:{key}")),
            ("📄 CSV".to_string(), format!("qx:{key}")),
        ]];
        send_or_log(api.send(chat_id, &scan.html(), Some(&extras)), chat_id);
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

/// What a price button asks the bot to do.
#[derive(Debug, PartialEq)]
pub enum Action {
    /// Show this toast (may be empty).
    Toast(String),
    /// Scan this listing again.
    Rescan(Job),
}

/// Handles the price buttons (`q…`).
pub fn on_button(
    api: &dyn Api,
    chat_id: i64,
    message_id: i64,
    scans: &Mutex<Scans>,
    data: &str,
) -> Action {
    let toast = |s: &str| Action::Toast(s.to_string());
    let mut parts = data.split(':');
    let op = parts.next().unwrap_or_default();
    let Some(key) = parts.next().and_then(|k| k.parse::<u32>().ok()) else {
        return toast("");
    };
    let Some(scan) = scans.lock().unwrap().get(key).cloned() else {
        return toast(EXPIRED);
    };
    let view = View {
        nights: parts
            .next()
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| *n > 0),
        day: parts
            .next()
            .and_then(|d| d.parse::<i64>().ok())
            .filter(|d| *d > 0),
    };
    let title = format!(
        "{} · {}",
        title_link(&scan),
        esc(&airbnb::flex_label(&scan.job.flex))
    );
    match op {
        "qv" => {
            let png = render::overview_png(&scan, &view);
            let kb = main_keyboard(&scan, key, &view);
            if let Err(e) =
                api.edit_media_png(chat_id, message_id, &png, &caption(&scan, &view), Some(&kb))
            {
                log::warn!("redrawing the price picture failed: {e:#}");
            }
            toast("")
        }
        "qc" => {
            let kb = calendar_keyboard(&scan, key, &view);
            if let Err(e) = api.edit_caption(chat_id, message_id, &caption(&scan, &view), Some(&kb))
            {
                log::warn!("showing the day picker failed: {e:#}");
            }
            toast("Pick a check-in day")
        }
        "qd" => match view.day {
            Some(d) => Action::Toast(day_toast(&scan, d, view.nights)),
            None => toast(""),
        },
        "qm" => {
            let caption = format!(
                "🔢 <b>All stays</b> · {title}\n€/night by check-in day (rows) × nights (columns) · ⭐ Value · 💰 Budget"
            );
            let png = render::matrix_png(&scan);
            send_picture(
                api,
                chat_id,
                &png,
                &format!("{}-all.png", file_stem(&scan)),
                &caption,
            );
            toast("Sending the table…")
        }
        "qx" => {
            let caption = format!(
                "📄 <b>All stays</b> · {title}\nEvery stay with its status, total, €/night and booking link."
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
            toast("Sending the CSV…")
        }
        "qs" => {
            let overview = render::overview_png(&scan, &view);
            let grid = render::matrix_png(&scan);
            let caption = share_caption(&scan);
            if let Err(e) = api.send_album_png(chat_id, &[&overview, &grid], &caption) {
                log::warn!("album refused, sending the picture alone: {e:#}");
                send_or_log(
                    api.send_photo_png(chat_id, &overview, &caption, None),
                    chat_id,
                );
            }
            toast("Sent — forward it to share")
        }
        "qr" => Action::Rescan(scan.job.clone()),
        _ => toast(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::tests::MockApi;
    use crate::prices::tests::sample_scan;

    fn day(s: &str) -> i64 {
        airbnb::day_number(s).unwrap()
    }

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
    fn compose_drops_list_lines_to_fit() {
        let head = vec!["head".to_string()];
        let list: Vec<String> = (0..400).map(|i| format!("line {i:03}")).collect();
        let tail = vec!["tail".to_string()];
        let s = compose(&head, &list, &tail, true);
        assert!(visible_len(&s) <= CAPTION_MAX);
        assert!(
            s.starts_with("head\n<blockquote expandable>line 000\n"),
            "{s}"
        );
        assert!(s.contains(" more</blockquote>\ntail"), "{s}");
        assert_eq!(compose(&head, &[], &[], false), "head");
        let huge = vec!["x".repeat(2000)];
        assert_eq!(compose(&huge, &list, &tail, false), "…");
    }

    #[test]
    fn keys_never_repeat() {
        let mut s = Scans::default();
        let scan = sample_scan();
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

    #[test]
    fn captions() {
        let scan = sample_scan();
        // Budget: 1 Dec × 5 nights €600; Value: 1 Dec × 7 nights €630*.
        let o = overview_caption(&scan);
        assert!(o.starts_with("💶 <b><a href=\"https://www.airbnb.es/rooms/42?adults=2&amp;children=0&amp;infants=0&amp;pets=0\">Sunny &lt;flat&gt;</a></b> · Dec 2026 · 5–7 nights · 2 adults\n"), "{o}");
        assert!(o.contains("⭐ <b>Value:</b> <a href=\"https://www.airbnb.es/rooms/42?check_in=2026-12-01&amp;check_out=2026-12-08"), "{o}");
        assert!(
            o.contains(">Tue 1 → Tue 8 Dec</a> · 7n · <b>€630*</b> (€90/n)"),
            "{o}"
        );
        assert!(o.contains("💰 <b>Budget:</b> "), "{o}");
        assert!(
            o.contains("<i>Value = Budget +€30 for 2 more nights (€15 each).</i>"),
            "{o}"
        );
        assert!(o.contains("<blockquote expandable>5n <a href="), "{o}");
        assert!(o.contains(">1–6 Dec</a> · €600 💰 (+2 dates)\n"), "{o}");
        assert!(
            o.contains(">1–8 Dec</a> · €630* <b>+€30</b> for 2 more nights ⭐</blockquote>"),
            "{o}"
        );
        assert!(
            o.ends_with("<i>* Fees/taxes may be missing — check the final price.</i>"),
            "{o}"
        );

        let l = length_caption(&scan, 5);
        assert!(l.starts_with("💶 <b>5 nights</b> · <a href="), "{l}");
        assert!(
            l.contains(">Tue 1 → Sun 6 Dec</a> · €600 (€120/n) ⭐\n"),
            "{l}"
        );
        assert!(
            l.contains(">Thu 3 → Tue 8 Dec</a> · €650 (€130/n) +€50\n"),
            "{l}"
        );
        assert!(!l.contains("vs 4n"), "{l}");
        let l = length_caption(&scan, 6);
        assert!(l.contains("No 6-night stay could be priced."), "{l}");
        let l = length_caption(&scan, 7);
        assert!(!l.contains("vs 6n"), "no 6n price: {l}");

        let d = day_caption(&scan, day("2026-12-01"), Some(7));
        assert!(
            d.starts_with("📅 <b>Check in Tue 1 Dec</b> · <a href="),
            "{d}"
        );
        assert!(d.contains("5n → <a href="), "{d}");
        assert!(d.contains(">Sun 6 Dec</a> · €600 (€120/n) 💰\n"), "{d}");
        assert!(d.contains("<b>7n → <a href="), "chosen length in bold: {d}");
        assert!(
            d.contains("€630* (€90/n) <b>+€30</b> for 2 more nights ⭐</b>"),
            "{d}"
        );
        assert!(d.contains("6+ nights: "), "{d}");
        let d = day_caption(&scan, day("2026-12-02"), None);
        assert!(d.contains("7n → Wed 9 Dec: not bookable (Airbnb)"), "{d}");
        let d = day_caption(&scan, day("2026-12-03"), None);
        assert!(d.contains("7n: the price could not be read"), "{d}");
        let d = day_caption(&scan, day("2026-12-04"), None);
        assert!(
            d.contains("5n: not checked") && d.contains("6n: not checked"),
            "{d}"
        );
        let d = day_caption(&scan, day("2026-12-21"), None);
        assert!(d.contains("Mon 21 Dec is booked"), "{d}");

        let s = share_caption(&scan);
        assert!(s.starts_with("🏠 <b><a href="), "{s}");
        assert!(s.contains("</a></b> · airbnb.es/rooms/42\n"), "{s}");
        assert!(
            s.contains(
                "<i>Dec 2026 · 5–7 nights · 2 adults · prices checked 30 Nov 2026, 19:52 UTC</i>"
            ),
            "{s}"
        );
        assert!(s.contains("<blockquote expandable>"), "{s}");

        // One stay that is both.
        let mut both = scan.clone();
        both.quotes.retain(|(_, n, _)| *n == 5);
        assert!(overview_caption(&both).contains("⭐💰 <b>Best:</b> "));
        assert!(overview_caption(&both).contains(" ⭐💰 (+2 dates)"));
        // All totals unconfirmed.
        let mut unsure = scan.clone();
        for q in &mut unsure.quotes {
            if let Quote::Total { exact, .. } = &mut q.2 {
                *exact = false;
            }
        }
        unsure.stopped = Some("stopped <early>".into());
        let o = overview_caption(&unsure);
        assert!(o.contains("⚠️ stopped &lt;early&gt;"), "{o}");
        assert!(o.contains("No quote confirmed fees/taxes"), "{o}");
    }

    #[test]
    fn toasts() {
        let scan = sample_scan();
        assert_eq!(
            day_toast(&scan, day("2026-12-21"), None),
            "Mon 21 Dec is booked"
        );
        let past = Scan {
            today: day("2026-12-05"),
            ..scan.clone()
        };
        assert_eq!(
            day_toast(&past, day("2026-12-01"), None),
            "Tue 1 Dec has passed"
        );
        assert!(day_toast(&scan, day("2026-12-04"), None).contains("not checked"));
        assert!(day_toast(&scan, day("2026-12-02"), Some(7)).contains("refuses 7-night stays"));
        assert!(day_toast(&scan, day("2026-12-03"), Some(7)).contains("could not be read"));
        assert_eq!(
            day_toast(&scan, day("2026-12-05"), None),
            "No 5–7-night stay can start on Sat 5 Dec"
        );
        let mut one = scan.clone();
        one.job.flex.max_nights = 5;
        assert_eq!(
            day_toast(&one, day("2026-12-05"), None),
            "No 5-night stay can start on Sat 5 Dec"
        );
    }

    #[test]
    fn keyboards() {
        let scan = sample_scan();
        let kb = main_keyboard(&scan, 9, &View::default());
        let labels: Vec<Vec<&str>> = kb
            .iter()
            .map(|r| r.iter().map(|(t, _)| t.as_str()).collect())
            .collect();
        assert_eq!(
            labels,
            vec![
                vec!["✓ Any", "5n", "7n"],
                vec!["📅 Check-in day", "🔢 All stays"],
                vec!["📤 Share", "📄 CSV", "🔄 Re-scan"],
            ]
        );
        assert_eq!(kb[0][1].1, "qv:9:5:0");
        assert_eq!(kb[1][0].1, "qc:9:0:0");
        assert_eq!(kb[2][0].1, "qs:9:0:0");
        let d1 = day("2026-12-01");
        let v = View {
            nights: Some(5),
            day: Some(d1),
        };
        let kb = main_keyboard(&scan, 9, &v);
        assert_eq!(kb[0][1].0, "✓ 5n");
        assert_eq!(kb[0][0].1, format!("qv:9:0:{d1}"));
        assert_eq!(kb[1][0].0, "📅 Other day");
        assert_eq!(kb[1][1], ("↩ Overview".to_string(), "qv:9:5:0".to_string()));
        for row in &kb {
            for (_, d) in row {
                assert!(d.len() <= 64, "{d}");
            }
        }

        // Day picker: weekday header, weeks with check-ins (1–3 and 10 Dec).
        let kb = calendar_keyboard(&scan, 9, &View::default());
        assert_eq!(kb[0][0].0, "Mon");
        assert_eq!(kb.len(), 1 + 2 + 1, "{kb:?}");
        let week1: Vec<&str> = kb[1].iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(week1, vec!["·", "⭐ 1", "2", "3", "·", "·", "·"]);
        assert_eq!(kb[1][0].1, "qn", "30 Nov is outside the month");
        assert_eq!(kb[1][1].1, format!("qv:9:0:{d1}"));
        assert_eq!(kb[1][4].1, format!("qd:9:0:{}", day("2026-12-04")));
        assert_eq!(kb[3][0], ("↩ Back".to_string(), "qv:9:0:0".to_string()));
        // One length: the cheapest day of it is starred; the chosen one ticked.
        let kb = calendar_keyboard(
            &scan,
            9,
            &View {
                nights: Some(5),
                day: Some(day("2026-12-02")),
            },
        );
        let week1: Vec<&str> = kb[1].iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(week1, vec!["·", "⭐ 1", "✓ 2", "3", "·", "·", "·"]);
        // Two months get titles.
        let mut two = scan.clone();
        two.job.flex.months.push((2027, 1));
        let kb = calendar_keyboard(&two, 9, &View::default());
        assert_eq!(kb[1][0].0, "December 2026");
    }

    #[test]
    fn buttons() {
        let api = MockApi::default();
        let scans = Mutex::new(Scans::default());
        let scan = sample_scan();
        deliver(&api, 7, &scans, scan.clone(), 5000);
        assert_eq!(api.uploads.lock().unwrap()[0].1, "photo");
        let press = |data: &str| on_button(&api, 7, 77, &scans, data);
        let toast = |s: &str| Action::Toast(s.to_string());

        assert_eq!(press("qv:5000:5:0"), toast(""));
        let (_, msg, size, cap) = api.media_edits.lock().unwrap().last().unwrap().clone();
        assert_eq!(msg, 77);
        assert!(size > 10_000);
        assert!(cap.starts_with("💶 <b>5 nights</b>"), "{cap}");
        assert_eq!(
            press(&format!("qv:5000:0:{}", day("2026-12-02"))),
            toast("")
        );
        assert!(
            api.media_edits
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .3
                .starts_with("📅 <b>Check in Wed 2 Dec")
        );
        assert_eq!(press("qv:5000:0:0"), toast(""));
        assert!(
            api.media_edits
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .3
                .starts_with("💶 <b><a")
        );

        assert_eq!(press("qc:5000:0:0"), toast("Pick a check-in day"));
        assert_eq!(api.captions.lock().unwrap().len(), 1);
        assert_eq!(api.keyboards.lock().unwrap().last().unwrap()[0][0].0, "Mon");
        assert_eq!(
            press(&format!("qd:5000:0:{}", day("2026-12-05"))),
            toast("No 5–7-night stay can start on Sat 5 Dec")
        );
        assert_eq!(press("qd:5000:0:0"), toast(""));
        assert_eq!(press("qm:5000"), toast("Sending the table…"));
        assert!(
            api.uploads
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .3
                .starts_with("🔢 <b>All stays</b>")
        );
        assert_eq!(press("qx:5000"), toast("Sending the CSV…"));
        assert_eq!(
            api.uploads.lock().unwrap().last().unwrap().1,
            "prices-42-2026-12.csv"
        );
        assert_eq!(press("qs:5000:0:0"), toast("Sent — forward it to share"));
        let (_, sizes, cap) = api.albums.lock().unwrap()[0].clone();
        assert_eq!(sizes.len(), 2);
        assert!(cap.starts_with("🏠 "), "{cap}");
        assert_eq!(press("qr:5000"), Action::Rescan(scan.job.clone()));
        assert_eq!(press("qz:5000"), toast(""));
        assert_eq!(press("qv:1:0:0"), toast(EXPIRED));
        assert_eq!(press("qn"), toast(""));

        // Telegram refusing pictures: the share falls back, the view logs.
        let bad = MockApi {
            fail_photos: true,
            ..MockApi::default()
        };
        let scans = Mutex::new(Scans::default());
        deliver(&bad, 7, &scans, scan.clone(), 6000);
        let sent = bad.sent.lock().unwrap().clone();
        assert!(sent[0].1.contains("Prices: Sunny"), "text report instead");
        assert_eq!(bad.keyboards.lock().unwrap()[0][0][0].1, "qm:6000");
        assert_eq!(on_button(&bad, 7, 1, &scans, "qv:6000:0:0"), toast(""));
        assert_eq!(
            on_button(&bad, 7, 1, &scans, "qs:6000:0:0"),
            toast("Sent — forward it to share")
        );
        // A tall table goes as a file.
        let mut long = scan.clone();
        long.job.flex.months = (1..=12).map(|m| (2027, m)).collect();
        long.planned = long.job.flex.days().into_iter().map(|d| (d, 5)).collect();
        let scans = Mutex::new(Scans::default());
        let key = scans.lock().unwrap().add(long, 1);
        let api = MockApi::default();
        on_button(&api, 7, 1, &scans, &format!("qm:{key}"));
        assert_eq!(
            api.uploads.lock().unwrap()[0].1,
            "prices-42-2027-01_2027-02_2027-03_2027-04_2027-05_2027-06_2027-07_2027-08_2027-09_2027-10_2027-11_2027-12-all.png"
        );
        // Nothing priced: the text report.
        let mut none = scan.clone();
        none.quotes.clear();
        let api = MockApi::default();
        deliver(&api, 7, &Mutex::new(Scans::default()), none, 1);
        assert!(api.uploads.lock().unwrap().is_empty());
        assert_eq!(api.sent.lock().unwrap().len(), 1);
    }
}
