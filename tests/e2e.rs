//! End-to-end: runs the real binary against a fake Telegram Bot API and a fake
//! Airbnb, and walks through what a user does in the chat.

mod common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use airbnb_notifier::config::Config;
use common::{FakeAirbnb, FakeTelegram, TOKEN, temp_dir};
use serde_json::Value;

const ME: i64 = 111;
const STRANGER: i64 = 999;
const LINK: &str = "https://www.airbnb.com/s/Lisbon--Portugal/homes?adults=2&checkin=2026-11-10&checkout=2026-11-15";

fn bin() -> Command {
    common::bin_command()
}

struct Running {
    child: Child,
    log: PathBuf,
}

impl Running {
    fn start(config: &Path) -> Running {
        Running::start_with_token(config, None)
    }

    fn start_with_token(config: &Path, env_token: Option<&str>) -> Running {
        let log = config.with_file_name(format!("bot-{}.log", crate::common::temp_suffix()));
        let mut cmd = bin();
        match env_token {
            Some(t) => cmd.env("TELEGRAM_BOT_TOKEN", t),
            None => cmd.env_remove("TELEGRAM_BOT_TOKEN"),
        };
        let child = cmd
            .args(["--config", config.to_str().unwrap(), "run"])
            .env("RUST_LOG", "debug")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Running { child, log }
    }

    fn logs(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// SIGTERM and expect a clean, prompt exit.
    fn stop(mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "exit {status:?}\n{}", self.logs());
                assert!(self.logs().contains("stopping"));
                return;
            }
            assert!(
                Instant::now() < deadline,
                "bot did not stop\n{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn write_config(dir: &Path, tg: &FakeTelegram, airbnb: &FakeAirbnb) -> PathBuf {
    let path = dir.join("config.toml");
    Config {
        bot_token: TOKEN.into(),
        allowed_users: vec![ME],
        page_delay_ms: 0,
        telegram_api_url: tg.api_url(),
        airbnb_origin: Some(airbnb.server.url()),
        ..Config::default()
    }
    .save(&path)
    .unwrap();
    path
}

fn text(v: &Value) -> &str {
    v["text"].as_str().or(v["caption"].as_str()).unwrap_or("")
}

fn photos_to(tg: &FakeTelegram, skip: usize, chat: i64) -> Vec<String> {
    tg.calls()
        .into_iter()
        .skip(skip)
        .filter(|(m, b)| m == "sendPhoto" && b["chat_id"] == chat)
        .map(|(_, b)| text(&b).to_string())
        .collect()
}

fn cli(config: &Path, args: &[&str]) -> String {
    let out = bin()
        .args(["--config", config.to_str().unwrap()])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn full_user_journey() {
    let dir = temp_dir("journey");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1, 2, 3, 4, 5], 2); // 3 pages
    // Airbnb pads thin results with places free only on other dates.
    airbnb.other_dates.lock().unwrap().extend([900, 901]);
    let config = write_config(&dir, &tg, &airbnb);
    let bot = Running::start(&config);

    // Commands menu is registered at startup.
    tg.wait_for(0, "setMyCommands", |m, _| m == "setMyCommands");

    // A stranger is turned away and told their ID.
    let mark = tg.calls().len();
    tg.user_says(STRANGER, "/start");
    let reply = tg.wait_message(mark, STRANGER, "not allowed");
    assert!(text(&reply).contains("user add 999"));

    // The owner gets help.
    let mark = tg.calls().len();
    tg.user_says(ME, "/start");
    tg.wait_message(mark, ME, "Airbnb notifier");

