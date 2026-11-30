//! `/prices`: live price quotes for every bookable stay of one listing in a
//! month, ranked like the user's scanner script: the cheapest arrivals for
//! each stay length, plus the cheapest total and the cheapest per night.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::airbnb::{self, Fetcher, Flex, Guests};
use crate::util::esc;

/// Quotes per scan at most: a whole month of 5–15-night stays (≤ 341)
/// fits. At ~2.5s per quote that is up to ~17 minutes.
pub const MAX_QUOTES: usize = 400;
/// Typical seconds per quote, for time estimates (request + pause).
pub const SECS_PER_QUOTE: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub enum Quote {
    /// Total in EUR; `exact` is false when fees or taxes may be missing.
    Total {
        eur: f64,
        exact: bool,
    },
    /// Airbnb says the stay can't be booked.
    Unavailable(String),
    Error(String),
}

/// One EUR amount in an English-locale price string: "€1,234.56", "€ 612",
/// "612 EUR". Other currencies and ambiguous strings are refused.
pub fn money(s: &str) -> Option<f64> {
    if !(s.contains('€') || s.to_uppercase().contains("EUR")) {
        return None;
    }
    if s.contains(['$', '£']) || ["USD", "GBP", "CAD", "AUD"].iter().any(|c| s.contains(c)) {
        return None;
    }
    let mut numbers = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let continues = !current.is_empty()
            && (c == ',' || c == '.')
            && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit());
        if c.is_ascii_digit() || continues {
            current.push(c);
        } else if !current.is_empty() {
            numbers.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        numbers.push(current);
    }
    let [n] = numbers.as_slice() else {
        return None;
    };
    // Decimals: at most two digits after the last '.'.
    if let Some((_, frac)) = n.rsplit_once('.')
        && frac.len() > 2
    {
        return None;
    }
    let v: f64 = n.replace(',', "").parse().ok()?;
    (v > 0.0).then_some(v)
}

/// "Total", "Grand total", "Total (EUR)", "Total price", "Total before taxes"…
fn is_total_label(label: &str) -> bool {
    let l = label.trim().to_lowercase();
    let l = l.strip_prefix("grand ").unwrap_or(&l);
    let Some(rest) = l.strip_prefix("total") else {
        return false;
    };
    let rest = rest.trim();
    rest.is_empty()
        || (rest.starts_with('(') && rest.ends_with(')'))
        || ["price", "including taxes", "before taxes", "after taxes"].contains(&rest)
}

/// All (label, price string) pairs anywhere in the response.
fn labelled_prices(v: &Value, out: &mut Vec<(String, String)>) {
    match v {
        Value::Object(map) => {
            for label in ["description", "title", "label"] {
                if let Some(l) = map.get(label).and_then(Value::as_str) {
                    for key in ["priceString", "price", "amountFormatted", "formattedAmount"] {
                        if let Some(p) = map.get(key).and_then(Value::as_str) {
                            out.push((l.to_string(), p.to_string()));
                        }
                    }
                }
            }
            for child in map.values() {
                labelled_prices(child, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|c| labelled_prices(c, out)),
        _ => {}
    }
}

/// Reads the total of a `nights`-night stay from a StaysPdpSections
/// response, with the same rules as the scanner script.
pub fn parse_quote(json: &Value, nights: u32) -> Quote {
    let sections = json
        .pointer("/data/presentation/stayProductDetailPage/sections/sections")
        .and_then(Value::as_array);
    let sidebar = sections
        .into_iter()
        .flatten()
        .find(|s| s.get("sectionId").and_then(Value::as_str) == Some("BOOK_IT_SIDEBAR"))
        .and_then(|s| s.get("section"));
    let Some(sidebar) = sidebar else {
        return Quote::Error("no price box in the response".into());
    };
    if let Some(msg) = sidebar
        .get("localizedUnavailabilityMessage")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
    {
        return Quote::Unavailable(msg.trim().to_string());
    }
    let price = sidebar
        .get("structuredDisplayPrice")
        .unwrap_or(&Value::Null);
    let line = |k: &str| {
        price
            .pointer(&format!("/primaryLine/{k}"))
            .and_then(Value::as_str)
    };
    let details: Vec<(String, String)> = price
        .pointer("/explanationData/priceDetails")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| d.get("items").and_then(Value::as_array))
        .flatten()
        .filter_map(|i| {
            Some((
                i.get("description")?.as_str()?.to_string(),
                i.get("priceString")?.as_str()?.to_string(),
            ))
        })
        .collect();

    // 1. An explicitly labelled total, anywhere.
    let mut labelled = details.clone();
    labelled_prices(json, &mut labelled);
    for (label, value) in &labelled {
        if is_total_label(label)
            && let Some(eur) = money(value)
        {
            let exact = !label.to_lowercase().contains("before taxes");
            return Quote::Total { eur, exact };
        }
    }
    // 2. The headline price, if it is the stay's total.
    let q = line("qualifier").unwrap_or("").to_lowercase();
    let per_night = ["per night", "/night", "avg", "average"]
        .iter()
        .any(|p| q.contains(p));
    let for_stay = q.trim() == "total"
        || q.contains(&format!("{nights} nights"))
        || (nights == 1 && q.contains("1 night"));
    if for_stay && !per_night {
        for key in ["discountedPrice", "price", "originalPrice"] {
            if let Some(eur) = line(key).and_then(money) {
                return Quote::Total { eur, exact: false };
            }
        }
    }
    // 3. A single "N nights x €X" line for exactly this stay.
    if let [(label, value)] = details.as_slice() {
        let l = label.to_lowercase();
        let n = l
            .split_whitespace()
            .next()
            .and_then(|n| n.parse::<u32>().ok());
        if n == Some(nights)
            && l.contains("night")
            && (l.contains(" x ") || l.contains(" × "))
            && let Some(eur) = money(value)
        {
            return Quote::Total { eur, exact: false };
        }
    }
    Quote::Error("no unambiguous EUR total in the price box".into())
}

/// What to scan: one listing, its months and stay lengths, who travels.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub host: String,
    pub listing: u64,
    pub flex: Flex,
    pub guests: Guests,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scan {
    pub job: Job,
    pub name: Option<String>,
    /// Stays worth quoting (the calendar allows them, or all if unknown).
    pub candidates: usize,
    /// (check-in day, nights, quote) for the stays quoted.
    pub quotes: Vec<(i64, u32, Quote)>,
    /// Why the scan ended early, if it did.
    pub stopped: Option<String>,
    /// The calendar couldn't be read, so every stay was tried.
    pub unfiltered: bool,
    /// The stays that were to be quoted (calendar-approved), in order.
    pub planned: Vec<(i64, u32)>,
    /// Per night of the months: free in the calendar? (empty if unknown)
    pub nights: BTreeMap<i64, bool>,
    /// The day the scan ran (earlier check-ins are not offered).
    pub today: i64,
    /// When the prices were read (unix seconds).
    pub at: i64,
}

/// The cheapest stay of one length.
#[derive(Debug, Clone, PartialEq)]
pub struct Best {
    pub nights: u32,
    pub total: f64,
    /// Every arrival with that total, sorted.
    pub days: Vec<i64>,
    pub exact: bool,
}

/// What one (check-in, nights) cell of the grid shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cell {
    /// Quoted: average per night and whether fees/taxes are certain.
    Price {
        per_night: f64,
        exact: bool,
    },
    /// The calendar rules the stay out (booked night, check-in rules…).
    Booked,
    /// The calendar allowed it but Airbnb's booking box said no.
    Refused,
    Error,
    /// Allowed but not quoted (scan stopped or capped).
    Unchecked,
    /// The stay would leave the months, or check in before today.
    Outside,
}
impl Job {
    /// Every (check-in, nights) of the job, from `today` on, entirely
    /// within the months.
    fn all_stays(&self, today: i64) -> Vec<(i64, u32)> {
        let mut out = Vec::new();
        for d in self.flex.days() {
            if d < today {
                continue;
            }
            for n in self.flex.min_nights..=self.flex.max_nights {
                if self.flex.contains_nights(d, d + n as i64) {
                    out.push((d, n));
                }
            }
        }
        out
    }
}

