//! Test helpers: a tiny HTTP server used to fake Airbnb, proxies and the
//! Telegram Bot API.
#![allow(dead_code)]

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    /// The request target as sent: a path, or an absolute URL for proxy requests.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    /// The body as JSON; a multipart/form-data upload becomes an object of
    /// its fields (numbers and JSON parsed), with each file as
    /// {"file_name", "content_type", "size", "bytes"}.
    pub fn json(&self) -> Value {
        match self.form() {
            Some(v) => v,
            None => serde_json::from_slice(&self.body).unwrap_or(Value::Null),
        }
    }

    fn form(&self) -> Option<Value> {
        let ct = self.header("Content-Type")?;
        let boundary = ct.strip_prefix("multipart/form-data; boundary=")?;
        let sep = format!("--{boundary}");
        let mut out = serde_json::Map::new();
        let body = &self.body;
        let find = |hay: &[u8], needle: &[u8], from: usize| {
            hay[from..]
                .windows(needle.len())
                .position(|w| w == needle)
                .map(|p| p + from)
        };
        let mut pos = find(body, sep.as_bytes(), 0)? + sep.len();
        loop {
            if body[pos..].starts_with(b"--") {
                break;
            }
            pos += 2; // CRLF after the boundary
            let head_end = find(body, b"\r\n\r\n", pos)?;
            let head = String::from_utf8_lossy(&body[pos..head_end]).to_string();
            let start = head_end + 4;
            let next = find(body, format!("\r\n{sep}").as_bytes(), start)?;
            let content = &body[start..next];
            let attr = |key: &str| {
                let k = format!("{key}=\"");
                let i = head.find(&k)? + k.len();
                Some(head[i..i + head[i..].find('"')?].to_string())
            };
            let name = attr("name")?;
            let value = match attr("filename") {
                Some(file_name) => {
                    let content_type = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Type: "))
                        .unwrap_or_default();
                    json!({
                        "file_name": file_name,
                        "content_type": content_type,
                        "size": content.len(),
                        "bytes": base64::engine::general_purpose::STANDARD.encode(content),
                    })
                }
                None => {
                    let text = String::from_utf8_lossy(content).to_string();
                    serde_json::from_str::<Value>(&text)
                        .ok()
                        .filter(|v| v.is_number() || v.is_object() || v.is_array())
                        .unwrap_or(Value::String(text))
                }
            };
            out.insert(name, value);
            pos = next + 2 + sep.len();
        }
        Some(Value::Object(out))
    }
    /// Query parameter from the target.
    pub fn query(&self, key: &str) -> Option<String> {
        let full = if self.target.starts_with("http") {
            self.target.clone()
        } else {
            format!("http://x{}", self.target)
        };
        url::Url::parse(&full)
            .ok()?
            .query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn html(body: impl Into<String>) -> Response {
        Response::with("text/html; charset=utf-8", 200, body.into().into_bytes())
    }
    pub fn json(v: Value) -> Response {
        Response::with("application/json", 200, v.to_string().into_bytes())
    }
    pub fn status(code: u16, body: &str) -> Response {
        Response::with("text/plain", code, body.as_bytes().to_vec())
    }
    pub fn redirect(location: &str) -> Response {
        let mut r = Response::status(302, "");
        r.headers.push(("Location".into(), location.into()));
        r
    }
    fn with(content_type: &str, status: u16, body: Vec<u8>) -> Response {
        Response {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body,
        }
    }
}

type Handler = dyn Fn(&Request) -> Response + Send + Sync;

pub struct MockServer {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    pub fn start(handler: impl Fn(&Request) -> Response + Send + Sync + 'static) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Arc<Handler> = Arc::new(handler);
        {
            let (requests, stop) = (requests.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (handler, requests) = (handler.clone(), requests.clone());
                            std::thread::spawn(move || serve(stream, &*handler, &requests));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        }
        MockServer {
            port,
            requests,
            stop,
        }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve(stream: TcpStream, handler: &Handler, requests: &Mutex<Vec<Request>>) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        if let Some((k, v)) = h.trim_end().split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    let _ = reader.read_exact(&mut body);
    let req = Request {
        method,
        target,
        headers,
        body,
    };
    requests.lock().unwrap().push(req.clone());
    let resp = handler(&req);
    let mut out = stream;
    let mut head = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.body.len()
    );
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = out.write_all(head.as_bytes());
    let _ = out.write_all(&resp.body);
    let _ = out.flush();
}

// ---------------------------------------------------------------- Airbnb

pub fn global_id(id: u64) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("DemandStayListing:{id}"))
}