    // Share a search link → search created, current listings become the baseline.
    let mark = tg.calls().len();
    tg.user_says(ME, &format!("Check this out {LINK}"));
    tg.wait_message(
        mark,
        ME,
        "Search <b>#1</b> created: <b>Lisbon, Portugal</b>",
    );
    let live = tg.wait_message(mark, ME, "5 listing(s) for your dates saved");
    assert!(
        text(&live).contains("2 more are only free on other dates"),
        "{live}"
    );
    assert!(
        photos_to(&tg, mark, ME).is_empty(),
        "baseline must be silent"
    );
    // All 3 pages were requested, with the user's filters.
    let reqs = airbnb.search_requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        airbnb.calendar_requests().is_empty(),
        "no checks for the baseline"
    );
    assert!(reqs.iter().all(|r| r.target.contains("checkin=2026-11-10")));

    // Name it.
    let mark = tg.calls().len();
    tg.user_says(ME, "Lisbon trip");
    tg.wait_message(mark, ME, "now called <b>Lisbon trip</b>");

    // Three new results: 42 is free, 50 is listed but its calendar is booked
    // (search results lag behind bookings), 902 is only free on other dates.
    // Only 42 is alerted.
    airbnb.add(42);
    airbnb.add(50);
    airbnb.booked.lock().unwrap().insert(50);
    airbnb.other_dates.lock().unwrap().push(902);
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    tg.wait_message(mark, ME, "Checking 1 search");
    let (_, photo) = tg.wait_for(mark, "photo for 42", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/42")
    });
    assert_eq!(photo["chat_id"], ME);
    assert_eq!(photo["photo"], "https://a0.muscache.com/im/pictures/42.jpg");
    let caption = text(&photo);
    assert!(caption.contains("New in “Lisbon trip”"), "{caption}");
    assert!(caption.contains("<b>Flat 42</b>"), "{caption}");
    assert!(caption.contains("€142 for 5 nights"), "{caption}");
    assert!(
        caption.contains("📅 10–15 Nov 2026 · 5 nights"),
        "{caption}"
    );
    assert!(caption.contains("✅ Free for your dates"), "{caption}");
    let button = &photo["reply_markup"]["inline_keyboard"][0][0];
    assert_eq!(button["text"], "🔗 Open in Airbnb");
    assert!(button["url"].as_str().unwrap().contains("/rooms/42?"));
    assert!(!caption.contains("kilometres"), "{caption}");
    assert!(
        caption.contains("rooms/42?adults=2&amp;check_in=2026-11-10&amp;check_out=2026-11-15"),
        "{caption}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(photos_to(&tg, mark, ME).len(), 1, "only the free listing");
    // Both candidates were checked against the calendar, with the page's API key.
    let checked: Vec<String> = airbnb
        .calendar_requests()
        .iter()
        .map(|r| r.query("variables").unwrap())
        .collect();
    assert_eq!(checked.len(), 2, "{checked:?}");
    assert!(checked.iter().any(|v| v.contains("\"listingId\":\"50\"")));

    // The booked one frees up (a cancellation) → alerted on the next check.
    airbnb.booked.lock().unwrap().clear();
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    tg.wait_for(mark, "photo for 50", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/50")
    });

    // /list shows the search with its buttons.
    let mark = tg.calls().len();
    tg.user_says(ME, "/list");
    let card = tg.wait_message(mark, ME, "#1 Lisbon trip");
    assert!(text(&card).contains("7 listings known"), "{card}");
    assert!(text(&card).contains("📅 10–15 Nov 2026 · 5 nights"));
    let buttons: Vec<&str> = card["reply_markup"]["inline_keyboard"][0]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["callback_data"].as_str().unwrap())
        .collect();
    assert_eq!(buttons, ["p:1", "n:1", "d:1"]);

    // Check this search more often.
    let mark = tg.calls().len();
    tg.user_says(ME, "/every 1 1");
    tg.wait_message(mark, ME, "Minutes must be a number from 2");
    tg.user_says(ME, "/every 1 5");
    tg.wait_message(mark, ME, "will be checked every 5 min");
    tg.user_says(ME, "/list");
    tg.wait_message(mark, ME, "every 5 min");

    // Pause with the button: the card updates, and checks are skipped.
    let mark = tg.calls().len();
    tg.user_taps(ME, "p:1");
    tg.wait_for(mark, "card edited to paused", |m, b| {
        m == "editMessageText" && text(b).contains("paused") && b["message_id"] == 77
    });
    tg.wait_for(mark, "toast", |m, b| {
        m == "answerCallbackQuery" && b["text"] == "Paused"
    });
    airbnb.add(43);
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    tg.wait_message(mark, ME, "No active searches");

    // Resume → checked right away → the listing added while paused arrives.
    let mark = tg.calls().len();
    tg.user_taps(ME, "r:1");
    tg.wait_for(mark, "photo for 43", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/43")
    });

    // Rename with the button.
    let mark = tg.calls().len();
    tg.user_taps(ME, "n:1");
    tg.wait_message(mark, ME, "Send me the new name");
    tg.user_says(ME, "Lisbon Nov");
    tg.wait_message(mark, ME, "now called <b>Lisbon Nov</b>");

    // Airbnb starts blocking: silent twice, then one warning.
    *airbnb.fail_with.lock().unwrap() = Some(403);
    let mark = tg.calls().len();
    for i in 1..=3 {
        tg.user_says(ME, "/check");
        wait_until(|| failures(&dir) == i);
    }
    let warning = tg.wait_message(mark, ME, "keeps failing");
    assert!(text(&warning).contains("HTTP 403"));
    let warnings = tg
        .calls()
        .into_iter()
        .skip(mark)
        .filter(|(_, b)| text(b).contains("keeps failing"))
        .count();
    assert_eq!(warnings, 1);

    // Recovery is announced, with anything new since.
    *airbnb.fail_with.lock().unwrap() = None;
    airbnb.add(44);
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    tg.wait_message(mark, ME, "works again");
    tg.wait_for(mark, "photo for 44", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/44")
    });

    // The calendar check itself fails: still alerted (never miss a place),
    // marked as unconfirmed.
    *airbnb.calendar_down.lock().unwrap() = true;
    airbnb.add(46);
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    let (_, unconfirmed) = tg.wait_for(mark, "photo for 46", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/46")
    });
    assert!(text(&unconfirmed).contains("⚠️ Couldn't confirm availability"));
    *airbnb.calendar_down.lock().unwrap() = false;

    // A second search, then delete it with confirmation.
    let mark = tg.calls().len();
    tg.user_says(ME, "https://www.airbnb.com/s/Porto/homes?adults=1");
    tg.wait_message(mark, ME, "Search <b>#2</b> created");
    tg.wait_message(mark, ME, "#2 Porto</b> is live");
    let mark = tg.calls().len();
    tg.user_taps(ME, "d:2");
    tg.wait_for(mark, "confirmation", |m, b| {
        m == "editMessageText" && text(b).contains("Delete search <b>#2</b>?")
    });
    tg.user_taps(ME, "D:2");
    tg.wait_for(mark, "deleted", |m, b| {
        m == "editMessageText" && text(b).contains("Deleted <b>#2 Porto</b>")
    });

    // Revoking access from the CLI works without a restart.
    assert!(cli(&config, &["user", "remove", "111"]).contains("Removed 111"));
    let mark = tg.calls().len();
    tg.user_says(ME, "/list");
    tg.wait_message(mark, ME, "not allowed");
    assert!(cli(&config, &["user", "add", "111"]).contains("Allowed 111"));

    bot.stop();

    // State survived on disk.
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("searches.json")).unwrap()).unwrap();
    let searches = saved["searches"].as_array().unwrap();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0]["name"], "Lisbon Nov");
    assert_eq!(searches[0]["seen"].as_array().unwrap().len(), 10);
    assert_eq!(searches[0]["interval_minutes"], 5);

    // After a restart nothing is re-sent; only genuinely new listings are.
    let bot = Running::start(&config);
    airbnb.add(45);
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    tg.wait_for(mark, "photo for 45", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/45")
    });
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(photos_to(&tg, mark, ME).len(), 1);
    bot.stop();
}