/// Runs a scan: calendar filter, then one quote per stay (paced by the
/// fetcher's delay), stopping early when Airbnb pushes back. `on_plan` gets
/// the number of stays to quote once the calendar has been read.
pub fn run(
    fetcher: &Fetcher,
    job: &Job,
    today: i64,
    max_quotes: usize,
    on_plan: &mut dyn FnMut(usize),
) -> Scan {
    let name = fetcher.listing_page(&job.host, job.listing).ok().flatten();
    let search_like = format!("https://{}/s/x/homes", job.host);
    let (stays, nights, unfiltered) =
        match fetcher.calendar_view(&search_like, job.listing, &job.flex, today) {
            Ok((s, n)) => (s, n, false),
            Err(e) => {
                log::warn!("prices: calendar for {} unavailable: {e}", job.listing);
                (job.all_stays(today), BTreeMap::new(), true)
            }
        };
    on_plan(stays.len().min(max_quotes));
    let mut quotes = Vec::new();
    let mut stopped = None;
    let mut failures = 0;
    for (i, &(d, n)) in stays.iter().enumerate() {
        if i >= max_quotes {
            stopped = Some(format!(
                "stopped after {max_quotes} quotes; narrow the month or the lengths for the rest"
            ));
            break;
        }
        if i > 0 {
            fetcher.pause();
        }
        let stay = (airbnb::date_string(d), airbnb::date_string(d + n as i64));
        let quote = match fetcher.quote(&job.host, job.listing, &stay, &job.guests) {
            Ok(json) => {
                failures = 0;
                parse_quote(&json, n)
            }
            Err(e) => {
                failures += 1;
                Quote::Error(format!("{e:#}"))
            }
        };
        let blocked =
            matches!(&quote, Quote::Error(e) if e.contains("HTTP 403") || e.contains("HTTP 429"));
        let message = match &quote {
            Quote::Error(e) => Some(e.clone()),
            _ => None,
        };
        quotes.push((d, n, quote));
        if blocked || failures >= 3 {
            stopped = Some(format!("stopped early: {}", message.unwrap_or_default()));
            break;
        }
    }
    Scan {
        job: job.clone(),
        name,
        candidates: stays.len(),
        quotes,
        stopped,
        unfiltered,
        planned: stays,
        nights,
        today,
        at: crate::util::now_ts(),
    }
}

/// "Mon".."Sun" for a day number.
pub fn weekday(d: i64) -> &'static str {
    ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][(d + 3).rem_euclid(7) as usize]
}

/// "Sun 13 Dec".
pub fn day_label(d: i64) -> String {
    let (_, m, dd) = airbnb::parse_date(&airbnb::date_string(d)).expect("valid");
    format!("{} {dd} {}", weekday(d), MONTHS[m as usize - 1])
}

