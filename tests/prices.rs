//! `/prices` scans against the fake Airbnb: calendar filter, quotes, query
//! id rotation, stop rules.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use airbnb_notifier::airbnb::{self, Fetcher, Flex, Guests};
use airbnb_notifier::prices::{self, Job, Quote};
use common::{FakeAirbnb, nightly};

fn day(s: &str) -> i64 {
    airbnb::day_number(s).unwrap()
}

fn fetcher(fake: &FakeAirbnb) -> Fetcher {
    Fetcher::new(&[])
        .unwrap()
        .with_page_delay(Duration::ZERO)
        .with_origin(&fake.server.url())
        .unwrap()
}

/// Listing 7 in Dec 2026, 5–6 nights, scanned as of 20 Dec.
fn job() -> Job {
    Job {
        host: "www.airbnb.es".into(),
        listing: 7,
        flex: Flex {
            months: vec![(2026, 12)],
            min_nights: 5,
            max_nights: 6,
        },
        guests: Guests::from_url("https://x/?adults=4&children=1"),
    }
}

const TODAY: &str = "2026-12-20";

#[test]
fn prices_every_free_stay() {
    let fake = FakeAirbnb::start(&[], 10);
    // 24 Dec booked: only check-ins from 25 Dec fit (from 20 Dec on, 5–6
    // nights, out by 1 Jan).
    fake.booked_days
        .lock()
        .unwrap()
        .insert(7, HashSet::from(["2026-12-24".to_string()]));
    let scan = prices::run(
        &fetcher(&fake),
        &job(),
        day(TODAY),
        prices::MAX_QUOTES,
        &mut |_| {},
    );
    assert_eq!(scan.name.as_deref(), Some("Flat 7 & terrace"));
    assert!(!scan.unfiltered);
    // 25–27 Dec × 5 nights + 25–26 Dec × 6 nights.
    assert_eq!(scan.candidates, 5);
    assert_eq!(scan.quotes.len(), 5);
    assert_eq!(scan.planned.len(), 5);
    assert_eq!(scan.nights.get(&day("2026-12-24")), Some(&false));
    assert_eq!(scan.nights.get(&day("2026-12-25")), Some(&true));
    let rate = nightly(7) as f64;
    for (d, n, q) in &scan.quotes {
        assert!(*d >= day("2026-12-25"), "{}", airbnb::date_string(*d));
        assert_eq!(
            q,
            &Quote::Total {
                eur: rate * *n as f64 + 50.0,
                exact: true
            }
        );
    }
    // Guests reach Airbnb.
    let body = fake.quote_requests()[0].json();
    assert_eq!(body["variables"]["pdpSectionsRequest"]["adults"], "4");
    assert_eq!(body["variables"]["pdpSectionsRequest"]["children"], "1");

    let h = scan.html();
    assert!(h.contains("💶 <b>Prices: Flat 7 &amp; terrace</b>"), "{h}");
    assert!(
        h.contains("Dec 2026 · 5–6 nights · 4 adults, 1 child"),
        "{h}"
    );
    assert!(h.contains("Quoted 5 of 5 possible stays"), "{h}");
    // Every arrival costs the same per length, so all are listed.
    assert!(h.contains("• 5n <a href="), "{h}");
    assert!(
        h.contains(&format!(">25–27</a> — <b>€{}</b>", 5 * nightly(7) + 50)),
        "{h}"
    );
    assert!(h.contains("https://www.airbnb.es/rooms/7?check_in=2026-12-25&amp;check_out=2026-12-30&amp;adults=4&amp;children=1"), "{h}");
    assert!(!h.contains('*'), "exact totals: {h}");
}

#[test]
fn finds_the_new_query_id_when_airbnb_rotates_it() {
    let fake = FakeAirbnb::start(&[], 10);
    let new_hash = "b".repeat(64);
    *fake.pdp_hash.lock().unwrap() = new_hash.clone();
    let f = fetcher(&fake);
    let stay = ("2026-12-25".to_string(), "2026-12-30".to_string());
    let guests = Guests::from_url("");
    // Opening the listing page provides the API key, as in a real scan.
    assert_eq!(
        f.listing_page("www.airbnb.es", 7).unwrap().as_deref(),
        Some("Flat 7 & terrace")
    );
    // Old id rejected → looked up → retried with the new one.
    let json = f.quote("www.airbnb.es", 7, &stay, &guests).unwrap();
    assert!(matches!(prices::parse_quote(&json, 5), Quote::Total { .. }));
    let reqs = fake.quote_requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].target.contains(common::DEFAULT_PDP_HASH));
    assert!(reqs[1].target.contains(&new_hash));
    assert_eq!(
        reqs[1].json()["extensions"]["persistedQuery"]["sha256Hash"],
        new_hash
    );
    // Later quotes use the new id right away.
    f.quote("www.airbnb.es", 7, &stay, &guests).unwrap();
    assert_eq!(fake.quote_requests().len(), 3);
    assert_eq!(f.refresh_pdp_hash().unwrap(), new_hash);
}