#[test]
fn many_new_listings_are_capped_and_summarized() {
    let dir = temp_dir("many");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1], 50);
    let config = write_config(&dir, &tg, &airbnb);
    let bot = Running::start(&config);

    let mark = tg.calls().len();
    tg.user_says(ME, LINK);
    tg.wait_message(mark, ME, "1 listing(s) for your dates saved");

    for id in 100..115 {
        airbnb.add(id);
    }
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    tg.wait_message(mark, ME, "and 5 more new listing(s)");
    assert_eq!(photos_to(&tg, mark, ME).len(), 10);
    bot.stop();
}

#[test]
fn users_only_see_their_own_searches() {
    let dir = temp_dir("isolation");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1], 10);
    let config = write_config(&dir, &tg, &airbnb);
    cli(&config, &["user", "add", "222"]);
    let bot = Running::start(&config);

    let mark = tg.calls().len();
    tg.user_says(ME, LINK);
    tg.wait_message(mark, ME, "is live");

    let mark = tg.calls().len();
    tg.user_says(222, "/list");
    tg.wait_message(mark, 222, "no searches yet");
    tg.user_says(222, "/delete 1");
    tg.wait_message(mark, 222, "No search #1");
    tg.user_taps(222, "p:1");
    tg.wait_for(mark, "other user's tap handled", |m, b| {
        m == "editMessageText" && text(b).contains("no longer exists")
    });

    // Still intact and active for its owner.
    let mark = tg.calls().len();
    tg.user_says(ME, "/list");
    let card = tg.wait_message(mark, ME, "#1 Lisbon, Portugal");
    assert!(text(&card).contains("active"));
    bot.stop();
}