/// "3, 10–12" for check-in days (sorted) of one month, or with month names
/// across months.
fn days_label(days: &[i64]) -> String {
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for &d in days {
        match spans.last_mut() {
            Some(last) if last.1 + 1 == d => last.1 = d,
            _ => spans.push((d, d)),
        }
    }
    let day = |d: i64| {
        let s = airbnb::date_string(d);
        let (_, m, dd) = airbnb::parse_date(&s).expect("valid");
        (m, dd)
    };
    let months: std::collections::BTreeSet<u32> = days.iter().map(|&d| day(d).0).collect();
    let fmt = |d: i64| {
        let (m, dd) = day(d);
        if months.len() > 1 {
            format!("{dd} {}", MONTHS[m as usize - 1])
        } else {
            dd.to_string()
        }
    };
    spans
        .iter()
        .map(|&(a, b)| {
            if a == b {
                fmt(a)
            } else {
                format!("{}–{}", fmt(a), fmt(b))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn eur(v: f64) -> String {
    let whole = v.round() as i64;
    let digits = whole.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("€{out}")
}

impl Scan {
    /// Priced stays: (check-in, nights, total, exact).
    fn priced(&self) -> Vec<(i64, u32, f64, bool)> {
        self.quotes
            .iter()
            .filter_map(|(d, n, q)| match q {
                Quote::Total { eur, exact } => Some((*d, *n, *eur, *exact)),
                _ => None,
            })
            .collect()
    }

    /// Cheapest total per stay length, with every equally cheap arrival
    /// (sorted) and whether all those totals are certain.
    pub fn best_per_length(&self) -> Vec<Best> {
        let mut by_n: BTreeMap<u32, Best> = BTreeMap::new();
        for (d, n, total, exact) in self.priced() {
            let e = by_n.entry(n).or_insert(Best {
                nights: n,
                total: f64::INFINITY,
                days: vec![],
                exact: true,
            });
            if total < e.total - 0.005 {
                (e.total, e.days, e.exact) = (total, vec![d], exact);
            } else if (total - e.total).abs() <= 0.005 {
                e.days.push(d);
                e.exact &= exact;
            }
        }
        by_n.into_values()
            .map(|mut b| {
                b.days.sort();
                b
            })
            .collect()
    }

    /// The stay with the lowest total ("budget"): (check-in, nights, total, exact).
    pub fn budget(&self) -> Option<(i64, u32, f64, bool)> {
        self.priced()
            .into_iter()
            .min_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)))
    }

    /// The stay with the lowest €/night ("value").
    pub fn value(&self) -> Option<(i64, u32, f64, bool)> {
        self.priced().into_iter().min_by(|a, b| {
            (a.2 / a.1 as f64)
                .total_cmp(&(b.2 / b.1 as f64))
                .then(a.0.cmp(&b.0))
        })
    }

    fn count(&self, f: impl Fn(&Quote) -> bool) -> usize {
        self.quotes.iter().filter(|(_, _, q)| f(q)).count()
    }

    /// The listing page without dates (guests kept).
    pub fn listing_link(&self) -> String {
        let link = self.link(self.today, 1);
        let (base, query) = link.split_once('?').unwrap_or((&link, ""));
        let rest: Vec<&str> = query
            .split('&')
            .filter(|p| !p.starts_with("check_in=") && !p.starts_with("check_out="))
            .collect();
        format!("{base}?{}", rest.join("&"))
    }

    /// The booking link for checking in on `d` for `n` nights.
    pub fn link(&self, d: i64, n: u32) -> String {
        let stay = (airbnb::date_string(d), airbnb::date_string(d + n as i64));
        self.job
            .guests
            .booking_url(&self.job.host, self.job.listing, &stay)
    }

    /// What the grid shows for checking in on `d` for `n` nights.
    pub fn cell(&self, d: i64, n: u32) -> Cell {
        if d < self.today || !self.job.flex.contains_nights(d, d + n as i64) {
            return Cell::Outside;
        }
        match self.quotes.iter().find(|(qd, qn, _)| *qd == d && *qn == n) {
            Some((_, _, Quote::Total { eur, exact })) => Cell::Price {
                per_night: eur / n as f64,
                exact: *exact,
            },
            Some((_, _, Quote::Unavailable(_))) => Cell::Refused,
            Some((_, _, Quote::Error(_))) => Cell::Error,
            None if self.planned.contains(&(d, n)) => Cell::Unchecked,
            None => Cell::Booked,
        }
    }

    /// For each check-in day with a price: the cheapest per-night stay
    /// (per night, nights, exact).
    pub fn by_arrival(&self) -> BTreeMap<i64, (f64, u32, bool)> {
        let mut out: BTreeMap<i64, (f64, u32, bool)> = BTreeMap::new();
        for (d, n, total, exact) in self.priced() {
            let avg = total / n as f64;
            match out.get(&d) {
                Some(&(best, _, _)) if best <= avg + 0.005 => {}
                _ => {
                    out.insert(d, (avg, n, exact));
                }
            }
        }
        out
    }

    /// For each night: the lowest per-night average of a priced stay that
    /// includes it (the script's "best stay avg").
    pub fn best_cover(&self) -> BTreeMap<i64, f64> {
        let mut out: BTreeMap<i64, f64> = BTreeMap::new();
        for (d, n, total, _) in self.priced() {
            let avg = total / n as f64;
            for night in d..d + n as i64 {
                let e = out.entry(night).or_insert(f64::INFINITY);
                *e = e.min(avg);
            }
        }
        out
    }

    /// Every stay of the grid as CSV, like the scanner script's.
    pub fn csv(&self) -> String {
        let mut out = String::from(
            "check_in,check_out,nights,status,total_eur,average_eur,price_basis,url\n",
        );
        for d in self.job.flex.days() {
            for n in self.job.flex.min_nights..=self.job.flex.max_nights {
                let cell = self.cell(d, n);
                if cell == Cell::Outside {
                    continue;
                }
                let stay = (airbnb::date_string(d), airbnb::date_string(d + n as i64));
                let quote = self.quotes.iter().find(|(qd, qn, _)| *qd == d && *qn == n);
                let (status, total, avg, basis) = match quote.map(|q| &q.2) {
                    Some(Quote::Total { eur, exact }) => (
                        "ok",
                        format!("{eur:.2}"),
                        format!("{:.2}", eur / n as f64),
                        if *exact {
                            "total"
                        } else {
                            "fees/taxes unconfirmed"
                        },
                    ),
                    Some(Quote::Unavailable(_)) => {
                        ("unavailable", String::new(), String::new(), "")
                    }
                    Some(Quote::Error(_)) => ("error", String::new(), String::new(), ""),
                    None if cell == Cell::Unchecked => {
                        ("unchecked", String::new(), String::new(), "")
                    }
                    None => ("excluded", String::new(), String::new(), ""),
                };
                out.push_str(&format!(
                    "{},{},{n},{status},{total},{avg},{basis},{}\n",
                    stay.0,
                    stay.1,
                    self.link(d, n)
                ));
            }
        }
        out
    }

    /// Caption for one check-in day: every length with its price and link.
    pub fn day_html(&self, d: i64) -> String {
        let mut out = format!("📅 <b>Check in {}</b>\n", esc(&day_label(d)));
        let mut any = false;
        for n in self.job.flex.min_nights..=self.job.flex.max_nights {
            let out_day = day_label(d + n as i64);
            let line = match self.cell(d, n) {
                Cell::Price { per_night, exact } => {
                    any = true;
                    format!(
                        "• {n}n → {} — <a href=\"{}\"><b>{}{}</b></a> ({}/night)",
                        esc(&out_day),
                        esc(&self.link(d, n)),
                        eur(per_night * n as f64),
                        if exact { "" } else { "*" },
                        eur(per_night)
                    )
                }
                Cell::Refused => format!("• {n}n → {} — not bookable (Airbnb)", esc(&out_day)),
                Cell::Booked => format!("• {n}n — booked"),
                Cell::Error => format!("• {n}n — error"),
                Cell::Unchecked => format!("• {n}n — not checked"),
                Cell::Outside => continue,
            };
            out.push_str(&line);
            out.push('\n');
        }
        match self.nights.get(&d) {
            _ if any => {}
            Some(false) => out.push_str("The night of this day is booked.\n"),
            _ => out.push_str("No stay can start this day.\n"),
        }
        out
    }

    /// The Telegram report.
    pub fn html(&self) -> String {
        let title = self
            .name
            .clone()
            .unwrap_or_else(|| format!("listing {}", self.job.listing));
        let mut out = format!(
            "💶 <b>Prices: {}</b>\n📅 {} · {}\n",
            esc(&title),
            esc(&airbnb::flex_label(&self.job.flex)),
            esc(&self.job.guests.label())
        );
        let errors = self.count(|q| matches!(q, Quote::Error(_)));
        let unavailable = self.count(|q| matches!(q, Quote::Unavailable(_)));
        out.push_str(&format!(
            "Quoted {} of {} possible stays{}{}{}\n",
            self.quotes.len(),
            self.candidates,
            if unavailable > 0 {
                format!(" · {unavailable} not bookable")
            } else {
                String::new()
            },
            if errors > 0 {
                format!(" · {errors} errors")
            } else {
                String::new()
            },
            if self.unfiltered {
                " (calendar unavailable, tried every date)"
            } else {
                ""
            }
        ));
        if let Some(why) = &self.stopped {
            out.push_str(&format!("⚠️ {}\n", esc(why)));
        }
        let priced = self.priced();
        if priced.is_empty() {
            out.push_str(if self.candidates == 0 {
                "\nNo bookable stay of these lengths in this period."
            } else {
                "\nNo prices could be read."
            });
            if let Some((_, _, Quote::Error(e))) = self
                .quotes
                .iter()
                .rev()
                .find(|(_, _, q)| matches!(q, Quote::Error(_)))
            {
                out.push_str(&format!("\nLast error: {}", esc(e)));
            }
            return out;
        }

        let budget = self.budget().expect("non-empty");
        let value = self.value().expect("non-empty");
        let mark = |exact: bool| if exact { "" } else { "*" };
        out.push_str("\n<b>Best dates per length</b> (arrival days):\n");
        for Best {
            nights: n,
            total,
            days,
            exact,
        } in self.best_per_length()
        {
            let tag = if (total - budget.2).abs() <= 0.005 && n == budget.1 {
                " 💰"
            } else if n == value.1 && (total - value.2).abs() <= 0.005 {
                " 💚"
            } else {
                ""
            };
            out.push_str(&format!(
                "• {n}n <a href=\"{}\">{}</a> — <b>{}{}</b> ({}/night){tag}\n",
                esc(&self.link(days[0], n)),
                esc(&days_label(&days)),
                eur(total),
                mark(exact),
                eur(total / n as f64),
            ));
        }
        let when = |d: i64, n: u32| {
            airbnb::stay_label(&(airbnb::date_string(d), airbnb::date_string(d + n as i64)))
        };
        out.push_str(&format!(
            "\n💰 Cheapest total: <a href=\"{}\">{}</a> — {}{}\n",
            esc(&self.link(budget.0, budget.1)),
            esc(&when(budget.0, budget.1)),
            eur(budget.2),
            mark(budget.3)
        ));
        out.push_str(&format!(
            "💚 Cheapest per night: <a href=\"{}\">{}</a> — {}/night{}\n",
            esc(&self.link(value.0, value.1)),
            esc(&when(value.0, value.1)),
            eur(value.2 / value.1 as f64),
            mark(value.3)
        ));
        if priced.iter().any(|p| !p.3) {
            out.push_str("\n* fees or taxes may be missing; check the final price on Airbnb.");
        }
        out
    }
}

/// What to scan, from a `/prices` argument list: `<link or id> [month]
/// [min] [max]`. The month is `2026-12` or `december` (`dec`); without one,
/// the link's check-in month, else this month (next month after the 20th).
pub fn job_from_args(args: &[&str], today: i64) -> Result<Job, String> {
    let usage = "Usage: /prices <i>listing link or id</i> [<i>month</i>] [<i>min nights</i>] [<i>max nights</i>], \
                 e.g. /prices https://www.airbnb.es/rooms/123?adults=2 2026-12 5 15";
    let Some(first) = args.first() else {
        return Err(usage.into());
    };
    let (host, listing, link) = if let Ok(id) = first.parse::<u64>() {
        ("www.airbnb.com".to_string(), id, None)
    } else {
        let u = url::Url::parse(first).map_err(|_| usage.to_string())?;
        let id = u
            .path_segments()
            .and_then(|mut s| (s.next() == Some("rooms")).then(|| s.next()).flatten())
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|_| airbnb::is_airbnb_host(&u))
            .ok_or_else(|| "That's not an Airbnb listing link (…/rooms/123…).".to_string())?;
        (
            u.host_str().unwrap_or("www.airbnb.com").to_string(),
            id,
            Some(first.to_string()),
        )
    };
    let mut rest = &args[1..];
    let (ty, tm, td) = airbnb::parse_date(&airbnb::date_string(today)).expect("valid");
    let next_of = |m: u32| if m >= tm { (ty, m) } else { (ty + 1, m) };
    let month = match rest.first().and_then(|m| parse_month(m, ty)) {
        Some(Some(ym)) => {
            rest = &rest[1..];
            ym
        }
        Some(None) => return Err(format!("Unknown month “{}”.", esc(rest[0]))),
        None => {
            let from_link = link.as_deref().and_then(|l| {
                let u = url::Url::parse(l).ok()?;
                let v = u
                    .query_pairs()
                    .find(|(k, _)| k == "check_in" || k == "checkin")?
                    .1;
                let (y, m, _) = airbnb::parse_date(&v)?;
                Some((y, m))
            });
            from_link.unwrap_or_else(|| {
                if td > 20 {
                    next_of(if tm == 12 { 1 } else { tm + 1 })
                } else {
                    (ty, tm)
                }
            })
        }
    };
    let month = match month {
        (0, m) => next_of(m),
        ym => ym,
    };
    let nums: Vec<u32> = rest
        .iter()
        .map(|s| s.parse::<u32>().map_err(|_| usage.to_string()))
        .collect::<Result<_, _>>()?;
    let (min, max) = match nums.as_slice() {
        [] => (5, 15),
        [n] => (*n, *n),
        [a, b] => (*a, *b),
        _ => return Err(usage.into()),
    };
    if !(1..=31).contains(&min) || !(min..=31).contains(&max) {
        return Err("Nights must be 1–31, min ≤ max.".into());
    }
    Ok(Job {
        host,
        listing,
        flex: Flex {
            months: vec![month],
            min_nights: min,
            max_nights: max,
        },
        guests: Guests::from_url(link.as_deref().unwrap_or("")),
    })
}