/// One search result shaped like Airbnb's current StaySearchResult.
pub fn stay(id: u64) -> Value {
    json!({
        "__typename": "StaySearchResult",
        "avgRatingA11yLabel": "4.9 out of 5 average rating",
        "avgRatingLocalized": "4.9",
        "structuredDisplayPrice": {
            "primaryLine": {
                "__typename": "QualifiedDisplayPriceLine",
                "price": format!("€{}", 100 + id),
                "qualifier": "for 5 nights"
            },
            "secondaryLine": null
        },
        "title": null,
        "nameLocalized": {"localizedStringWithTranslationPreference": format!("Flat {id}")},
        "structuredContent": {
            "primaryLine": [{"body": "1,234 kilometres away", "type": "DISTANCE"}],
            "secondaryLine": [{"body": "10–15 Nov", "type": "DATE"}]
        },
        "contextualPictures": [{"picture": format!("https://a0.muscache.com/im/pictures/{id}.jpg")}],
        "demandStayListing": {"__typename": "DemandStayListing", "id": global_id(id)}
    })
}

/// Web API key the fake pages embed; the fake calendar API requires it.
pub const FAKE_API_KEY: &str = "fakeKey123";

/// `stay(id)` offered for specific dates, like Airbnb's `listingParamOverrides`.
pub fn stay_for(id: u64, checkin: &str, checkout: &str) -> Value {
    let mut v = stay(id);
    v["listingParamOverrides"] = json!({"checkin": checkin, "checkout": checkout, "adults": 2});
    v
}

/// Wraps a deferred-state JSON value in an HTML page like Airbnb serves.
pub fn wrap_state(state: &Value) -> String {
    format!(
        "<!doctype html><html><head><script>window.x = {{\"api_config\":{{\"key\":\"{FAKE_API_KEY}\"}}}};</script>\
         <script id=\"data-injector-instances\" type=\"application/json\">{{\"a\":1}}</script>\
         </head><body><div id=\"root\"></div>\
         <script id=\"data-deferred-state-0\" data-deferred-state-0=\"true\" type=\"application/json\">{state}</script>\
         </body></html>"
    )
}

/// A search results page with the given listing ids and pagination cursors.
pub fn search_page(ids: &[u64], page_cursors: &[String]) -> String {
    search_page_of(ids.iter().map(|&id| stay(id)).collect(), page_cursors)
}

pub fn search_page_of(results: Vec<Value>, page_cursors: &[String]) -> String {
    let state = json!({
        "niobeClientData": [[
            "StaysSearch:{}",
            {"data": {"presentation": {"staysSearch": {
                "results": {
                    "searchResults": results,
                    "paginationInfo": {"__typename": "StaysSearchPaginationInfo", "pageCursors": page_cursors}
                }
            }}}}
        ]]
    });
    wrap_state(&state)
}

pub fn cursors(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("CURSOR{i}")).collect()
}

/// Fake Airbnb: listings split into pages of `per_page`, addressed by
/// `cursor`, plus the availability calendar API.
pub struct FakeAirbnb {
    pub server: MockServer,
    /// Listings offered for the searched dates.
    pub listings: Arc<Mutex<Vec<u64>>>,
    /// "Available for similar dates" padding, offered for 1–6 Dec instead.
    pub other_dates: Arc<Mutex<Vec<u64>>>,
    /// Listings whose calendar is fully booked.
    pub booked: Arc<Mutex<HashSet<u64>>>,
    /// When set, the calendar API fails with HTTP 500.
    pub calendar_down: Arc<Mutex<bool>>,
    /// Single booked days per listing ("YYYY-MM-DD").
    pub booked_days: Arc<Mutex<std::collections::HashMap<u64, HashSet<String>>>>,
    /// The price-quote query id Airbnb currently accepts (rotate to test
    /// the lookup of a new one).
    pub pdp_hash: Arc<Mutex<String>>,
    /// Answer price quotes with this status (e.g. 429) instead.
    pub quotes_fail_with: Arc<Mutex<Option<u16>>>,
    /// When set, every request gets this status code.
    pub fail_with: Arc<Mutex<Option<u16>>>,
}