#[test]
fn bad_links_are_rejected_in_chat() {
    let dir = temp_dir("badlinks");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1], 10);
    let config = write_config(&dir, &tg, &airbnb);
    let bot = Running::start(&config);

    let mark = tg.calls().len();
    tg.user_says(ME, &format!("{}/rooms/123", airbnb.server.url()));
    tg.wait_message(mark, ME, "isn't an Airbnb search link");
    tg.user_says(ME, "just chatting");
    tg.wait_message(mark, ME, "Send me an Airbnb search link");
    tg.user_says(ME, "/nonsense");
    tg.wait_message(mark, ME, "/list — your searches");
    bot.stop();
    assert!(!dir.join("searches.json").exists());
}

#[test]
fn survives_telegram_outages() {
    let dir = temp_dir("outage");
    let airbnb = FakeAirbnb::start(&[1], 10);
    // Telegram unreachable: the bot must keep retrying, not exit. The token
    // comes from the environment instead of the file.
    let path = dir.join("config.toml");
    Config {
        allowed_users: vec![ME],
        page_delay_ms: 0,
        telegram_api_url: "http://127.0.0.1:1".into(),
        airbnb_origin: Some(airbnb.server.url()),
        ..Config::default()
    }
    .save(&path)
    .unwrap();
    let bot = Running::start_with_token(&path, Some(TOKEN));
    wait_until(|| bot.logs().matches("getUpdates failed").count() >= 2);
    assert!(!bot.logs().contains(TOKEN), "token leaked into logs");
    bot.stop();
}

#[test]
fn run_refuses_to_start_without_a_token() {
    let dir = temp_dir("notoken");
    let path = dir.join("config.toml");
    Config::default().save(&path).unwrap();
    let out = bin()
        .args(["--config", path.to_str().unwrap(), "run"])
        .env_remove("TELEGRAM_BOT_TOKEN")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("bot_token is empty"));
}