#[test]
fn reports_when_the_query_id_cannot_be_found() {
    let fake = FakeAirbnb::start(&[], 10);
    *fake.pdp_hash.lock().unwrap() = "c".repeat(64);
    // A server without the web app code: the lookup fails.
    let bare = common::MockServer::start(|req| {
        if req.target.starts_with("/api/v3/StaysPdpSections/") {
            common::Response::status(404, "{}")
        } else {
            common::Response::html("<html>nothing</html>")
        }
    });
    let f = Fetcher::new(&[]).unwrap().with_origin(&bare.url()).unwrap();
    let stay = ("2026-12-25".to_string(), "2026-12-30".to_string());
    let err = f
        .quote("www.airbnb.es", 7, &stay, &Guests::from_url(""))
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("price: HTTP 404"), "{msg}");
    assert!(msg.contains("loader bundle not found"), "{msg}");
    // 200 with GraphQL errors also counts as an outdated query.
    let gql = common::MockServer::start(|_| {
        common::Response::json(
            serde_json::json!({"errors": [{"message": "PersistedQueryNotFound"}]}),
        )
    });
    let f = Fetcher::new(&[]).unwrap().with_origin(&gql.url()).unwrap();
    let msg = format!(
        "{:#}",
        f.quote("h", 1, &stay, &Guests::from_url("")).unwrap_err()
    );
    assert!(msg.contains("PersistedQueryNotFound"), "{msg}");
    // Still failing after the lookup.
    let fake2 = FakeAirbnb::start(&[], 10);
    let stubborn = common::MockServer::start({
        let url = fake2.server.url();
        move |req| {
            if req.target.starts_with("/api/v3/StaysPdpSections/") {
                common::Response::status(400, "{}")
            } else {
                // Serve the web app code from the working fake.
                let body = ureq::get(&format!("{url}{}", req.target))
                    .call()
                    .unwrap()
                    .into_string()
                    .unwrap();
                common::Response::html(body)
            }
        }
    });
    let f = Fetcher::new(&[])
        .unwrap()
        .with_origin(&stubborn.url())
        .unwrap();
    let msg = format!(
        "{:#}",
        f.quote("h", 1, &stay, &Guests::from_url("")).unwrap_err()
    );
    assert!(msg.contains("price: HTTP 400"), "{msg}");
}

#[test]
fn stops_when_airbnb_pushes_back() {
    let fake = FakeAirbnb::start(&[], 10);
    *fake.quotes_fail_with.lock().unwrap() = Some(429);
    let scan = prices::run(
        &fetcher(&fake),
        &job(),
        day(TODAY),
        prices::MAX_QUOTES,
        &mut |_| {},
    );
    assert_eq!(scan.quotes.len(), 1, "no hammering after a 429");
    assert!(scan.stopped.as_deref().unwrap().contains("HTTP 429"));
    assert!(scan.html().contains("⚠️ stopped early: price: HTTP 429"));

    // Three failures in a row (here: unreachable) also stop it.
    let f = Fetcher::new(&[])
        .unwrap()
        .with_page_delay(Duration::ZERO)
        .with_origin("http://127.0.0.1:1")
        .unwrap();
    let scan = prices::run(&f, &job(), day(TODAY), prices::MAX_QUOTES, &mut |_| {});
    assert!(scan.unfiltered, "no calendar either");
    assert_eq!(scan.quotes.len(), 3);
    assert!(scan.stopped.unwrap().contains("network error"));
}

#[test]
fn caps_the_number_of_quotes() {
    let fake = FakeAirbnb::start(&[], 10);
    let scan = prices::run(&fetcher(&fake), &job(), day(TODAY), 4, &mut |_| {});
    assert_eq!(scan.quotes.len(), 4);
    assert!(scan.stopped.unwrap().contains("stopped after 4 quotes"));
}

#[test]
fn without_a_calendar_every_date_is_tried() {
    let fake = FakeAirbnb::start(&[], 10);
    *fake.calendar_down.lock().unwrap() = true;
    fake.booked.lock().unwrap().insert(7);
    let scan = prices::run(
        &fetcher(&fake),
        &job(),
        day(TODAY),
        prices::MAX_QUOTES,
        &mut |_| {},
    );
    assert!(scan.unfiltered);
    // 20–27 Dec × 5 nights + 20–26 Dec × 6 nights, all "not available".
    assert_eq!(scan.candidates, 15);
    assert!(
        scan.quotes
            .iter()
            .all(|(_, _, q)| matches!(q, Quote::Unavailable(_)))
    );
    let h = scan.html();
    assert!(h.contains("15 not bookable"), "{h}");
    assert!(h.contains("No prices could be read."), "{h}");
}