impl FakeAirbnb {
    pub fn start(initial: &[u64], per_page: usize) -> FakeAirbnb {
        let listings = Arc::new(Mutex::new(initial.to_vec()));
        let other_dates = Arc::new(Mutex::new(Vec::new()));
        let booked = Arc::new(Mutex::new(HashSet::new()));
        let fail_with = Arc::new(Mutex::new(None));
        let calendar_down = Arc::new(Mutex::new(false));
        let booked_days = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let pdp_hash = Arc::new(Mutex::new(DEFAULT_PDP_HASH.to_string()));
        let quotes_fail_with = Arc::new(Mutex::new(None));
        let server = {
            let (listings, other_dates, booked, fail_with, calendar_down, booked_days) = (
                listings.clone(),
                other_dates.clone(),
                booked.clone(),
                fail_with.clone(),
                calendar_down.clone(),
                booked_days.clone(),
            );
            let (pdp_hash, quotes_fail_with) = (pdp_hash.clone(), quotes_fail_with.clone());
            MockServer::start(move |req| {
                if let Some(code) = *fail_with.lock().unwrap() {
                    return Response::status(code, "blocked");
                }
                if req.target.starts_with("/api/v3/PdpAvailabilityCalendar/") {
                    if *calendar_down.lock().unwrap() {
                        return Response::status(500, "oops");
                    }
                    return calendar(req, &booked.lock().unwrap(), &booked_days.lock().unwrap());
                }
                if let Some(rest) = req.target.strip_prefix("/api/v3/StaysPdpSections/") {
                    if let Some(code) = *quotes_fail_with.lock().unwrap() {
                        return Response::status(code, "slow down");
                    }
                    let hash = rest.split('?').next().unwrap_or("");
                    if hash != *pdp_hash.lock().unwrap() {
                        return Response::status(
                            404,
                            r#"{"errors":[{"message":"PersistedQueryNotFound"}]}"#,
                        );
                    }
                    return quote(req, &booked.lock().unwrap(), &booked_days.lock().unwrap());
                }
                if req.target == "/" {
                    return Response::html(
                        "<html><script src=\"https://a0.muscache.com/airbnb/static/packages/web/en/frontend/airmetro/browser/asyncRequire.ab12.js\"></script></html>",
                    );
                }
                if req.target.contains("/asyncRequire.") {
                    return Response::html(
                        r#"x={"a":"common/frontend/other.js","b":"en/frontend/gp-stays-pdp-route/routes/PdpPlatformRoute.cd34.js"}"#,
                    );
                }
                if req.target.contains("/PdpPlatformRoute.") {
                    return Response::html(format!(
                        "a={{name:'Other',type:'query',operationId:'{}'}};b={{name:'StaysPdpSections',type:'query',operationId:'{}'}}",
                        "0".repeat(64),
                        pdp_hash.lock().unwrap()
                    ));
                }
                if let Some(id) = req.target.strip_prefix("/rooms/") {
                    let id = id.split('?').next().unwrap_or("");
                    return Response::html(format!(
                        "<html><head><meta property=\"og:title\" content=\"Flat {id} &amp; terrace\"></head>\
                         <script>window.c={{\"api_config\":{{\"key\":\"{FAKE_API_KEY}\"}}}}</script></html>"
                    ));
                }
                let all = listings.lock().unwrap().clone();
                let pages = all.len().div_ceil(per_page).max(1);
                let cursors = cursors(pages);
                let page = req
                    .query("cursor")
                    .and_then(|c| cursors.iter().position(|x| *x == c))
                    .unwrap_or(0);
                let dates = req.query("checkin").zip(req.query("checkout"));
                let mut results: Vec<Value> = all
                    .iter()
                    .skip(page * per_page)
                    .take(per_page)
                    .map(|&id| match &dates {
                        Some((a, b)) => stay_for(id, a, b),
                        None => stay(id),
                    })
                    .collect();
                if page + 1 == pages {
                    for &id in other_dates.lock().unwrap().iter() {
                        results.push(stay_for(id, "2026-12-01", "2026-12-06"));
                    }
                }
                Response::html(search_page_of(results, &cursors))
            })
        };
        FakeAirbnb {
            server,
            listings,
            other_dates,
            booked,
            fail_with,
            calendar_down,
            booked_days,
            pdp_hash,
            quotes_fail_with,
        }
    }

    /// Price-quote requests (StaysPdpSections).
    pub fn quote_requests(&self) -> Vec<Request> {
        self.server
            .requests()
            .into_iter()
            .filter(|r| r.target.starts_with("/api/v3/StaysPdpSections/"))
            .collect()
    }

    /// Requests for search pages (not the calendar API).
    pub fn search_requests(&self) -> Vec<Request> {
        self.server
            .requests()
            .into_iter()
            .filter(|r| r.target.starts_with("/s/"))
            .collect()
    }

    pub fn calendar_requests(&self) -> Vec<Request> {
        self.server
            .requests()
            .into_iter()
            .filter(|r| r.target.starts_with("/api/v3/PdpAvailabilityCalendar/"))
            .collect()
    }