/// Consecutive failures of search #1, as saved on disk.
fn failures(dir: &Path) -> u64 {
    std::fs::read_to_string(dir.join("searches.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["searches"][0]["failures"].as_u64())
        .unwrap_or(0)
}

fn wait_until(cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn diagnostics_from_the_chat() {
    let dir = temp_dir("diag");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1, 2, 3], 10);
    airbnb.other_dates.lock().unwrap().push(9);
    let config = write_config(&dir, &tg, &airbnb);
    let bot = Running::start(&config);

    // Before any search: the sample search is used.
    let mark = tg.calls().len();
    tg.user_says(ME, "/selftest");
    tg.wait_message(mark, ME, "Running self-test");
    let report = tg.wait_message(mark, ME, "All good.");
    assert!(
        text(&report).contains("<b>Airbnb search (sample: Lisbon)</b>"),
        "{report}"
    );

    let mark = tg.calls().len();
    tg.user_says(ME, LINK);
    tg.wait_message(mark, ME, "is live");
    airbnb.booked.lock().unwrap().insert(2);

    // /test lists every result with its status and a link.
    let mark = tg.calls().len();
    tg.user_says(ME, "/test 1");
    let listing = tg.wait_message(mark, ME, "🔎 <b>#1 Lisbon, Portugal</b>");
    let body = text(&listing);
    assert!(body.contains("4 listings, 3 for your dates"), "{body}");
    assert!(body.contains("🟢 <a href="), "{body}");
    assert!(body.contains(">Flat 1</a> — FREE"), "{body}");
    assert!(body.contains("🔴 <a href="), "{body}");
    assert!(
        body.contains(">Flat 2</a> — BOOKED (no check-in on 2026-11-10)"),
        "{body}"
    );
    assert!(
        body.contains(">Flat 9</a> — OTHER DATES 2026-12-01..2026-12-06"),
        "{body}"
    );

    // /selftest now checks the saved search, and reports failures.
    *airbnb.calendar_down.lock().unwrap() = true;
    let mark = tg.calls().len();
    tg.user_says(ME, "/selftest");
    let report = tg.wait_message(mark, ME, "Some checks failed.");
    assert!(
        text(&report).contains("❌ <b>Calendar check #1 Lisbon, Portugal</b>"),
        "{report}"
    );

    let mark = tg.calls().len();
    tg.user_says(ME, "/test 1");
    tg.wait_message(mark, ME, "UNKNOWN (calendar: HTTP 500)");
    *airbnb.fail_with.lock().unwrap() = Some(403);
    tg.user_says(ME, "/test 1");
    tg.wait_message(mark, ME, "❌ HTTP 403 from Airbnb");
    tg.user_says(ME, "/test 9");
    tg.wait_message(mark, ME, "No search #9");
    tg.user_says(ME, "/test");
    tg.wait_message(mark, ME, "Usage: /test");
    bot.stop();
}

/// Next month (so stays are in the future) as (year, month, english name).
fn next_month() -> (i64, u32, &'static str) {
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
    let today = airbnb_notifier::util::today();
    let (y, m, _) =
        airbnb_notifier::airbnb::parse_date(&airbnb_notifier::airbnb::date_string(today)).unwrap();
    let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (y, m, NAMES[m as usize - 1])
}

#[test]
fn flexible_search_alerts_with_free_stays() {
    let dir = temp_dir("flexible");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1, 2], 10);
    let config = write_config(&dir, &tg, &airbnb);
    let bot = Running::start(&config);
    let (y, m, name) = next_month();
    let mon = &[
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][m as usize - 1];
    let link = format!(
        "https://www.airbnb.com/s/Barcelona/homes?adults=2&date_picker_type=flexible_dates\
         &flexible_trip_dates%5B%5D={name}&flexible_trip_lengths%5B%5D=one_week"
    );

    let mark = tg.calls().len();
    tg.user_says(ME, &link);
    tg.wait_message(mark, ME, &format!("Flexible search: {mon} {y} · 7 nights"));
    tg.wait_message(mark, ME, "2 listing(s) saved. Flexible search");

    // New listing 7: booked from the 10th, so only check-ins 1–3 fit a week.
    // New listing 8: fully booked → no alert.
    let days = |from: u32| -> HashSet<String> {
        (from..=31)
            .map(|d| format!("{y:04}-{m:02}-{d:02}"))
            .collect()
    };
    airbnb.booked_days.lock().unwrap().insert(7, days(10));
    airbnb.booked.lock().unwrap().insert(8);
    airbnb.add(7);
    airbnb.add(8);
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    let (_, photo) = tg.wait_for(mark, "photo for 7", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/7")
    });
    let caption = text(&photo);
    assert!(caption.contains("📅 <b>Free stays</b>"), "{caption}");
    // Check-ins 1–3: nights 1–9 are free, any week inside fits.
    assert!(
        caption.contains(&format!("{mon} 1–9, out {mon} 10: any 7-night stay")),
        "{caption}"
    );
    let button = photo["reply_markup"]["inline_keyboard"][0][0]["url"]
        .as_str()
        .unwrap();
    assert!(
        button.ends_with(&format!(
            "/rooms/7?adults=2&check_in={y:04}-{m:02}-01&check_out={y:04}-{m:02}-08"
        )),
        "{button}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(photos_to(&tg, mark, ME).len(), 1, "8 has no free week");
    // Calendars were asked for the month plus the next one.
    let vars: Vec<Value> = airbnb
        .calendar_requests()
        .iter()
        .map(|r| serde_json::from_str(&r.query("variables").unwrap()).unwrap())
        .collect();
    assert!(
        vars.iter()
            .all(|v| v["request"]["count"] == 2 && v["request"]["month"] == m)
    );

    // Change the stay length; /test shows each listing's free stays.
    let mark = tg.calls().len();
    tg.user_says(ME, "/nights 1 2 3");
    tg.wait_message(mark, ME, &format!("now looks for: {mon} {y} · 2–3 nights"));
    tg.user_says(ME, "/test 1");
    let report = tg.wait_message(mark, ME, "📅 Flexible:");
    let body = text(&report);
    assert!(
        body.contains(&format!("📅 Flexible: {mon} {y} · 2–3 nights")),
        "{body}"
    );
    assert!(
        body.contains(&format!(
            ">Flat 7</a> — FREE {mon} 1–9, out {mon} 10: any 2–3-night stay"
        )),
        "{body}"
    );
    assert!(
        body.contains(">Flat 8</a> — BOOKED (no free stay of"),
        "{body}"
    );
    assert!(body.contains("🟢 free stays found"), "{body}");
    assert!(
        body.contains(&format!(
            "check_in={y:04}-{m:02}-01&amp;check_out={y:04}-{m:02}-03"
        )),
        "{body}"
    );

    // /selftest uses the flexible check too.
    let mark = tg.calls().len();
    tg.user_says(ME, "/selftest");
    let report = tg.wait_message(mark, ME, "All good.");
    assert!(text(&report).contains("free stays"), "{report}");
    bot.stop();
}

