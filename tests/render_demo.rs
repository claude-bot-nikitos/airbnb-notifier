//! Writes demo pictures of a `/prices` scan, for looking at the layout:
//! `RENDER_DEMO_DIR=/tmp/x cargo test --test render_demo -- --ignored`

use std::collections::BTreeMap;

use airbnb_notifier::airbnb::{self, Flex, Guests};
use airbnb_notifier::prices::{Job, Quote, Scan};
use airbnb_notifier::render;

fn day(s: &str) -> i64 {
    airbnb::day_number(s).unwrap()
}

/// Resembles a real December scan: free nights 4–6 and 11–26, no
/// check-out on 25/26, prices rising towards Christmas.
pub fn demo_scan() -> Scan {
    let flex = Flex {
        months: vec![(2026, 12)],
        min_nights: 5,
        max_nights: 15,
    };
    let free = |d: i64| {
        let dd = d - day("2026-12-01") + 1;
        (4..=6).contains(&dd) || (11..=26).contains(&dd)
    };
    let mut nights = BTreeMap::new();
    for d in flex.days() {
        nights.insert(d, free(d));
    }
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
    }
}

#[test]
#[ignore]
fn write_demo_pictures() {
    let dir = std::env::var("RENDER_DEMO_DIR").unwrap_or_else(|_| ".".into());
    let scan = demo_scan();
    std::fs::write(format!("{dir}/overview.png"), render::overview_png(&scan)).unwrap();
    std::fs::write(format!("{dir}/matrix.png"), render::matrix_png(&scan)).unwrap();
    std::fs::write(format!("{dir}/prices.csv"), scan.csv()).unwrap();
    println!("{}", scan.html());
}