    pub fn add(&self, id: u64) {
        self.listings.lock().unwrap().push(id);
    }
}

// ---------------------------------------------------------------- Telegram

/// Fake Bot API: queue updates for getUpdates, inspect what the bot sent.
pub struct FakeTelegram {
    pub server: MockServer,
    updates: Arc<Mutex<VecDeque<Value>>>,
    next_update_id: AtomicI64,
}

pub const TOKEN: &str = "123:TEST-TOKEN";

impl FakeTelegram {
    pub fn start() -> FakeTelegram {
        let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
        let server = {
            let updates = updates.clone();
            let message_id = Arc::new(AtomicI64::new(1000));
            MockServer::start(move |req| {
                let Some(method) = req.target.strip_prefix(&format!("/bot{TOKEN}/")) else {
                    return Response::status(401, r#"{"ok":false,"description":"Unauthorized"}"#);
                };
                match method {
                    "getUpdates" => {
                        let offset = req.json()["offset"].as_i64().unwrap_or(0);
                        // Short long-poll so the bot loop doesn't spin.
                        let deadline = Instant::now() + Duration::from_millis(300);
                        loop {
                            let batch: Vec<Value> = {
                                let mut q = updates.lock().unwrap();
                                q.retain(|u| u["update_id"].as_i64().unwrap() >= offset);
                                q.iter().cloned().collect()
                            };
                            if !batch.is_empty() || Instant::now() > deadline {
                                return Response::json(json!({"ok": true, "result": batch}));
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    "getMe" => Response::json(
                        json!({"ok": true, "result": {"id": 1, "is_bot": true, "username": "fake_bot"}}),
                    ),
                    _ => {
                        let id = message_id.fetch_add(1, Ordering::Relaxed);
                        Response::json(json!({"ok": true, "result": {"message_id": id}}))
                    }
                }
            })
        };
        FakeTelegram {
            server,
            updates,
            next_update_id: AtomicI64::new(1),
        }
    }

    pub fn api_url(&self) -> String {
        self.server.url()
    }

    fn push(&self, mut update: Value) {
        let id = self.next_update_id.fetch_add(1, Ordering::Relaxed);
        update["update_id"] = json!(id);
        self.updates.lock().unwrap().push_back(update);
    }

    pub fn user_says(&self, user: i64, text: &str) {
        self.push(json!({"message": {
            "message_id": 1, "text": text,
            "chat": {"id": user, "type": "private"}, "from": {"id": user, "is_bot": false, "first_name": "U"}
        }}));
    }

    pub fn user_taps(&self, user: i64, data: &str) {
        self.push(json!({"callback_query": {
            "id": format!("cb{data}"), "data": data, "from": {"id": user, "is_bot": false, "first_name": "U"},
            "message": {"message_id": 77, "chat": {"id": user, "type": "private"}}
        }}));
    }

    /// Every Bot API call except getUpdates: (method, JSON body).
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.server
            .requests()
            .into_iter()
            .filter_map(|r| {
                let method = r.target.rsplit('/').next()?.to_string();
                (method != "getUpdates").then(|| (method, r.json()))
            })
            .collect()
    }

    /// Waits until a call matching `pred` shows up after the first `skip` calls.
    pub fn wait_for(
        &self,
        skip: usize,
        what: &str,
        pred: impl Fn(&str, &Value) -> bool,
    ) -> (String, Value) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(c) = self
                .calls()
                .into_iter()
                .skip(skip)
                .find(|(m, b)| pred(m, b))
            {
                return c;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; calls so far: {:#?}",
                self.calls()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for a sendMessage to `chat` whose text contains `needle`.
    pub fn wait_message(&self, skip: usize, chat: i64, needle: &str) -> Value {
        self.wait_for(
            skip,
            &format!("message to {chat} containing {needle:?}"),
            |m, b| {
                m == "sendMessage"
                    && b["chat_id"].as_i64() == Some(chat)
                    && b["text"].as_str().is_some_and(|t| t.contains(needle))
            },
        )
        .1
    }
}

pub fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("abn-it-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn temp_suffix() -> String {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    N.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Command for the built binary. `TEST_BIN_RUNNER` (e.g. `qemu-aarch64-static`)
/// runs it under an emulator when testing a cross-compiled build.
pub fn bin_command() -> std::process::Command {
    let exe = env!("CARGO_BIN_EXE_airbnb-notifier");
    match std::env::var("TEST_BIN_RUNNER") {
        Ok(runner) if !runner.is_empty() => {
            let mut c = std::process::Command::new(runner);
            c.arg(exe);
            c
        }
        _ => std::process::Command::new(exe),
    }
}

/// Fake PdpAvailabilityCalendar: `count` months from the requested one; every
/// day is free unless the listing or that day is booked. Requires the page's
/// API key.
pub fn calendar(
    req: &Request,
    booked: &HashSet<u64>,
    booked_days: &std::collections::HashMap<u64, HashSet<String>>,
) -> Response {
    if req.header("X-Airbnb-Api-Key") != Some(FAKE_API_KEY) {
        return Response::status(403, "bad key");
    }
    let vars: Value = serde_json::from_str(&req.query("variables").unwrap_or_default()).unwrap();
    let id: u64 = vars["request"]["listingId"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (mut year, mut month) = (
        vars["request"]["year"].as_i64().unwrap(),
        vars["request"]["month"].as_i64().unwrap(),
    );
    let count = vars["request"]["count"].as_i64().unwrap_or(2);
    let no_days = HashSet::new();
    let days_off = booked_days.get(&id).unwrap_or(&no_days);
    let mut months = Vec::new();
    for _ in 0..count {
        let days: Vec<Value> = (1..=31)
            .map(|d| {
                let date = format!("{year:04}-{month:02}-{d:02}");
                let free = !booked.contains(&id) && !days_off.contains(&date);
                json!({
                    "calendarDate": date,
                    "available": free,
                    "availableForCheckin": free,
                    "availableForCheckout": true,
                    "bookable": null,
                    "minNights": 1,
                    "maxNights": 365
                })
            })
            .collect();
        months.push(json!({"month": month, "year": year, "days": days}));
        month += 1;
        if month > 12 {
            month = 1;
            year += 1;
        }
    }
    Response::json(
        json!({"data": {"merlin": {"pdpAvailabilityCalendar": {"calendarMonths": months}}}}),
    )
}

/// The price-quote query id the bot starts with.
pub const DEFAULT_PDP_HASH: &str =
    "14623240152ebb78334527fc8c97b63c0c37729df8d1e7abeec6a0aa57dbf4f9";

/// Nightly price of a listing in the fake: €(100 + id % 100).
pub fn nightly(id: u64) -> u64 {
    100 + id % 100
}

/// Fake StaysPdpSections: the listing page's price box for the requested
/// stay. Total = nights × nightly + €50 cleaning; booked stays get
/// Airbnb's unavailability message. Requires the page's API key.
pub fn quote(
    req: &Request,
    booked: &HashSet<u64>,
    booked_days: &std::collections::HashMap<u64, HashSet<String>>,
) -> Response {
    if req.header("X-Airbnb-Api-Key") != Some(FAKE_API_KEY) {
        return Response::status(403, "bad key");
    }
    let body = req.json();
    let v = &body["variables"];
    let stay_listing = base64::engine::general_purpose::STANDARD
        .decode(v["id"].as_str().unwrap())
        .unwrap();
    let id: u64 = String::from_utf8(stay_listing).unwrap()["StayListing:".len()..]
        .parse()
        .unwrap();
    let (a, b) = (
        v["pdpSectionsRequest"]["checkIn"]
            .as_str()
            .unwrap()
            .to_string(),
        v["pdpSectionsRequest"]["checkOut"]
            .as_str()
            .unwrap()
            .to_string(),
    );
    let day = |s: &str| airbnb_notifier::airbnb::day_number(s).unwrap();
    let nights = day(&b) - day(&a);
    let no_days = HashSet::new();
    let off = booked_days.get(&id).unwrap_or(&no_days);
    let taken = booked.contains(&id)
        || (day(&a)..day(&b)).any(|d| off.contains(&airbnb_notifier::airbnb::date_string(d)));
    let section = if taken {
        json!({"localizedUnavailabilityMessage": "Those dates are not available"})
    } else {
        let rent = nightly(id) * nights as u64;
        json!({"structuredDisplayPrice": {
            "primaryLine": {"price": format!("€{}", rent + 50), "qualifier": format!("for {nights} nights")},
            "explanationData": {"priceDetails": [
                {"items": [
                    {"description": format!("{nights} nights x €{}.00", nightly(id)), "priceString": format!("€{rent}.00")},
                    {"description": "Cleaning fee", "priceString": "€50.00"}
                ]},
                {"items": [{"description": "Total", "priceString": format!("€{},00", rent + 50).replace(",00", ".00")}]}
            ]}
        }})
    };
    Response::json(
        json!({"data": {"presentation": {"stayProductDetailPage": {"sections": {
            "sections": [{"sectionId": "OTHER"}, {"sectionId": "BOOK_IT_SIDEBAR", "section": section}]
        }}}}}),
    )
}