#[test]
fn upgrading_keeps_searches_and_explains_flexible_ones() {
    let dir = temp_dir("upgrade");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1, 2], 10);
    let config = write_config(&dir, &tg, &airbnb);
    let (_, _, month) = next_month();
    // searches.json as the previous version left it.
    std::fs::write(
        dir.join("searches.json"),
        format!(
            r#"{{"next_id":5,"searches":[
              {{"id":3,"chat_id":{ME},"name":"Imperia","url":"{LINK}","initialized":true,
                "seen":[1,2],"schema":2,"interval_minutes":3}},
              {{"id":4,"chat_id":{ME},"name":"Poblenou","initialized":true,"seen":[1,2],"schema":2,
                "url":"https://www.airbnb.es/s/Poblenou--Barcelona/homes?adults=4&date_picker_type=flexible_dates&flexible_trip_dates%5B%5D={month}&flexible_trip_lengths%5B%5D=one_week"}}]}}"#
        ),
    )
    .unwrap();
    let bot = Running::start(&config);
    let notice = tg.wait_message(0, ME, "is a flexible search");
    assert!(text(&notice).contains("#4 Poblenou</b>"), "{notice}");
    assert!(text(&notice).contains("/nights 4"), "{notice}");
    wait_until(|| {
        std::fs::read_to_string(dir.join("searches.json"))
            .is_ok_and(|s| s.matches("\"schema\": 3").count() == 2)
    });
    std::thread::sleep(Duration::from_millis(500));
    let calls = tg.calls();
    let notices = calls
        .iter()
        .filter(|(_, b)| text(b).contains("is a flexible search"))
        .count();
    assert_eq!(notices, 1, "only the flexible search, only once");
    assert!(photos_to(&tg, 0, ME).is_empty(), "no burst of alerts");
    // Settings survived.
    let mark = tg.calls().len();
    tg.user_says(ME, "/list");
    tg.wait_message(mark, ME, "#3 Imperia</b>");
    tg.wait_message(mark, ME, "every 3 min");
    bot.stop();
}