/// `Some(Some((y, m)))` for a month argument, `Some(None)` if it looks like
/// a month but isn't one, `None` if it is not a month at all (a number of
/// nights). A month without a year comes back as year 0.
fn parse_month(s: &str, _year: i64) -> Option<Option<(i64, u32)>> {
    const NAMES: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    if let Some((y, m)) = s.split_once('-') {
        let y: i64 = y.parse().ok()?;
        let m: u32 = m.parse().ok()?;
        return Some(((2000..=2100).contains(&y) && (1..=12).contains(&m)).then_some((y, m)));
    }
    if s.chars().all(|c| c.is_ascii_alphabetic()) {
        let l = s.to_lowercase();
        let found = NAMES
            .iter()
            .position(|n| l.len() >= 3 && n.starts_with(&l))
            .map(|i| (0, i as u32 + 1));
        return Some(found);
    }
    None
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A small December scan: quotes for 1–3 and 10 Dec, two stays left
    /// unchecked, nights from 20 Dec booked.
    pub fn sample_scan() -> Scan {
        let q = |eur: f64, exact: bool| Quote::Total { eur, exact };
        let quotes = vec![
            (day("2026-12-01"), 5, q(600.0, true)),
            (day("2026-12-02"), 5, q(600.0, true)),
            (day("2026-12-03"), 5, q(650.0, true)),
            (day("2026-12-10"), 5, q(600.0, true)),
            (day("2026-12-01"), 7, q(630.0, false)),
            (day("2026-12-02"), 7, Quote::Unavailable("no".into())),
            (day("2026-12-03"), 7, Quote::Error("HTTP 500".into())),
        ];
        let mut planned: Vec<(i64, u32)> = quotes.iter().map(|(d, n, _)| (*d, *n)).collect();
        planned.extend([(day("2026-12-04"), 5), (day("2026-12-04"), 6)]);
        let nights = job()
            .flex
            .days()
            .into_iter()
            .map(|d| (d, d < day("2026-12-20")))
            .collect();
        Scan {
            job: job(),
            name: Some("Sunny <flat>".into()),
            candidates: 9,
            quotes,
            stopped: None,
            unfiltered: false,
            planned,
            nights,
            today: day("2026-11-30"),
            at: 1_796_068_320,
        }
    }

    fn day(s: &str) -> i64 {
        airbnb::day_number(s).unwrap()
    }

    #[test]
    fn money_parsing() {
        assert_eq!(money("€1,234.56"), Some(1234.56));
        assert_eq!(money("€ 612"), Some(612.0));
        assert_eq!(money("612 EUR"), Some(612.0));
        assert_eq!(money("€612.00 total"), Some(612.0));
        for bad in [
            "$612",
            "612",
            "€0",
            "€1.234",
            "€12 – €15",
            "€",
            "£5 €5",
            "€5 USD",
        ] {
            assert_eq!(money(bad), None, "{bad}");
        }
    }

    #[test]
    fn total_labels() {
        for ok in [
            "Total",
            " total ",
            "Grand total",
            "Total (EUR)",
            "Total price",
            "Total before taxes",
            "Total including taxes",
        ] {
            assert!(is_total_label(ok), "{ok}");
        }
        for no in ["Subtotal", "Total nights", "Cleaning fee", "totally"] {
            assert!(!is_total_label(no), "{no}");
        }
    }

    fn response(section: Value) -> Value {
        serde_json::json!({"data": {"presentation": {"stayProductDetailPage": {"sections": {
            "sections": [{"sectionId": "BOOK_IT_NAV"}, {"sectionId": "BOOK_IT_SIDEBAR", "section": section}],
            "metadata": {"bookingPrefetchData": {"barPrice": {"explanationData": {"priceGroups": []}}}}
        }}}}})
    }

    fn sidebar(primary: Value, items: Value) -> Value {
        serde_json::json!({"structuredDisplayPrice": {"primaryLine": primary,
            "explanationData": {"priceDetails": [{"items": items}]}}})
    }

    #[test]
    fn reads_the_stay_total() {
        // 1. An explicit total line wins, even inside other groups.
        let r = response(sidebar(
            serde_json::json!({"price": "€700", "qualifier": "for 5 nights"}),
            serde_json::json!([{"description": "5 nights x €120.00", "priceString": "€600.00"},
                               {"description": "Total", "priceString": "€745.20"}]),
        ));
        assert_eq!(
            parse_quote(&r, 5),
            Quote::Total {
                eur: 745.2,
                exact: true
            }
        );
        let r = response(sidebar(
            serde_json::json!({}),
            serde_json::json!([{"description": "Total before taxes", "priceString": "€700"}]),
        ));
        assert_eq!(
            parse_quote(&r, 5),
            Quote::Total {
                eur: 700.0,
                exact: false
            }
        );
        // Labelled totals elsewhere in the response count too.
        let mut r = response(sidebar(serde_json::json!({}), serde_json::json!([])));
        r["data"]["presentation"]["stayProductDetailPage"]["sections"]["metadata"]["bookingPrefetchData"]
            ["barPrice"]["explanationData"]["priceGroups"] =
            serde_json::json!([{"items": [{"description": "Total (EUR)", "priceString": "€812"}]}]);
        assert_eq!(
            parse_quote(&r, 5),
            Quote::Total {
                eur: 812.0,
                exact: true
            }
        );

        // 2. A headline price for the whole stay (discount first).
        let r = response(sidebar(
            serde_json::json!({"discountedPrice": "€650", "originalPrice": "€700", "qualifier": "for 5 nights"}),
            serde_json::json!([]),
        ));
        assert_eq!(
            parse_quote(&r, 5),
            Quote::Total {
                eur: 650.0,
                exact: false
            }
        );
        let r = response(sidebar(
            serde_json::json!({"price": "€90", "qualifier": "total"}),
            serde_json::json!([]),
        ));
        assert_eq!(
            parse_quote(&r, 1),
            Quote::Total {
                eur: 90.0,
                exact: false
            }
        );
        // …but not a nightly price, or a total for another length.
        let r = response(sidebar(
            serde_json::json!({"price": "€120", "qualifier": "per night"}),
            serde_json::json!([]),
        ));
        assert!(matches!(parse_quote(&r, 5), Quote::Error(_)));
        let r = response(sidebar(
            serde_json::json!({"price": "€700", "qualifier": "for 6 nights"}),
            serde_json::json!([]),
        ));
        assert!(matches!(parse_quote(&r, 5), Quote::Error(_)));

        // 3. A lone "N nights x €X" line for exactly this stay.
        let r = response(sidebar(
            serde_json::json!({"price": "€120", "qualifier": "night"}),
            serde_json::json!([{"description": "5 nights x €120.00", "priceString": "€600.00"}]),
        ));
        assert_eq!(
            parse_quote(&r, 5),
            Quote::Total {
                eur: 600.0,
                exact: false
            }
        );
        assert!(matches!(parse_quote(&r, 6), Quote::Error(_)));

        // Not bookable, and junk.
        let r = response(
            serde_json::json!({"localizedUnavailabilityMessage": " Those dates are not available "}),
        );
        assert_eq!(
            parse_quote(&r, 5),
            Quote::Unavailable("Those dates are not available".into())
        );
        assert!(matches!(
            parse_quote(&serde_json::json!({}), 5),
            Quote::Error(_)
        ));
    }

    #[test]
    fn arguments() {
        let today = day("2026-11-30");
        let j = job_from_args(
            &["https://www.airbnb.es/rooms/123?adults=4&children=1&check_in=2027-02-03"],
            today,
        )
        .unwrap();
        assert_eq!(j.host, "www.airbnb.es");
        assert_eq!(j.listing, 123);
        assert_eq!(j.flex.months, vec![(2027, 2)], "the link's check-in month");
        assert_eq!((j.flex.min_nights, j.flex.max_nights), (5, 15));
        assert_eq!(j.guests.label(), "4 adults, 1 child");

        // After the 20th the default is next month; before, this month.
        assert_eq!(
            job_from_args(&["123"], today).unwrap().flex.months,
            vec![(2026, 12)]
        );
        assert_eq!(
            job_from_args(&["123"], day("2026-12-10"))
                .unwrap()
                .flex
                .months,
            vec![(2026, 12)]
        );
        assert_eq!(
            job_from_args(&["123"], day("2026-12-25"))
                .unwrap()
                .flex
                .months,
            vec![(2027, 1)]
        );
        let j = job_from_args(&["123", "2027-03", "7"], today).unwrap();
        assert_eq!(
            (j.flex.months.clone(), j.flex.min_nights, j.flex.max_nights),
            (vec![(2027, 3)], 7, 7)
        );
        assert_eq!(j.host, "www.airbnb.com");
        let j = job_from_args(&["123", "dec", "4", "6"], today).unwrap();
        assert_eq!(
            (j.flex.months.clone(), j.flex.min_nights, j.flex.max_nights),
            (vec![(2026, 12)], 4, 6)
        );
        let j = job_from_args(&["123", "January"], today).unwrap();
        assert_eq!(j.flex.months, vec![(2027, 1)], "next January");
        let j = job_from_args(&["123", "3", "5"], today).unwrap();
        assert_eq!(
            (j.flex.min_nights, j.flex.max_nights),
            (3, 5),
            "numbers are nights"
        );

        for (args, err) in [
            (vec![], "Usage"),
            (vec!["hello"], "Usage"),
            (
                vec!["https://www.airbnb.com/s/Rome/homes"],
                "not an Airbnb listing",
            ),
            (vec!["https://example.com/rooms/1"], "not an Airbnb listing"),
            (vec!["1", "smarch"], "Unknown month"),
            (vec!["1", "2026-13"], "Unknown month"),
            (vec!["1", "9", "5"], "Nights must be"),
            (vec!["1", "0"], "Nights must be"),
            (vec!["1", "5", "40"], "Nights must be"),
            (vec!["1", "5", "6", "7"], "Usage"),
            (vec!["1", "5", "x"], "Usage"),
        ] {
            let e = job_from_args(&args, today).unwrap_err();
            assert!(e.contains(err), "{args:?} → {e}");
        }
    }

    fn job() -> Job {
        Job {
            host: "www.airbnb.es".into(),
            listing: 42,
            flex: Flex {
                months: vec![(2026, 12)],
                min_nights: 5,
                max_nights: 7,
            },
            guests: Guests::from_url("https://x/?adults=2"),
        }
    }

    #[test]
    fn report() {
        let scan = sample_scan();
        let h = scan.html();
        assert!(
            h.starts_with(
                "💶 <b>Prices: Sunny &lt;flat&gt;</b>\n📅 Dec 2026 · 5–7 nights · 2 adults\n"
            ),
            "{h}"
        );
        assert!(
            h.contains("Quoted 7 of 9 possible stays · 1 not bookable · 1 errors"),
            "{h}"
        );
        // Every equally cheap arrival is listed; links open the first one.
        assert!(
            h.contains(">1–2, 10</a> — <b>€600</b> (€120/night) 💰"),
            "{h}"
        );
        assert!(
            h.contains("check_in=2026-12-01&amp;check_out=2026-12-06&amp;adults=2"),
            "{h}"
        );
        assert!(h.contains("• 7n <a href="), "{h}");
        assert!(h.contains("<b>€630*</b> (€90/night) 💚"), "{h}");
        assert!(h.contains("💰 Cheapest total: <a href="), "{h}");
        assert!(h.contains(">1–6 Dec 2026 · 5 nights</a> — €600"), "{h}");
        assert!(h.contains("💚 Cheapest per night: "), "{h}");
        assert!(
            h.contains(">1–8 Dec 2026 · 7 nights</a> — €90/night*"),
            "{h}"
        );
        assert!(h.contains("* fees or taxes may be missing"), "{h}");

        let stopped = Scan {
            quotes: vec![(day("2026-12-01"), 5, Quote::Error("price: HTTP 429".into()))],
            stopped: Some("stopped early: price: HTTP 429".into()),
            unfiltered: true,
            name: None,
            ..scan.clone()
        };
        let h = stopped.html();
        assert!(h.contains("Prices: listing 42"), "{h}");
        assert!(
            h.contains("(calendar unavailable, tried every date)"),
            "{h}"
        );
        assert!(h.contains("⚠️ stopped early: price: HTTP 429"), "{h}");
        assert!(
            h.contains("No prices could be read.\nLast error: price: HTTP 429"),
            "{h}"
        );
        let empty = Scan {
            candidates: 0,
            quotes: vec![],
            stopped: None,
            unfiltered: false,
            ..scan
        };
        assert!(empty.html().contains("No bookable stay of these lengths"));
    }

    #[test]
    fn labels_and_amounts() {
        assert_eq!(
            days_label(&[day("2026-12-01"), day("2026-12-02"), day("2026-12-05")]),
            "1–2, 5"
        );
        assert_eq!(
            days_label(&[day("2026-12-31"), day("2027-01-01")]),
            "31 Dec–1 Jan"
        );
        assert_eq!(eur(1234.4), "€1,234");
        assert_eq!(eur(999.6), "€1,000");
        assert_eq!(eur(1_234_567.0), "€1,234,567");
        assert_eq!(eur(5.0), "€5");
    }

    #[test]
    fn all_stays_from_today() {
        // Stays must end by 1 Jan: from 24 Dec, 4 + 3 + 2 of 5–7 nights.
        let stays = job().all_stays(day("2026-12-24"));
        assert_eq!(stays.len(), 9);
        assert_eq!(stays[0], (day("2026-12-24"), 5));
        assert_eq!(stays.last(), Some(&(day("2026-12-27"), 5)));
        assert!(job().all_stays(day("2026-12-30")).is_empty());
    }

    #[test]
    fn grid_cells_and_summaries() {
        let scan = sample_scan();
        let d = day;
        assert_eq!(
            scan.cell(d("2026-12-01"), 5),
            Cell::Price {
                per_night: 120.0,
                exact: true
            }
        );
        assert_eq!(scan.cell(d("2026-12-02"), 7), Cell::Refused);
        assert_eq!(scan.cell(d("2026-12-03"), 7), Cell::Error);
        assert_eq!(scan.cell(d("2026-12-04"), 6), Cell::Unchecked);
        assert_eq!(scan.cell(d("2026-12-05"), 5), Cell::Booked);
        assert_eq!(
            scan.cell(d("2026-12-28"), 5),
            Cell::Outside,
            "leaves December"
        );
        let past = Scan {
            today: d("2026-12-02"),
            ..scan.clone()
        };
        assert_eq!(past.cell(d("2026-12-01"), 5), Cell::Outside);

        // Cheapest per night by arrival: 1 Dec is cheapest as 7 nights.
        let by = scan.by_arrival();
        assert_eq!(by.len(), 4);
        assert_eq!(by[&d("2026-12-01")], (90.0, 7, false));
        assert_eq!(by[&d("2026-12-03")], (130.0, 5, true));
        // Each night: the cheapest stay covering it.
        let cover = scan.best_cover();
        assert_eq!(cover[&d("2026-12-07")], 90.0);
        assert_eq!(cover[&d("2026-12-10")], 120.0);
        assert!(
            !cover.contains_key(&d("2026-12-08")),
            "no priced stay has that night"
        );
        assert!(!cover.contains_key(&d("2026-12-20")));

        let csv = scan.csv();
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(
            lines[0],
            "check_in,check_out,nights,status,total_eur,average_eur,price_basis,url"
        );
        assert!(lines.contains(&"2026-12-01,2026-12-06,5,ok,600.00,120.00,total,https://www.airbnb.es/rooms/42?check_in=2026-12-01&check_out=2026-12-06&adults=2&children=0&infants=0&pets=0"), "{csv}");
        assert!(csv.contains("2026-12-01,2026-12-08,7,ok,630.00,90.00,fees/taxes unconfirmed,"));
        assert!(csv.contains("2026-12-02,2026-12-09,7,unavailable,,,,"));
        assert!(csv.contains("2026-12-03,2026-12-10,7,error,,,,"));
        assert!(csv.contains("2026-12-04,2026-12-10,6,unchecked,,,,"));
        assert!(csv.contains("2026-12-05,2026-12-10,5,excluded,,,,"));
        assert!(!csv.contains("\n2026-12-28,"), "outside stays are left out");
        // 31 days × 3 lengths minus the ones leaving December (4 + 5 + 6 + … ).
        assert_eq!(lines.len() - 1, 27 + 26 + 25);

        let h = scan.day_html(d("2026-12-01"));
        assert!(h.starts_with("📅 <b>Check in Tue 1 Dec</b>\n"), "{h}");
        assert!(h.contains("• 5n → Sun 6 Dec — <a href="), "{h}");
        assert!(h.contains("><b>€600</b></a> (€120/night)"), "{h}");
        assert!(h.contains("• 6n — booked"), "{h}");
        assert!(h.contains("<b>€630*</b></a> (€90/night)"), "{h}");
        let h = scan.day_html(d("2026-12-02"));
        assert!(
            h.contains("• 7n → Wed 9 Dec — not bookable (Airbnb)"),
            "{h}"
        );
        assert!(scan.day_html(d("2026-12-03")).contains("• 7n — error"));
        assert!(
            scan.day_html(d("2026-12-04"))
                .contains("• 6n — not checked")
        );
        assert!(
            scan.day_html(d("2026-12-21"))
                .ends_with("The night of this day is booked.\n")
        );
        assert!(
            scan.day_html(d("2026-12-05"))
                .ends_with("No stay can start this day.\n")
        );
        assert_eq!(weekday(d("2026-12-13")), "Sun");
        assert_eq!(day_label(d("2026-12-13")), "Sun 13 Dec");
    }
}
