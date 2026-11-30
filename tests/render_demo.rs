//! Writes demo pictures of `/prices` scans, for looking at the layout:
//! `RENDER_DEMO_DIR=/tmp/x cargo test --test render_demo -- --ignored`

use std::collections::BTreeMap;

use airbnb_notifier::airbnb::{self, Flex, Guests};
use airbnb_notifier::prices::{Job, Quote, Scan};
use airbnb_notifier::render::{self, View};

fn day(s: &str) -> i64 {
    airbnb::day_number(s).unwrap()
}

fn december(min: u32, max: u32) -> Flex {
    Flex {
        months: vec![(2026, 12)],
        min_nights: min,
        max_nights: max,
    }
}

/// A made-up December scan: free nights 4–6 and 11–26, no check-out on
/// 25/26, prices rising towards Christmas.
pub fn demo_scan() -> Scan {
    let flex = december(5, 15);
    let free = |d: i64| {
        let dd = d - day("2026-12-01") + 1;
        (4..=6).contains(&dd) || (11..=26).contains(&dd)
    };
    let nights: BTreeMap<i64, bool> = flex.days().into_iter().map(|d| (d, free(d))).collect();
    let rate = |d: i64| {
        let dd = (d - day("2026-12-01") + 1) as f64;
        let weekend = matches!(airbnb_notifier::prices::weekday(d), "Fri" | "Sat");
        105.0 + 4.0 * (dd - 11.0).max(0.0) + if weekend { 18.0 } else { 0.0 }
    };
    let mut planned = Vec::new();
    let mut quotes = Vec::new();
    for d in flex.days() {
        for n in 5..=15u32 {
            let end = d + n as i64;
            let out_day = end - day("2026-12-01") + 1;
            if !flex.contains_nights(d, end)
                || !(d..end).all(free)
                || out_day == 25
                || out_day == 26
            {
                continue;
            }
            planned.push((d, n));
            let total: f64 = (d..end).map(rate).sum::<f64>() + 60.0;
            let q = if d == day("2026-12-16") && n == 5 {
                Quote::Unavailable("Those dates are not available".into())
            } else {
                Quote::Total {
                    eur: total,
                    exact: n > 6,
                }
            };
            quotes.push((d, n, q));
        }
    }
    Scan {
        job: Job {
            host: "www.airbnb.es".into(),
            listing: 34552880,
            flex,
            guests: Guests::from_url("https://x/?adults=4&children=1&infants=1"),
        },
        name: Some("Apartamento moderno en el FORUM de Barcelona".into()),
        candidates: planned.len(),
        quotes,
        stopped: None,
        unfiltered: false,
        planned,
        nights,
        today: day("2026-11-30"),
        // 30 Nov 2026, 19:52 UTC
        at: 1_796_068_320,
    }
}

/// The scanner script's real output for listing 32299387, Dec 2026,
/// 5–15 nights, 4 adults / 1 child / 1 infant (all totals unconfirmed *).
pub fn real_scan() -> Scan {
    let flex = december(5, 15);
    let free_days = [
        1, 2, 3, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 20, 21, 22, 26,
    ];
    let nights: BTreeMap<i64, bool> = flex
        .days()
        .into_iter()
        .enumerate()
        .map(|(i, d)| (d, free_days.contains(&(i + 1))))
        .collect();
    // (check-in day, [(nights, €/night)]) from the script's matrix; the
    // 8 Dec totals are its exact ones.
    let rows: [(u32, &[(u32, f64)]); 6] = [
        (
            8,
            &[
                (5, 165.0),
                (6, 977.0 / 6.0),
                (7, 1124.0 / 7.0),
                (8, 1271.0 / 8.0),
                (9, 161.0),
                (10, 161.1),
            ],
        ),
        (
            9,
            &[(5, 170.0), (6, 166.0), (7, 163.0), (8, 165.0), (9, 164.0)],
        ),
        (10, &[(5, 173.0), (6, 169.0), (7, 169.0), (8, 168.0)]),
        (11, &[(5, 177.0), (6, 176.0), (7, 174.0)]),
        (12, &[(5, 177.0), (6, 174.0)]),
        (13, &[(5, 169.0)]),
    ];
    let mut planned = Vec::new();
    let mut quotes = Vec::new();
    for (dd, lens) in rows {
        let d = day(&format!("2026-12-{dd:02}"));
        for &(n, per) in lens {
            planned.push((d, n));
            quotes.push((
                d,
                n,
                Quote::Total {
                    eur: (per * n as f64).round(),
                    exact: false,
                },
            ));
        }
    }
    Scan {
        job: Job {
            host: "www.airbnb.es".into(),
            listing: 32299387,
            flex,
            guests: Guests::from_url("https://x/?adults=4&children=1&infants=1"),
        },
        name: None,
        candidates: planned.len(),
        quotes,
        stopped: None,
        unfiltered: false,
        planned,
        nights,
        today: day("2026-11-30"),
        // 30 Nov 2026, 19:52 UTC
        at: 1_796_068_320,
    }
}

#[test]
#[ignore]
fn write_demo_pictures() {
    let dir = std::env::var("RENDER_DEMO_DIR").unwrap_or_else(|_| ".".into());
    for (name, scan) in [("demo", demo_scan()), ("real", real_scan())] {
        let write = |what: &str, png: Vec<u8>| {
            std::fs::write(format!("{dir}/{name}-{what}.png"), png).unwrap();
        };
        write("any", render::overview_png(&scan, &View::default()));
        let value = scan.value().unwrap();
        write(
            "length",
            render::overview_png(
                &scan,
                &View {
                    nights: Some(value.1),
                    day: None,
                },
            ),
        );
        write(
            "day",
            render::overview_png(
                &scan,
                &View {
                    nights: None,
                    day: Some(value.0),
                },
            ),
        );
        write("matrix", render::matrix_png(&scan));
        std::fs::write(format!("{dir}/{name}.csv"), scan.csv()).unwrap();
    }
}