#[test]
fn prices_from_the_chat() {
    let dir = temp_dir("prices");
    let tg = FakeTelegram::start();
    let airbnb = FakeAirbnb::start(&[1], 10);
    let config = write_config(&dir, &tg, &airbnb);
    let bot = Running::start(&config);
    let (y, m, name) = next_month();
    let mon = &[
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][m as usize - 1];

    // A listing link with guests, month and lengths.
    let mark = tg.calls().len();
    tg.user_says(
        ME,
        &format!("/prices https://www.airbnb.es/rooms/77?adults=3&children=1 {y:04}-{m:02} 6 7"),
    );
    tg.wait_message(mark, ME, "⏳ Getting prices for listing 77");
    // 6–7 nights for every day of the month, all free.
    let days_in_month = (1..=31u32)
        .filter(|d| airbnb_notifier::airbnb::parse_date(&format!("{y:04}-{m:02}-{d:02}")).is_some())
        .filter(|d| {
            airbnb_notifier::airbnb::date_string(
                airbnb_notifier::airbnb::day_number(&format!("{y:04}-{m:02}-01")).unwrap()
                    + *d as i64
                    - 1,
            ) == format!("{y:04}-{m:02}-{d:02}")
        })
        .count();
    // Stays must end by the 1st of the next month: (days − 5) + (days − 6).
    let stays = days_in_month * 2 - 11;
    tg.wait_message(
        mark,
        ME,
        &format!("📋 {stays} bookable stays to price, about"),
    );
    // The result: the price picture with the answer as its caption.
    let result = wait_photo(&tg, mark, "Flat 77 &amp; terrace</a></b>");
    let body = text(&result);
    assert!(
        body.contains(&format!("{mon} {y} · 6–7 nights · 3 adults, 1 child")),
        "{body}"
    );
    // Every day costs the same: Budget is 6 nights from the 1st, Value 7.
    let six = 6 * common::nightly(77) + 50;
    let seven = 7 * common::nightly(77) + 50;
    assert!(
        body.contains(&format!("· 6n · <b>{}</b>", euros(six))),
        "{body}"
    );
    assert!(body.contains("💰 <b>Budget:</b> "), "{body}");
    assert!(body.contains("⭐ <b>Value:</b> "), "{body}");
    assert!(
        body.contains(&format!("<b>+{}</b> ⭐", euros(seven - six))),
        "what the 7th night adds: {body}"
    );
    assert!(
        body.contains("https://www.airbnb.es/rooms/77?check_in="),
        "{body}"
    );
    assert_eq!(result["photo"]["content_type"], "image/png");
    assert!(result["photo"]["size"].as_u64().unwrap() > 10_000);
    let labels = |v: &Value| -> Vec<Vec<String>> {
        v["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                r.as_array()
                    .unwrap()
                    .iter()
                    .map(|b| b["text"].as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    };
    let datas = |v: &Value| -> Vec<String> {
        v["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r.as_array().unwrap().clone())
            .map(|b| b["callback_data"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        labels(&result),
        vec![
            vec!["✓ Any", "6n", "7n"],
            vec!["📅 Check-in day", "🔢 All stays"],
            vec!["📤 Share", "📄 CSV", "🔄 Re-scan"],
        ]
    );
    let key = datas(&result)[1].split(':').nth(1).unwrap().to_string();

    // A length: the picture and caption are redrawn in place.
    let mark = tg.calls().len();
    tg.user_taps(ME, &format!("qv:{key}:6:0"));
    let (_, edit) = tg.wait_for(mark, "redraw", |m, _| m == "editMessageMedia");
    assert_eq!(edit["message_id"], 77);
    assert_eq!(edit["photo"]["content_type"], "image/png");
    let caption = edit["media"]["caption"].as_str().unwrap();
    assert!(caption.starts_with("💶 <b>6 nights</b>"), "{caption}");
    assert_eq!(labels(&edit)[0][1], "✓ 6n");

    // 📅: the buttons become a calendar; a day redraws for that day.
    let mark = tg.calls().len();
    tg.user_taps(ME, &format!("qc:{key}:6:0"));
    let (_, picker) = tg.wait_for(mark, "picker", |m, _| m == "editMessageCaption");
    assert_eq!(
        labels(&picker)[0],
        vec!["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
    );
    let days = datas(&picker);
    let first = days
        .iter()
        .find(|d| d.starts_with(&format!("qv:{key}:6:")))
        .unwrap()
        .clone();
    let mark = tg.calls().len();
    tg.user_taps(ME, &first);
    let (_, edit) = tg.wait_for(mark, "day", |m, _| m == "editMessageMedia");
    let caption = edit["media"]["caption"].as_str().unwrap();
    assert!(caption.starts_with("📅 <b>Check in "), "{caption}");
    assert!(
        caption.contains("<b>6n → "),
        "the chosen length in bold: {caption}"
    );
    // A day no stay can start on (too close to the month's end) says why.
    let late = days.iter().find(|d| d.starts_with("qd:")).unwrap().clone();
    let mark = tg.calls().len();
    tg.user_taps(ME, &late);
    tg.wait_for(mark, "toast", |m, b| {
        m == "answerCallbackQuery"
            && b["text"]
                .as_str()
                .unwrap()
                .starts_with("No 6-night stay can start on")
    });

    // The table, the CSV and the share album.
    let mark = tg.calls().len();
    tg.user_taps(ME, &format!("qm:{key}"));
    let (_, table) = tg.wait_for(mark, "table", |m, _| m == "sendPhoto");
    assert!(text(&table).starts_with("🔢 <b>All stays</b>"));
    let mark = tg.calls().len();
    tg.user_taps(ME, &format!("qx:{key}"));
    let (_, doc) = tg.wait_for(mark, "csv", |m, _| m == "sendDocument");
    assert_eq!(
        doc["document"]["file_name"],
        format!("prices-77-{y:04}-{m:02}.csv")
    );
    assert_eq!(doc["document"]["content_type"], "text/csv");
    let csv = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        doc["document"]["bytes"].as_str().unwrap(),
    )
    .unwrap();
    let csv = String::from_utf8(csv).unwrap();
    assert!(
        csv.starts_with("check_in,check_out,nights,status,"),
        "{csv}"
    );
    assert_eq!(csv.lines().count(), 1 + stays);
    let mark = tg.calls().len();
    tg.user_taps(ME, &format!("qs:{key}:0:0"));
    let (_, album) = tg.wait_for(mark, "album", |m, _| m == "sendMediaGroup");
    let media = album["media"].as_array().unwrap();
    assert_eq!(media.len(), 2);
    assert_eq!(media[0]["media"], "attach://p0");
    assert!(media[0]["caption"].as_str().unwrap().starts_with("🏠 <b>"));
    assert!(
        media[0]["caption"]
            .as_str()
            .unwrap()
            .contains("prices checked ")
    );
    assert!(
        album.get("reply_markup").is_none(),
        "nothing to tap for others"
    );
    assert_eq!(album["p0"]["content_type"], "image/png");
    assert_eq!(album["p1"]["file_name"], "p1.png");

    // 🔄 scans again and sends a fresh picture.
    let mark = tg.calls().len();
    tg.user_taps(ME, &format!("qr:{key}"));
    tg.wait_message(mark, ME, "⏳ Getting prices for listing 77");
    wait_photo(&tg, mark, "Flat 77 &amp; terrace</a></b>");
    // Old buttons (from before a restart) say so.
    let mark = tg.calls().len();
    tg.user_taps(ME, "qv:5:0:0");
    tg.wait_for(mark, "toast", |m, b| {
        m == "answerCallbackQuery" && b["text"].as_str().unwrap().contains("expired")
    });

    // Bad arguments are explained.
    let mark = tg.calls().len();
    tg.user_says(ME, "/prices");
    tg.wait_message(mark, ME, "Usage: /prices");

    // The 💶 button on a flexible alert prices that listing for the search's
    // month and lengths.
    let link = format!(
        "https://www.airbnb.com/s/Barcelona/homes?adults=2&date_picker_type=flexible_dates\
         &flexible_trip_dates%5B%5D={name}&flexible_trip_lengths%5B%5D=weekend_trip"
    );
    let mark = tg.calls().len();
    tg.user_says(ME, &link);
    tg.wait_message(mark, ME, "is live");
    airbnb.add(5);
    let mark = tg.calls().len();
    tg.user_says(ME, "/check");
    let (_, photo) = tg.wait_for(mark, "photo for 5", |m, b| {
        m == "sendPhoto" && text(b).contains("/rooms/5")
    });
    let rows = photo["reply_markup"]["inline_keyboard"].as_array().unwrap();
    assert_eq!(rows[1][0]["text"], "💶 Prices for these dates");
    let data = rows[1][0]["callback_data"].as_str().unwrap().to_string();
    assert_eq!(data, "pr:1:5");
    let mark = tg.calls().len();
    tg.user_taps(ME, &data);
    tg.wait_for(mark, "toast", |m, b| {
        m == "answerCallbackQuery" && b["text"] == "Getting prices…"
    });
    let result = wait_photo(&tg, mark, "Flat 5 &amp; terrace</a></b>");
    let body = text(&result);
    assert!(
        body.contains(&format!("{mon} {y} · 2 nights · 2 adults")),
        "{body}"
    );
    assert!(body.contains(&euros(2 * common::nightly(5) + 50)), "{body}");
    // A tap on a search that is gone.
    let mark = tg.calls().len();
    tg.user_taps(ME, "pr:9:5");
    tg.wait_for(mark, "toast", |m, b| {
        m == "answerCallbackQuery" && b["text"] == "That search no longer exists"
    });
    bot.stop();
}

/// Waits for a sendPhoto whose caption contains `needle`.
fn wait_photo(tg: &FakeTelegram, skip: usize, needle: &str) -> Value {
    tg.wait_for(skip, needle, |m, b| {
        m == "sendPhoto" && text(b).contains(needle)
    })
    .1
}

/// "€1,112" as the report formats amounts.
fn euros(v: u64) -> String {
    let d = v.to_string();
    let mut out = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("€{out}")
}
