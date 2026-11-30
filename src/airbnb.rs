//! Fetches Airbnb search result pages and extracts listings.
//!
//! Airbnb server-renders search pages with the StaysSearch GraphQL response
//! embedded in `<script type="application/json">` blocks (e.g.
//! `data-deferred-state-0`). Rather than depending on the exact nesting, which
//! changes often, we walk every JSON block and pick up any object that looks
//! like a stay search result.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine;
use serde_json::Value;
use url::Url;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";

/// Query params that describe the page position rather than the search itself.
const PAGING_PARAMS: &[&str] = &[
    "cursor",
    "items_offset",
    "section_offset",
    "pagination_search",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listing {
    pub id: u64,
    pub title: String,
    pub name: String,
    pub details: String,
    pub price: String,
    pub rating: String,
    pub picture: Option<String>,
    /// The (check-in, check-out) this result is offered for. When Airbnb has
    /// few exact matches it pads results with places free on *other* dates
    /// ("available for similar dates"); those carry different dates here.
    pub dates: Option<(String, String)>,
}

impl Listing {
    /// Whether this result is for the searched dates (always true when the
    /// search has no fixed dates or the result carries none).
    pub fn matches_dates(&self, wanted: Option<&(String, String)>) -> bool {
        match (wanted, &self.dates) {
            (Some(w), Some(d)) => w == d,
            _ => true,
        }
    }
}

/// All listings of a search, and whether every result page was read. Only a
/// complete scan proves that a listing is gone.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Scan {
    pub listings: Vec<Listing>,
    pub complete: bool,
}

/// Calendar check of one listing for the searched dates.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Available,
    Unavailable(String),
    /// The check itself failed; the listing may or may not be free.
    Unknown(String),
}

/// Public web key of airbnb.com, used if none is found in a fetched page.
const FALLBACK_API_KEY: &str = "d306zoyjsyarp7ifhu67rjxn52tv0t20";
/// Persisted query id of the listing availability calendar.
/// Persisted query id of the listing page sections, which carry price
/// quotes. Airbnb rotates it; `refresh_pdp_hash` finds the current one.
const PDP_QUERY_HASH: &str = "14623240152ebb78334527fc8c97b63c0c37729df8d1e7abeec6a0aa57dbf4f9";
/// Where the web app's code is served from (for finding the current id).
const STATIC_HOST: &str = "https://a0.muscache.com";
const CALENDAR_QUERY_HASH: &str =
    "8f08e03c7bd16fcad3c92a3592c19a8b559a0d0855a84028d1163d4733ed9ade";

#[derive(Debug, Default)]
pub struct Page {
    pub listings: Vec<Listing>,
    /// `paginationInfo.nextPageCursor`, when Airbnb provides it.
    pub next_cursor: Option<String>,
    /// `paginationInfo.pageCursors`: one cursor per result page, first page first.
    pub page_cursors: Vec<String>,
}

impl Page {
    /// The cursor of the page after the one fetched with `current`.
    pub fn cursor_after(&self, current: Option<&str>) -> Option<String> {
        if let Some(c) = &self.next_cursor {
            return Some(c.clone());
        }
        let next = match current {
            None => 1,
            Some(cur) => self.page_cursors.iter().position(|c| c == cur)? + 1,
        };
        self.page_cursors.get(next).cloned()
    }
}

pub struct Fetcher {
    /// (label for logs, agent). One per proxy, or a single direct agent.
    agents: Vec<(String, ureq::Agent)>,
    current: AtomicUsize,
    /// Replaces scheme/host/port of search URLs when fetching (for tests).
    origin: Option<Url>,
    /// Base pause between result pages; a random 0–2s is added.
    page_delay: Duration,
    /// Web API key seen in the latest search page.
    api_key: std::sync::Mutex<Option<String>>,
    /// Current price-quote query id.
    pdp_hash: std::sync::Mutex<String>,
}

/// Who is travelling; read from a listing or search link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guests {
    pub adults: u32,
    pub children: u32,
    pub infants: u32,
    pub pets: u32,
}

impl Guests {
    /// `adults`, `children`, `infants`, `pets` (or `guests` minus children).
    pub fn from_url(url: &str) -> Guests {
        let u = Url::parse(url).ok();
        let get = |k: &str| -> Option<u32> {
            u.as_ref()?
                .query_pairs()
                .find(|(q, _)| q == k)
                .and_then(|(_, v)| v.parse().ok())
        };
        let children = get("children").unwrap_or(0);
        let adults = get("adults")
            .or_else(|| get("guests").map(|g| g.saturating_sub(children)))
            .unwrap_or(1)
            .max(1);
        Guests {
            adults,
            children,
            infants: get("infants").unwrap_or(0),
            pets: get("pets").unwrap_or(0),
        }
    }

    /// "4 adults, 1 child, 1 infant".
    pub fn label(&self) -> String {
        let part = |n: u32, one: &str, many: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {many}")),
        };
        [
            part(self.adults, "adult", "adults"),
            part(self.children, "child", "children"),
            part(self.infants, "infant", "infants"),
            part(self.pets, "pet", "pets"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// Link to book `stay` of listing `id` on `host` for these guests.
    pub fn booking_url(&self, host: &str, id: u64, stay: &(String, String)) -> String {
        let mut u = Url::parse(&format!("https://{host}/rooms/{id}")).expect("valid url");
        u.query_pairs_mut()
            .append_pair("check_in", &stay.0)
            .append_pair("check_out", &stay.1)
            .append_pair("adults", &self.adults.to_string())
            .append_pair("children", &self.children.to_string())
            .append_pair("infants", &self.infants.to_string())
            .append_pair("pets", &self.pets.to_string());
        u.to_string()
    }
}

impl Fetcher {
    pub fn new(proxies: &[String]) -> Result<Fetcher> {
        let builder = || {
            ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(40))
                .redirects(8)
                .user_agent(USER_AGENT)
        };
        let mut agents = Vec::new();
        for p in proxies {
            validate_proxy(p)?;
            let proxy =
                ureq::Proxy::new(p).map_err(|e| anyhow!("bad proxy '{}': {e}", redact(p)))?;
            agents.push((redact(p), builder().proxy(proxy).build()));
        }
        if agents.is_empty() {
            agents.push(("direct".to_string(), builder().build()));
        }
        Ok(Fetcher {
            agents,
            current: AtomicUsize::new(0),
            origin: None,
            page_delay: Duration::from_millis(1500),
            api_key: std::sync::Mutex::new(None),
            pdp_hash: std::sync::Mutex::new(PDP_QUERY_HASH.to_string()),
        })
    }

    /// Sends search requests to `origin` (e.g. `http://127.0.0.1:8080`) instead
    /// of Airbnb. Used by tests.
    pub fn with_origin(mut self, origin: &str) -> Result<Fetcher> {
        self.origin = Some(Url::parse(origin).map_err(|e| anyhow!("bad origin '{origin}': {e}"))?);
        Ok(self)
    }

    pub fn with_page_delay(mut self, delay: Duration) -> Fetcher {
        self.page_delay = delay;
        self
    }

    /// Politeness pause between requests (page delay plus up to 2s of jitter).
    pub fn pause(&self) {
        if !self.page_delay.is_zero() {
            std::thread::sleep(self.page_delay + Duration::from_millis(crate::util::jitter(2000)));
        }
    }

    /// Runs `f` with the current agent; on failure rotates to the next proxy
    /// and retries, trying each agent at most once.
    fn with_rotation<T>(&self, mut f: impl FnMut(&ureq::Agent) -> Result<T>) -> Result<T> {
        let n = self.agents.len();
        let mut last_err = None;
        for _ in 0..n {
            let idx = self.current.load(Ordering::Relaxed) % n;
            let (label, agent) = &self.agents[idx];
            match f(agent) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if n > 1 {
                        log::warn!("request via {label} failed: {e:#}; rotating proxy");
                    }
                    self.current.store((idx + 1) % n, Ordering::Relaxed);
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no agents")))
    }

    fn get_html(agent: &ureq::Agent, url: &str) -> Result<(String, String)> {
        let resp = agent
            .get(url)
            .set(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .set("Accept-Language", "en-US,en;q=0.9")
            .set("Cache-Control", "no-cache")
            .call()
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => anyhow!("HTTP {code} from Airbnb"),
                ureq::Error::Transport(t) => anyhow!("network error: {t}"),
            })?;
        let final_url = resp.get_url().to_string();
        let body = resp.into_string()?;
        Ok((final_url, body))
    }

    /// Turns whatever the user pasted (a search URL, an app share link, a
    /// short link) into a canonical Airbnb search URL.
    pub fn resolve(&self, raw: &str) -> Result<String> {
        let url = Url::parse(raw.trim()).map_err(|_| anyhow!("that doesn't look like a link"))?;
        if is_search_url(&url) {
            return Ok(normalize(&url));
        }
        let (final_url, body) = self.with_rotation(|a| Self::get_html(a, url.as_str()))?;
        if let Ok(u) = Url::parse(&final_url)
            && is_search_url(&u)
        {
            return Ok(normalize(&u));
        }
        if let Some(u) = find_search_url_in_text(&body) {
            return Ok(normalize(&u));
        }
        Err(anyhow!(
            "this isn't an Airbnb search link. Open Airbnb, set your filters, then share/copy the \
             link of the results page (it contains /s/…/homes)"
        ))
    }

    pub fn fetch_page(&self, search_url: &str, cursor: Option<&str>) -> Result<Page> {
        let url = page_url(search_url, cursor, self.origin.as_ref())?;
        let (_, html) = self.with_rotation(|a| {
            let (u, html) = Self::get_html(a, &url)?;
            // A page without search data usually means a captcha/block page,
            // so it is worth retrying via another proxy.
            if !html.contains("StaySearchResult") && !html.contains("staysSearch") {
                return Err(anyhow!(
                    "no search data in the page (blocked, captcha, or Airbnb changed its format)"
                ));
            }
            Ok((u, html))
        })?;
        if let Some(key) = find_api_key(&html) {
            *self.api_key.lock().unwrap() = Some(key);
        }
        parse_page(&html)
    }

    /// Fetches up to `max_pages` pages and returns all unique listings.
    pub fn fetch_all(&self, search_url: &str, max_pages: u32) -> Result<Scan> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut complete = false;
        for page_no in 0..max_pages {
            if page_no > 0 {
                self.pause();
            }
            let mut page = self.fetch_page(search_url, cursor.as_deref())?;
            let before = out.len();
            for l in std::mem::take(&mut page.listings) {
                if seen.insert(l.id) {
                    out.push(l);
                }
            }
            log::debug!("page {}: {} new listings", page_no + 1, out.len() - before);
            // Stop when there is no next page, or when a page brought nothing new
            // (protects against cursors that loop).
            match page.cursor_after(cursor.as_deref()) {
                Some(c) if out.len() > before && Some(&c) != cursor.as_ref() => cursor = Some(c),
                _ => {
                    complete = true;
                    break;
                }
            }
        }
        Ok(Scan {
            listings: out,
            complete,
        })
    }

    /// Checks the listing's live calendar for the searched stay. Search
    /// results can lag behind bookings; the calendar is what booking uses.
    pub fn verify(&self, search_url: &str, listing_id: u64, stay: &(String, String)) -> Verdict {
        let Some((year, month, _)) = parse_date(&stay.0) else {
            return Verdict::Unknown("bad date".into());
        };
        match self.fetch_calendar(search_url, listing_id, year, month, 2) {
            Ok(json) => judge_calendar(&json, &stay.0, &stay.1),
            Err(e) => Verdict::Unknown(format!("{e:#}")),
        }
    }

    /// Base URL for API calls: the origin override, or `https://{host}`.
    fn api_base(&self, host: &str) -> Result<Url> {
        match &self.origin {
            Some(o) => Ok(o.clone()),
            None => Ok(Url::parse(&format!("https://{host}"))?),
        }
    }

    fn api_key(&self) -> String {
        self.api_key
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| FALLBACK_API_KEY.to_string())
    }

    /// Opens the listing page: remembers its API key and returns the
    /// listing's name, if the page shows one.
    pub fn listing_page(&self, host: &str, id: u64) -> Result<Option<String>> {
        let mut u = self.api_base(host)?;
        u.set_path(&format!("/rooms/{id}"));
        let (_, html) = self.with_rotation(|a| Self::get_html(a, u.as_str()))?;
        if let Some(key) = find_api_key(&html) {
            *self.api_key.lock().unwrap() = Some(key);
        }
        Ok(og_title(&html))
    }

    /// Asks Airbnb what booking `stay` would cost (the listing page's price
    /// box). If Airbnb rejects the query id, the current one is looked up
    /// once and the request repeated.
    pub fn quote(
        &self,
        host: &str,
        id: u64,
        stay: &(String, String),
        guests: &Guests,
    ) -> Result<Value> {
        match self.quote_once(host, id, stay, guests) {
            Err(QuoteFailure::StaleQuery(why)) => {
                let fresh = self
                    .refresh_pdp_hash()
                    .map_err(|e| anyhow!("{why}; finding the current query id failed: {e:#}"))?;
                log::info!("price query id changed to {fresh}");
                *self.pdp_hash.lock().unwrap() = fresh;
                match self.quote_once(host, id, stay, guests) {
                    Ok(v) => Ok(v),
                    Err(QuoteFailure::StaleQuery(why)) | Err(QuoteFailure::Other(why)) => {
                        Err(anyhow!("{why}"))
                    }
                }
            }
            Err(QuoteFailure::Other(why)) => Err(anyhow!("{why}")),
            Ok(v) => Ok(v),
        }
    }

    fn quote_once(
        &self,
        host: &str,
        id: u64,
        stay: &(String, String),
        guests: &Guests,
    ) -> Result<Value, QuoteFailure> {
        let hash = self.pdp_hash.lock().unwrap().clone();
        let mut u = self
            .api_base(host)
            .map_err(|e| QuoteFailure::Other(format!("{e:#}")))?;
        u.set_path(&format!("/api/v3/StaysPdpSections/{hash}"));
        u.query_pairs_mut()
            .append_pair("operationName", "StaysPdpSections")
            .append_pair("locale", "en")
            .append_pair("currency", "EUR");
        let body = pdp_request(id, stay, guests, &hash);
        let key = self.api_key();
        let referer = format!("https://{host}/rooms/{id}");
        let result = self.with_rotation(|agent| {
            let resp = agent
                .post(u.as_str())
                .set("Accept", "application/json")
                .set("X-Airbnb-Api-Key", &key)
                .set("X-Airbnb-Operation-Id", "StaysPdpSections")
                .set("X-Airbnb-GraphQL-Platform", "web")
                .set("X-Airbnb-GraphQL-Platform-Client", "minimalist-niobe")
                .set("X-Airbnb-Supports-Airlock-V2", "true")
                .set("X-CSRF-Without-Token", "1")
                .set("Referer", &referer)
                .send_json(body.clone());
            match resp {
                Ok(r) => Ok(Ok(r.into_json::<Value>()?)),
                // Not worth another proxy: the request itself is outdated.
                Err(ureq::Error::Status(code @ (400 | 404), _)) => Ok(Err(code)),
                Err(ureq::Error::Status(code, _)) => Err(anyhow!("price: HTTP {code}")),
                Err(ureq::Error::Transport(t)) => Err(anyhow!("price: network error: {t}")),
            }
        });
        match result {
            Ok(Ok(json)) => {
                if json
                    .pointer("/data/presentation")
                    .is_some_and(|p| !p.is_null())
                {
                    return Ok(json);
                }
                let msg = json
                    .pointer("/errors/0/message")
                    .and_then(Value::as_str)
                    .unwrap_or("empty response")
                    .to_string();
                Err(QuoteFailure::StaleQuery(format!("price: {msg}")))
            }
            Ok(Err(code)) => Err(QuoteFailure::StaleQuery(format!("price: HTTP {code}"))),
            Err(e) => Err(QuoteFailure::Other(format!("{e:#}"))),
        }
    }

    /// Finds the current price-quote query id in Airbnb's web app code:
    /// home page → loader bundle → listing-page chunk → operationId.
    pub fn refresh_pdp_hash(&self) -> Result<String> {
        let home = match &self.origin {
            Some(o) => o.to_string(),
            // airbnb.com may answer with a regional hand-off page; .ca does not.
            None => "https://www.airbnb.ca/".to_string(),
        };
        let statics = match &self.origin {
            Some(o) => o.as_str().trim_end_matches('/').to_string(),
            None => STATIC_HOST.to_string(),
        };
        let get = |url: &str| {
            self.with_rotation(|a| Self::get_html(a, url))
                .map(|(_, b)| b)
        };
        let page = get(&home)?;
        let bundle = find_asset(&page, "/frontend/airmetro/browser/asyncRequire.")
            .ok_or_else(|| anyhow!("loader bundle not found"))?;
        let bundle_url = match bundle.strip_prefix(STATIC_HOST) {
            Some(path) => format!("{statics}{path}"),
            None => bundle,
        };
        let loader = get(&bundle_url)?;
        let chunk = find_relative_asset(
            &loader,
            "frontend/gp-stays-pdp-route/routes/PdpPlatformRoute",
        )
        .ok_or_else(|| anyhow!("listing page chunk not found"))?;
        let code = get(&format!("{statics}/airbnb/static/packages/web/{chunk}"))?;
        operation_id(&code, "StaysPdpSections").ok_or_else(|| anyhow!("query id not found"))
    }

    /// Every stay of a flexible search that the listing's calendar allows:
    /// (check-in day number, nights), check-ins within the search's months.
    pub fn free_stays(
        &self,
        search_url: &str,
        listing_id: u64,
        flex: &Flex,
        today: i64,
    ) -> Result<Vec<(i64, u32)>, String> {
        self.calendar_view(search_url, listing_id, flex, today)
            .map(|(stays, _)| stays)
    }

    /// The listing's calendar for a flexible search: every bookable stay
    /// (as `free_stays`), and for each night of the months whether it is free.
    #[allow(clippy::type_complexity)]
    pub fn calendar_view(
        &self,
        search_url: &str,
        listing_id: u64,
        flex: &Flex,
        today: i64,
    ) -> Result<(Vec<(i64, u32)>, std::collections::BTreeMap<i64, bool>), String> {
        let (Some(&(y1, m1)), Some(&(y2, m2))) = (flex.months.first(), flex.months.last()) else {
            return Err("no months to check".into());
        };
        // One extra month for the check-out day after the last month.
        let count = ((y2 - y1) * 12 + m2 as i64 - m1 as i64 + 2).clamp(1, 12);
        let json = self
            .fetch_calendar(search_url, listing_id, y1, m1, count)
            .map_err(|e| format!("{e:#}"))?;
        let stays = stays_in_calendar(&json, flex, today)?;
        Ok((stays, nights_in_calendar(&json, flex)))
    }

    fn fetch_calendar(
        &self,
        search_url: &str,
        listing_id: u64,
        year: i64,
        month: u32,
        count: i64,
    ) -> Result<Value> {
        let mut u = match &self.origin {
            Some(o) => o.clone(),
            None => {
                let s = Url::parse(search_url)?;
                Url::parse(&format!(
                    "https://{}",
                    s.host_str().unwrap_or("www.airbnb.com")
                ))?
            }
        };
        u.set_path(&format!(
            "/api/v3/PdpAvailabilityCalendar/{CALENDAR_QUERY_HASH}"
        ));
        let variables = serde_json::json!({"request": {
            "count": count, "listingId": listing_id.to_string(), "month": month, "year": year
        }});
        let extensions = serde_json::json!({"persistedQuery": {
            "version": 1, "sha256Hash": CALENDAR_QUERY_HASH
        }});
        u.query_pairs_mut()
            .append_pair("operationName", "PdpAvailabilityCalendar")
            .append_pair("locale", "en")
            .append_pair("currency", "USD")
            .append_pair("variables", &variables.to_string())
            .append_pair("extensions", &extensions.to_string());
        let key = self
            .api_key
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| FALLBACK_API_KEY.to_string());
        self.with_rotation(|agent| {
            let resp = agent
                .get(u.as_str())
                .set("Accept", "application/json")
                .set("X-Airbnb-Api-Key", &key)
                .call()
                .map_err(|e| match e {
                    ureq::Error::Status(code, _) => anyhow!("calendar: HTTP {code}"),
                    ureq::Error::Transport(t) => anyhow!("calendar: network error: {t}"),
                })?;
            Ok(resp.into_json::<Value>()?)
        })
    }
}

type Days<'a> = HashMap<&'a str, &'a Value>;

fn calendar_days(json: &Value) -> Option<Days<'_>> {
    let months = json
        .pointer("/data/merlin/pdpAvailabilityCalendar/calendarMonths")
        .and_then(Value::as_array)?;
    Some(
        months
            .iter()
            .filter_map(|m| m.get("days").and_then(Value::as_array))
            .flatten()
            .filter_map(|d| Some((d.get("calendarDate")?.as_str()?, d)))
            .collect(),
    )
}

/// Decides from a PdpAvailabilityCalendar response whether the stay
/// `checkin`..`checkout` (YYYY-MM-DD) can be booked.
pub fn judge_calendar(json: &Value, checkin: &str, checkout: &str) -> Verdict {
    let Some(days) = calendar_days(json) else {
        return Verdict::Unknown("calendar: unexpected response".into());
    };
    let (Some(start), Some(end)) = (day_number(checkin), day_number(checkout)) else {
        return Verdict::Unknown("calendar: bad dates".into());
    };
    stay_check(&days, start, end)
}

/// The booking rules for one stay (day numbers), as Airbnb applies them.
fn stay_check(days: &Days, start: i64, end: i64) -> Verdict {
    let (checkin, checkout) = (date_string(start), date_string(end));
    let nights = end - start;
    let flag = |d: &Value, k: &str| d.get(k).and_then(Value::as_bool);

    let Some(first) = days.get(checkin.as_str()) else {
        return Verdict::Unknown("calendar: check-in day missing".into());
    };
    if flag(first, "availableForCheckin") == Some(false) || flag(first, "bookable") == Some(false) {
        return Verdict::Unavailable(format!("no check-in on {checkin}"));
    }
    if let Some(min) = first.get("minNights").and_then(Value::as_i64)
        && nights < min
    {
        return Verdict::Unavailable(format!("minimum stay is {min} nights"));
    }
    if let Some(max) = first.get("maxNights").and_then(Value::as_i64)
        && max > 0
        && nights > max
    {
        return Verdict::Unavailable(format!("maximum stay is {max} nights"));
    }
    for n in start..end {
        let date = date_string(n);
        match days.get(date.as_str()) {
            None => return Verdict::Unknown(format!("calendar: {date} missing")),
            Some(d) if flag(d, "available") == Some(false) => {
                return Verdict::Unavailable(format!("{date} is booked"));
            }
            Some(_) => {}
        }
    }
    if let Some(last) = days.get(checkout.as_str())
        && flag(last, "availableForCheckout") == Some(false)
    {
        return Verdict::Unavailable(format!("no check-out on {checkout}"));
    }
    Verdict::Available
}

/// All bookable stays of `flex` in a calendar response: check-in from
/// `today` on, every night within the search's months (check-out at the
/// latest on the day after), `min_nights..=max_nights` long.
pub fn stays_in_calendar(json: &Value, flex: &Flex, today: i64) -> Result<Vec<(i64, u32)>, String> {
    let days = calendar_days(json).ok_or("calendar: unexpected response")?;
    let mut out = Vec::new();
    let mut seen_any = false;
    for &(y, m) in &flex.months {
        let (first, next) = month_bounds(y, m);
        for d in first.max(today)..next {
            if !days.contains_key(date_string(d).as_str()) {
                continue;
            }
            seen_any = true;
            for n in flex.min_nights..=flex.max_nights {
                let end = d + n as i64;
                if flex.contains_nights(d, end) && stay_check(&days, d, end) == Verdict::Available {
                    out.push((d, n));
                }
            }
        }
    }
    if !seen_any {
        return Err("calendar: the search's months are missing".into());
    }
    Ok(out)
}

/// For each night of the search's months that the calendar covers: free?
pub fn nights_in_calendar(json: &Value, flex: &Flex) -> std::collections::BTreeMap<i64, bool> {
    let mut out = std::collections::BTreeMap::new();
    let Some(days) = calendar_days(json) else {
        return out;
    };
    for &(y, m) in &flex.months {
        let (first, next) = month_bounds(y, m);
        for d in first..next {
            if let Some(v) = days.get(date_string(d).as_str()) {
                out.insert(
                    d,
                    v.get("available").and_then(Value::as_bool) != Some(false),
                );
            }
        }
    }
    out
}

/// Day numbers of the first day of a month and of the next month.
pub fn month_bounds(y: i64, m: u32) -> (i64, i64) {
    let first = day_number(&format!("{y:04}-{m:02}-01")).expect("valid date");
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    let next = day_number(&format!("{ny:04}-{nm:02}-01")).expect("valid date");
    (first, next)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_NAMES: [&str; 12] = [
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

/// A flexible search ("a week in December"): which months, how many nights.
#[derive(Debug, Clone, PartialEq)]
pub struct Flex {
    /// (year, month), in order.
    pub months: Vec<(i64, u32)>,
    pub min_nights: u32,
    pub max_nights: u32,
}

impl Flex {
    /// Whether every night of `start..end` falls in one of the months.
    pub fn contains_nights(&self, start: i64, end: i64) -> bool {
        (start..end).all(|night| {
            self.months.iter().any(|&(y, m)| {
                let (a, b) = month_bounds(y, m);
                (a..b).contains(&night)
            })
        })
    }

    /// Day numbers of every day of the months, in order.
    pub fn days(&self) -> Vec<i64> {
        self.months
            .iter()
            .flat_map(|&(y, m)| {
                let (a, b) = month_bounds(y, m);
                a..b
            })
            .collect()
    }
}

/// Reads a flexible-dates search URL. Months named without a year mean
/// their next occurrence from `today` (a day number); no months means the
/// coming three. `None` for searches with fixed dates or no flexibility.
pub fn flexible(search_url: &str, today: i64) -> Option<Flex> {
    if search_dates(search_url).is_some() {
        return None;
    }
    let u = Url::parse(search_url).ok()?;
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let values = |key: &str| -> Vec<&str> {
        pairs
            .iter()
            .filter(|(k, _)| k == key || k == &format!("{key}[]"))
            .map(|(_, v)| v.as_str())
            .collect()
    };
    let is_flexible = values("date_picker_type").contains(&"flexible_dates")
        || !values("flexible_trip_dates").is_empty();
    if !is_flexible {
        return None;
    }
    let (ty, tm, _) = parse_date(&date_string(today))?;
    let mut months: Vec<(i64, u32)> = values("flexible_trip_dates")
        .iter()
        .filter_map(|v| {
            let m = MONTH_NAMES.iter().position(|n| n.eq_ignore_ascii_case(v))? as u32 + 1;
            Some(if m >= tm { (ty, m) } else { (ty + 1, m) })
        })
        .collect();
    if months.is_empty() {
        months = (0..3)
            .map(|i| {
                let k = tm - 1 + i;
                (ty + (k / 12) as i64, k % 12 + 1)
            })
            .collect();
    }
    months.sort();
    months.dedup();
    let lengths: Vec<(u32, u32)> = values("flexible_trip_lengths")
        .iter()
        .filter_map(|v| match *v {
            "weekend_trip" => Some((2, 2)),
            "one_week" => Some((7, 7)),
            "one_month" => Some((28, 28)),
            _ => None,
        })
        .collect();
    let (min_nights, max_nights) = if lengths.is_empty() {
        (7, 7)
    } else {
        (
            lengths.iter().map(|l| l.0).min()?,
            lengths.iter().map(|l| l.1).max()?,
        )
    };
    Some(Flex {
        months,
        min_nights,
        max_nights,
    })
}

/// "Dec 2026 · 7 nights", "Dec 2026, Jan 2027 · 5–15 nights".
pub fn flex_label(flex: &Flex) -> String {
    let months: Vec<String> = flex
        .months
        .iter()
        .map(|(y, m)| format!("{} {y}", MONTHS[*m as usize - 1]))
        .collect();
    format!(
        "{} · {}",
        months.join(", "),
        nights_label(flex.min_nights, flex.max_nights)
    )
}

fn nights_label(a: u32, b: u32) -> String {
    match (a, b) {
        (1, 1) => "1 night".into(),
        (a, b) if a == b => format!("{a} nights"),
        (a, b) => format!("{a}–{b} nights"),
    }
}

/// Summarizes free stays as blocks of free nights, e.g. "Dec 1–16, out
/// Dec 17: any 5–15-night stay". Stays that touch or overlap form one
/// block; "any" means every check-in day works for every length that fits.
/// At most `max_lines`.
pub fn stays_summary(stays: &[(i64, u32)], max_lines: usize) -> Vec<String> {
    let mut sorted: Vec<(i64, i64, u32)> =
        stays.iter().map(|&(d, n)| (d, d + n as i64, n)).collect();
    sorted.sort();
    // (first night, check-out, stays in the block)
    type Block = (i64, i64, Vec<(i64, u32)>);
    let mut blocks: Vec<Block> = Vec::new();
    for (a, b, n) in sorted {
        match blocks.last_mut() {
            Some(last) if a <= last.1 => {
                last.1 = last.1.max(b);
                last.2.push((a, n));
            }
            _ => blocks.push((a, b, vec![(a, n)])),
        }
    }
    let total = blocks.len();
    let mut out: Vec<String> = blocks
        .iter()
        .take(max_lines)
        .map(|(a, b, stays)| {
            let lo = stays.iter().map(|s| s.1).min().unwrap_or(0);
            let hi = stays.iter().map(|s| s.1).max().unwrap_or(0);
            // Every check-in for every length that fits in the block?
            let span = b - a;
            let possible: i64 = (lo..=hi).map(|n| (span - n as i64 + 1).max(0)).sum();
            let how = if possible == stays.len() as i64 {
                format!("any {} stay", nights_adjective(lo, hi))
            } else {
                format!("{} stays, not every check-in day", nights_adjective(lo, hi))
            };
            format!("{}, out {}: {how}", nights_range(*a, b - 1), short_date(*b))
        })
        .collect();
    if total > max_lines {
        let more = total - max_lines;
        out.push(format!(
            "…and {more} more free period{}",
            if more == 1 { "" } else { "s" }
        ));
    }
    out
}

/// "5–15-night", "7-night".
fn nights_adjective(a: u32, b: u32) -> String {
    if a == b {
        format!("{a}-night")
    } else {
        format!("{a}–{b}-night")
    }
}

/// "Dec 17".
fn short_date(d: i64) -> String {
    let (_, m, day) = parse_date(&date_string(d)).expect("valid date");
    format!("{} {day}", MONTHS[m as usize - 1])
}

/// "Dec 1–16", "Dec 28 – Jan 3", "Dec 5".
fn nights_range(a: i64, b: i64) -> String {
    let (_, ma, da) = parse_date(&date_string(a)).expect("valid date");
    let (_, mb, db) = parse_date(&date_string(b)).expect("valid date");
    if a == b {
        short_date(a)
    } else if ma == mb {
        format!("{} {da}–{db}", MONTHS[ma as usize - 1])
    } else {
        format!("{} – {}", short_date(a), short_date(b))
    }
}

enum QuoteFailure {
    /// Airbnb no longer accepts the query id.
    StaleQuery(String),
    Other(String),
}

/// The listing page request that carries the price box for `stay`.
fn pdp_request(id: u64, stay: &(String, String), g: &Guests, hash: &str) -> Value {
    let b64 = |p: &str| base64::engine::general_purpose::STANDARD.encode(format!("{p}:{id}"));
    let impression = format!(
        "p3_{}_{:015}",
        crate::util::now_ts() * 1000 + crate::util::jitter(1000) as i64,
        crate::util::jitter(1_000_000_000_000_000)
    );
    serde_json::json!({
        "operationName": "StaysPdpSections",
        "variables": {
            "id": b64("StayListing"),
            "demandStayListingId": b64("DemandStayListing"),
            "pdpSectionsRequest": {
                "adults": g.adults.to_string(),
                "children": g.children.to_string(),
                "infants": g.infants.to_string(),
                "pets": g.pets,
                "layouts": ["SIDEBAR", "SINGLE_COLUMN"],
                "sectionIds": ["BOOK_IT_FLOATING_FOOTER", "POLICIES_DEFAULT", "BOOK_IT_SIDEBAR",
                               "BOOK_IT_NAV", "BOOK_IT_CALENDAR_SHEET", "CANCELLATION_POLICY_PICKER_MODAL"],
                "checkIn": stay.0,
                "checkOut": stay.1,
                "p3ImpressionId": impression,
                "bypassTargetings": false,
                "hostPreview": false,
                "preview": false,
                "privateBooking": false,
                "staysBookingMigrationEnabled": false,
                "useNewSectionWrapperApi": false,
                "logPricingViewEvent": true
            },
            "p3ImpressionId": impression,
            "includePdpLayoutPipelineInputs": false,
            "dateRange": {"startDate": stay.0, "endDate": stay.1},
            "guestCounts": {"numberOfAdults": g.adults},
            "numberOfChildren": g.children,
            "numberOfInfants": g.infants,
            "numberOfPets": g.pets,
            "includePdpMigrationBookItNavFragment": true,
            "includeGpBookItFragment": true,
            "includePdpMigrationBookItFloatingFooterFragment": true,
            "includePdpMigrationBookItSidebarFragment": true,
            "includePdpMigrationBookItCalendarSheetFragment": true,
            "includePdpMigrationPropertyAvailableRoomsFragment": false,
            "includeGpPropertyAvailableRoomsFragment": false,
            "includePdpOffers": false
        },
        "extensions": {"persistedQuery": {"version": 1, "sha256Hash": hash}}
    })
}

/// An absolute `…js` URL in `text` that contains `marker`.
fn find_asset(text: &str, marker: &str) -> Option<String> {
    let at = text.find(marker)?;
    let start = text[..at].rfind("https://")?;
    let end = at + text[at..].find(".js")? + 3;
    let url = &text[start..end];
    (!url.contains(['"', '\'', ' ', '<', '>'])).then(|| url.to_string())
}

/// A quoted relative `…js` path in `text` that contains `marker`, e.g.
/// `"en/frontend/…/PdpPlatformRoute.abc.js"`.
fn find_relative_asset(text: &str, marker: &str) -> Option<String> {
    let at = text.find(marker)?;
    let start = text[..at].rfind(['"', '\''])? + 1;
    let end = at + text[at..].find(".js")? + 3;
    let path = &text[start..end];
    (!path.contains(['"', '\'', ' ', '<', '>', '\\'])).then(|| path.to_string())
}

/// The 64-hex `operationId` declared next to `name:'<name>'` in app code.
fn operation_id(code: &str, name: &str) -> Option<String> {
    for quote in ['\'', '"'] {
        let marker = format!("name:{quote}{name}{quote}");
        let mut rest = code;
        while let Some(at) = rest.find(&marker) {
            let after = &rest[at + marker.len()..];
            let window = &after[..after.len().min(200)];
            if let Some(op) = window.find("operationId:") {
                let id: String = window[op + 13..].chars().take(64).collect();
                if id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Some(id);
                }
            }
            rest = after;
        }
    }
    None
}

/// `<meta property="og:title" content="…">`, lightly unescaped.
fn og_title(html: &str) -> Option<String> {
    let at = html.find("property=\"og:title\"")?;
    let tag_start = html[..at].rfind('<')?;
    let tag = &html[tag_start..tag_start + html[tag_start..].find('>')?];
    let c = tag.find("content=\"")? + 9;
    let value = &tag[c..c + tag[c..].find('"')?];
    let value = value
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// The page embeds the web API key as `"api_config":{"key":"…"`.
fn find_api_key(html: &str) -> Option<String> {
    const PAT: &str = "\"api_config\":{\"key\":\"";
    let rest = &html[html.find(PAT)? + PAT.len()..];
    let key = &rest[..rest.find('"')?];
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric())).then(|| key.to_string())
}

/// `YYYY-MM-DD` → (year, month, day), validated.
pub fn parse_date(s: &str) -> Option<(i64, u32, u32)> {
    let mut it = s.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    let valid =
        s.len() == 10 && it.next().is_none() && (1..=12).contains(&m) && (1..=31).contains(&d);
    valid.then_some((y, m, d))
}

/// Days since 1970-01-01 (Howard Hinnant's days_from_civil).
pub fn day_number(s: &str) -> Option<i64> {
    let (y, m, d) = parse_date(s)?;
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

/// Inverse of `day_number`.
pub fn date_string(z: i64) -> String {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The fixed dates of a search URL, if it has valid ones.
pub fn search_dates(search_url: &str) -> Option<(String, String)> {
    let u = Url::parse(search_url).ok()?;
    let get = |k: &str| {
        u.query_pairs()
            .find(|(q, _)| q == k)
            .map(|(_, v)| v.into_owned())
    };
    let (a, b) = (get("checkin")?, get("checkout")?);
    (day_number(&a)? < day_number(&b)?).then_some((a, b))
}

/// "10–15 Nov 2026 · 5 nights"-style summary of a stay.
pub fn stay_label(stay: &(String, String)) -> String {
    let (Some((y1, m1, d1)), Some((y2, m2, d2)), Some(a), Some(b)) = (
        parse_date(&stay.0),
        parse_date(&stay.1),
        day_number(&stay.0),
        day_number(&stay.1),
    ) else {
        return format!("{} → {}", stay.0, stay.1);
    };
    let month = |m: u32| MONTHS[m as usize - 1];
    let range = if (y1, m1) == (y2, m2) {
        format!("{d1}–{d2} {} {y2}", month(m2))
    } else if y1 == y2 {
        format!("{d1} {} – {d2} {} {y2}", month(m1), month(m2))
    } else {
        format!("{d1} {} {y1} – {d2} {} {y2}", month(m1), month(m2))
    };
    let n = b - a;
    format!("{range} · {n} night{}", if n == 1 { "" } else { "s" })
}

/// ureq accepts almost any string as a proxy, so check it properly: a typo
/// should fail at startup, not as mysterious request errors later.
fn validate_proxy(p: &str) -> Result<()> {
    let bad = |why: &str| anyhow!("bad proxy '{}': {why}", redact(p));
    let u = Url::parse(p).map_err(|_| bad("expected e.g. http://user:pass@host:port"))?;
    if !["http", "socks4", "socks4a", "socks5"].contains(&u.scheme()) {
        return Err(bad("scheme must be http, socks4, socks4a or socks5"));
    }
    if u.host_str().is_none_or(str::is_empty) {
        return Err(bad("missing host"));
    }
    Ok(())
}

/// Hides credentials in a proxy URL for logging.
fn redact(proxy: &str) -> String {
    match Url::parse(proxy) {
        Ok(mut u) if !u.username().is_empty() || u.password().is_some() => {
            let _ = u.set_username("***");
            let _ = u.set_password(None);
            u.to_string()
        }
        _ => proxy.to_string(),
    }
}

/// airbnb.com, www.airbnb.co.uk, fr.airbnb.ca, airbnb.com.au, …
pub fn is_airbnb_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let labels: Vec<&str> = host.split('.').collect();
    let Some(pos) = labels.iter().rposition(|l| *l == "airbnb") else {
        return false;
    };
    let suffix = &labels[pos + 1..];
    (1..=2).contains(&suffix.len()) && suffix.iter().all(|l| (2..=3).contains(&l.len()))
}

pub fn is_search_url(url: &Url) -> bool {
    is_airbnb_host(url) && url.path().starts_with("/s/")
}

/// Removes paging params so the stored URL always points to the first page.
pub fn normalize(url: &Url) -> String {
    let mut u = url.clone();
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !PAGING_PARAMS.contains(&k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    u.set_fragment(None);
    if pairs.is_empty() {
        u.set_query(None);
    } else {
        u.query_pairs_mut().clear().extend_pairs(pairs);
    }
    u.to_string()
}

fn page_url(search_url: &str, cursor: Option<&str>, origin: Option<&Url>) -> Result<String> {
    let mut u = Url::parse(search_url)?;
    if let Some(o) = origin {
        let mut replaced = o.clone();
        replaced.set_path(u.path());
        replaced.set_query(u.query());
        u = replaced;
    }
    if let Some(c) = cursor {
        u.query_pairs_mut()
            .append_pair("cursor", c)
            .append_pair("pagination_search", "true");
    }
    Ok(u.to_string())
}

/// Finds the first URL in free text (e.g. "Check this out https://…").
pub fn extract_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| w.starts_with("http://") || w.starts_with("https://"))
        .map(|w| {
            w.trim_end_matches(['.', ',', ')', '>', '"', '\''])
                .to_string()
        })
}

fn find_search_url_in_text(body: &str) -> Option<Url> {
    let mut rest = body;
    while let Some(pos) = rest.find("https://") {
        rest = &rest[pos..];
        let end = rest
            .find(|c: char| c == '"' || c == '\'' || c == '<' || c == '>' || c.is_whitespace())
            .unwrap_or(rest.len());
        let candidate = rest[..end].replace("&amp;", "&");
        if let Ok(u) = Url::parse(&candidate)
            && is_search_url(&u)
        {
            return Some(u);
        }
        rest = &rest[end.max(1)..];
    }
    None
}

/// A human-friendly default name, e.g. "Lisbon, Portugal".
pub fn default_name(search_url: &str) -> String {
    let Ok(u) = Url::parse(search_url) else {
        return "Airbnb search".into();
    };
    if let Some((_, q)) = u
        .query_pairs()
        .find(|(k, v)| k == "query" && !v.trim().is_empty())
    {
        return q.trim().to_string();
    }
    let seg = u.path_segments().and_then(|mut s| {
        s.next(); // "s"
        s.next()
    });
    match seg {
        Some(seg) if !seg.is_empty() && seg != "homes" => {
            let decoded = percent_encoding::percent_decode_str(seg).decode_utf8_lossy();
            decoded.replace("--", ", ").replace('-', " ")
        }
        _ => "Airbnb search".into(),
    }
}

/// Link to a listing, keeping the dates and guests from the search.
pub fn listing_url(search_url: &str, id: u64) -> String {
    listing_url_for(search_url, id, None)
}

/// Like `listing_url`, but for the given stay instead of the search's dates.
pub fn listing_url_for(search_url: &str, id: u64, stay: Option<&(String, String)>) -> String {
    let base = Url::parse(search_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| format!("https://{h}")))
        .unwrap_or_else(|| "https://www.airbnb.com".into());
    let mut u = Url::parse(&format!("{base}/rooms/{id}")).expect("valid url");
    if let Ok(s) = Url::parse(search_url) {
        let keep: &[&str] = match stay {
            Some(_) => &["adults", "children", "infants", "pets"],
            None => &[
                "checkin", "checkout", "adults", "children", "infants", "pets",
            ],
        };
        let mut pairs: Vec<(String, String)> = s
            .query_pairs()
            .filter(|(k, _)| keep.contains(&k.as_ref()))
            .map(|(k, v)| {
                (
                    k.replace("checkin", "check_in")
                        .replace("checkout", "check_out"),
                    v.into_owned(),
                )
            })
            .collect();
        if let Some((a, b)) = stay {
            pairs.push(("check_in".into(), a.clone()));
            pairs.push(("check_out".into(), b.clone()));
        }
        if !pairs.is_empty() {
            u.query_pairs_mut().extend_pairs(pairs);
        }
    }
    u.to_string()
}

/// Returns the contents of every `<script type="application/json">` block.
fn json_scripts(html: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<script") {
        rest = &rest[start..];
        let Some(tag_end) = rest.find('>') else { break };
        let tag = &rest[..tag_end];
        let body_start = tag_end + 1;
        let Some(close) = rest[body_start..].find("</script>") else {
            break;
        };
        if tag.contains("application/json") {
            out.push(&rest[body_start..body_start + close]);
        }
        rest = &rest[body_start + close..];
    }
    out
}

pub fn parse_page(html: &str) -> Result<Page> {
    let mut page = Page::default();
    let mut index: HashMap<u64, usize> = HashMap::new();
    let mut saw_search = false;
    for script in json_scripts(html) {
        if !script.contains("StaySearchResult") && !script.contains("staysSearch") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(script) else {
            continue;
        };
        let mut raw = Vec::new();
        walk(&v, &mut raw, &mut page, &mut saw_search);
        for l in raw {
            match index.get(&l.id) {
                // The same listing appears in the list and on the map; merge.
                Some(&i) => merge(&mut page.listings[i], l),
                None => {
                    index.insert(l.id, page.listings.len());
                    page.listings.push(l);
                }
            }
        }
    }
    if !saw_search && page.listings.is_empty() {
        return Err(anyhow!(
            "no search data in the page (blocked, captcha, or Airbnb changed its format)"
        ));
    }
    Ok(page)
}

fn merge(into: &mut Listing, other: Listing) {
    let fill = |a: &mut String, b: String| {
        if a.is_empty() {
            *a = b;
        }
    };
    fill(&mut into.title, other.title);
    fill(&mut into.name, other.name);
    fill(&mut into.details, other.details);
    fill(&mut into.price, other.price);
    fill(&mut into.rating, other.rating);
    if into.picture.is_none() {
        into.picture = other.picture;
    }
    if into.dates.is_none() {
        into.dates = other.dates;
    }
}

fn walk(v: &Value, out: &mut Vec<Listing>, page: &mut Page, saw_search: &mut bool) {
    match v {
        Value::Object(map) => {
            let is_result = map.get("__typename").and_then(Value::as_str)
                == Some("StaySearchResult")
                || map.contains_key("demandStayListing");
            if is_result && let Some(l) = parse_listing(v) {
                out.push(l);
                return;
            }
            for (k, child) in map {
                match k.as_str() {
                    "staysSearch" => *saw_search = true,
                    "paginationInfo" => read_pagination(child, page),
                    _ => {}
                }
                walk(child, out, page, saw_search);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk(child, out, page, saw_search);
            }
        }
        _ => {}
    }
}

fn read_pagination(info: &Value, page: &mut Page) {
    if let Some(c) = text(info, &["nextPageCursor"]) {
        page.next_cursor = Some(c);
    }
    if let Some(list) = info.get("pageCursors").and_then(Value::as_array) {
        let cursors: Vec<String> = list
            .iter()
            .filter_map(|c| c.as_str().filter(|c| !c.is_empty()).map(str::to_string))
            .collect();
        if !cursors.is_empty() {
            page.page_cursors = cursors;
        }
    }
}

/// The string at `path`, with runs of whitespace (including newlines and
/// non-breaking spaces) collapsed to single spaces. `None` if missing or blank.
fn text(v: &Value, path: &[&str]) -> Option<String> {
    let mut cur = v;
    for p in path {
        cur = cur.get(p)?;
    }
    let s = cur
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!s.is_empty()).then_some(s)
}

fn id_from(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok().or_else(|| decode_global_id(s)),
        _ => None,
    }
}

/// Decodes a GraphQL global id like base64("DemandStayListing:12345").
fn decode_global_id(s: &str) -> Option<u64> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(s).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (_, digits) = text.rsplit_once(':')?;
    digits.parse().ok()
}

fn parse_listing(v: &Value) -> Option<Listing> {
    let id = v
        .pointer("/demandStayListing/id")
        .and_then(id_from)
        .or_else(|| v.pointer("/listing/id").and_then(id_from))
        .or_else(|| v.get("listingId").and_then(id_from))
        .or_else(|| v.get("propertyId").and_then(id_from))?;

    let name = text(
        v,
        &["nameLocalized", "localizedStringWithTranslationPreference"],
    )
    .or_else(|| {
        text(
            v,
            &[
                "demandStayListing",
                "description",
                "name",
                "localizedStringWithTranslationPreference",
            ],
        )
    })
    .or_else(|| text(v, &["listing", "name"]))
    .unwrap_or_default();
    let title = text(v, &["title"])
        .or_else(|| text(v, &["listing", "title"]))
        .or_else(|| text(v, &["subtitle"]))
        .unwrap_or_default();

    // e.g. "2 bedrooms", "20–25 Sept". Distances are relative to wherever the
    // request came from, so they are noise here.
    let mut details: Vec<String> = Vec::new();
    for line in ["primaryLine", "secondaryLine"] {
        let items = v
            .pointer(&format!("/structuredContent/{line}"))
            .and_then(Value::as_array);
        for item in items.into_iter().flatten() {
            if item.get("type").and_then(Value::as_str) == Some("DISTANCE") {
                continue;
            }
            if let Some(body) = text(item, &["body"])
                && !details.contains(&body)
            {
                details.push(body);
            }
        }
    }

    let sdp = v.get("structuredDisplayPrice").unwrap_or(&Value::Null);
    let mut price_parts: Vec<String> = Vec::new();
    let current = text(sdp, &["primaryLine", "discountedPrice"])
        .or_else(|| text(sdp, &["primaryLine", "price"]));
    if let Some(p) = current {
        let mut s = p.clone();
        if let Some(orig) = text(sdp, &["primaryLine", "originalPrice"])
            && orig != p
        {
            s = format!("{p} (was {orig})");
        }
        if let Some(q) = text(sdp, &["primaryLine", "qualifier"]) {
            s = format!("{s} {q}");
        }
        price_parts.push(s);
    } else if let Some(a) = text(sdp, &["primaryLine", "accessibilityLabel"]) {
        price_parts.push(a);
    }
    if let Some(total) = text(sdp, &["secondaryLine", "price"]) {
        price_parts.push(total);
    }

    let rating = text(v, &["avgRatingLocalized"])
        .or_else(|| text(v, &["avgRatingA11yLabel"]))
        .unwrap_or_default();
    let picture = v
        .get("contextualPictures")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find_map(|p| text(p, &["picture"])));

    let dates = match (
        text(v, &["listingParamOverrides", "checkin"]),
        text(v, &["listingParamOverrides", "checkout"]),
    ) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    };

    Some(Listing {
        id,
        title,
        name,
        details: details.join(" · "),
        price: price_parts.join(" · "),
        rating,
        picture,
        dates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gid(id: u64) -> String {
        base64::engine::general_purpose::STANDARD.encode(format!("DemandStayListing:{id}"))
    }

    fn sample_html() -> String {
        let state = serde_json::json!({
            "niobeClientData": [["StaysSearch:{}", {"data": {"presentation": {"staysSearch": {
                "results": {
                    "searchResults": [
                        {
                            "__typename": "StaySearchResult",
                            "demandStayListing": {
                                "id": gid(111),
                                "description": {"name": {"localizedStringWithTranslationPreference": "Sunny loft"}}
                            },
                            "title": "Apartment in Lisbon",
                            "structuredContent": {"primaryLine": [{"body": "2 bedrooms"}, {"body": "3 beds"}]},
                            "structuredDisplayPrice": {
                                "primaryLine": {"discountedPrice": "€80", "originalPrice": "€95", "qualifier": "night"},
                                "secondaryLine": {"price": "€560 total"}
                            },
                            "avgRatingLocalized": "4.91 (57)",
                            "contextualPictures": [{"picture": "https://a0.muscache.com/p.jpg"}]
                        },
                        {"__typename": "StaySearchResult", "demandStayListing": {"id": gid(222)}, "title": "Home in Lisbon"},
                        {"__typename": "SomethingElse", "title": "ad"}
                    ],
                    "paginationInfo": {"nextPageCursor": "CURSOR2", "pageCursors": ["a", "b"]}
                },
                "mapResults": {"mapSearchResults": [
                    {"__typename": "StaySearchResult", "demandStayListing": {"id": gid(222)},
                     "contextualPictures": [{"picture": "https://a0.muscache.com/q.jpg"}]},
                    {"__typename": "StaySearchResult", "listing": {"id": "333", "name": "Legacy shape"}}
                ]}
            }}}}]]
        });
        format!(
            "<html><head><script>var x = 1;</script>\
             <script id=\"data-deferred-state-0\" data-deferred-state-0=\"true\" type=\"application/json\">{state}</script>\
             </head><body></body></html>"
        )
    }

    #[test]
    fn parses_listings_and_cursor() {
        let page = parse_page(&sample_html()).unwrap();
        let ids: Vec<u64> = page.listings.iter().map(|l| l.id).collect();
        assert_eq!(ids, vec![111, 222, 333]);
        assert_eq!(page.next_cursor.as_deref(), Some("CURSOR2"));
        let l = &page.listings[0];
        assert_eq!(l.name, "Sunny loft");
        assert_eq!(l.title, "Apartment in Lisbon");
        assert_eq!(l.details, "2 bedrooms · 3 beds");
        assert_eq!(l.price, "€80 (was €95) night · €560 total");
        assert_eq!(l.rating, "4.91 (57)");
        assert_eq!(l.picture.as_deref(), Some("https://a0.muscache.com/p.jpg"));
        // map result merged its picture into the list result
        assert_eq!(
            page.listings[1].picture.as_deref(),
            Some("https://a0.muscache.com/q.jpg")
        );
        assert_eq!(page.listings[2].name, "Legacy shape");
    }

    #[test]
    fn page_without_data_is_error() {
        assert!(parse_page("<html><body>Access denied</body></html>").is_err());
    }

    #[test]
    fn search_url_detection() {
        let ok = Url::parse("https://www.airbnb.co.uk/s/London/homes?adults=2").unwrap();
        assert!(is_search_url(&ok));
        let room = Url::parse("https://www.airbnb.com/rooms/123").unwrap();
        assert!(!is_search_url(&room));
        let evil = Url::parse("https://airbnb.evil.com/s/x/homes").unwrap();
        assert!(!is_search_url(&evil));
        let short = Url::parse("https://abnb.me/abc").unwrap();
        assert!(!is_search_url(&short));
    }

    #[test]
    fn normalize_strips_paging() {
        let u = Url::parse(
            "https://www.airbnb.com/s/Lisbon/homes?adults=2&cursor=abc&items_offset=18#x",
        )
        .unwrap();
        assert_eq!(
            normalize(&u),
            "https://www.airbnb.com/s/Lisbon/homes?adults=2"
        );
    }

    #[test]
    fn page_url_adds_cursor() {
        let u = page_url(
            "https://www.airbnb.com/s/L/homes?adults=2",
            Some("c=1"),
            None,
        )
        .unwrap();
        assert_eq!(
            u,
            "https://www.airbnb.com/s/L/homes?adults=2&cursor=c%3D1&pagination_search=true"
        );
    }

    #[test]
    fn names() {
        assert_eq!(
            default_name("https://www.airbnb.com/s/Lisbon--Portugal/homes?x=1"),
            "Lisbon, Portugal"
        );
        assert_eq!(
            default_name("https://www.airbnb.com/s/homes?query=Porto%2C%20Portugal"),
            "Porto, Portugal"
        );
        assert_eq!(
            default_name("https://www.airbnb.com/s/S%C3%A3o-Paulo/homes"),
            "São Paulo"
        );
        assert_eq!(
            default_name("https://www.airbnb.com/s/homes"),
            "Airbnb search"
        );
    }

    #[test]
    fn listing_link_keeps_dates() {
        let s = "https://www.airbnb.de/s/Berlin/homes?checkin=2026-11-01&checkout=2026-11-05&adults=2&price_max=100";
        assert_eq!(
            listing_url(s, 42),
            "https://www.airbnb.de/rooms/42?check_in=2026-11-01&check_out=2026-11-05&adults=2"
        );
    }

    #[test]
    fn extracts_url_from_text() {
        assert_eq!(
            extract_url("look: https://www.airbnb.com/s/x/homes?a=1."),
            Some("https://www.airbnb.com/s/x/homes?a=1".into())
        );
        assert_eq!(extract_url("no link"), None);
    }

    #[test]
    fn finds_search_url_in_redirect_page() {
        let body = r#"<meta http-equiv="refresh" content="0;url=x"><a href="https://www.airbnb.com/s/Rome/homes?adults=1&amp;price_max=90">go</a>"#;
        let u = find_search_url_in_text(body).unwrap();
        assert_eq!(
            u.as_str(),
            "https://www.airbnb.com/s/Rome/homes?adults=1&price_max=90"
        );
    }

    #[test]
    fn validates_proxies() {
        for ok in [
            "http://h:8080",
            "http://u:p@h:1",
            "socks5://10.0.0.2:1080",
            "socks4://h:1",
        ] {
            assert!(validate_proxy(ok).is_ok(), "{ok}");
        }
        for bad in [
            "h:8080",
            "not a proxy",
            "ftp://h:1",
            "https://h:1",
            "http://:1",
            "socks5:/x",
        ] {
            assert!(validate_proxy(bad).is_err(), "{bad}");
        }
        let err = validate_proxy("ftp://bob:hunter2@h:1")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[test]
    fn redacts_proxy_credentials() {
        assert_eq!(redact("http://user:pw@h:8080"), "http://***@h:8080/");
        assert_eq!(redact("socks5://h:1080"), "socks5://h:1080");
    }

    #[test]
    fn tolerates_malformed_html() {
        // Unclosed tag, unclosed script, and invalid JSON that mentions the markers.
        assert!(parse_page("<script type=\"application/json\"").is_err());
        assert!(parse_page("<script type=\"application/json\">{\"staysSearch\":").is_err());
        let bad_json = "<script type=\"application/json\">{staysSearch: nope}</script>";
        assert!(parse_page(bad_json).is_err());
        // A later valid block still counts.
        let ok = format!("{bad_json}{}", sample_html());
        assert_eq!(parse_page(&ok).unwrap().listings.len(), 3);
    }

    #[test]
    fn id_shapes() {
        let v = serde_json::json!({"__typename": "StaySearchResult", "listingId": 77});
        assert_eq!(parse_listing(&v).unwrap().id, 77);
        let v = serde_json::json!({"__typename": "StaySearchResult", "propertyId": "88"});
        assert_eq!(parse_listing(&v).unwrap().id, 88);
        let v = serde_json::json!({"__typename": "StaySearchResult", "listingId": true});
        assert!(parse_listing(&v).is_none());
        let v = serde_json::json!({"__typename": "StaySearchResult", "listingId": "!!notbase64"});
        assert!(parse_listing(&v).is_none());
        // Results without any id are skipped, but still walked into.
        let html = format!(
            "<script type=\"application/json\">{}</script>",
            serde_json::json!({"staysSearch": {"x": {"__typename": "StaySearchResult"}}})
        );
        assert!(parse_page(&html).unwrap().listings.is_empty());
    }

    #[test]
    fn price_falls_back_to_accessibility_label() {
        let v = serde_json::json!({
            "listingId": 1,
            "__typename": "StaySearchResult",
            "structuredDisplayPrice": {"primaryLine": {"accessibilityLabel": "$90\u{00a0}per night"}}
        });
        assert_eq!(parse_listing(&v).unwrap().price, "$90 per night");
        let v = serde_json::json!({
            "listingId": 1,
            "__typename": "StaySearchResult",
            "structuredDisplayPrice": {"primaryLine": {"price": "€5", "originalPrice": "€5"}}
        });
        assert_eq!(
            parse_listing(&v).unwrap().price,
            "€5",
            "same original price is not shown"
        );
    }

    #[test]
    fn odd_urls() {
        assert_eq!(default_name("not a url"), "Airbnb search");
        assert!(!is_airbnb_host(&Url::parse("mailto:a@airbnb.com").unwrap()));
        assert!(is_airbnb_host(
            &Url::parse("https://fr.airbnb.ca/s/x").unwrap()
        ));
        assert!(is_airbnb_host(
            &Url::parse("https://www.airbnb.com.au/s/x").unwrap()
        ));
        assert!(!is_airbnb_host(
            &Url::parse("https://airbnb.example.co.uk/s/x").unwrap()
        ));
        // Only paging params are dropped; with none left there is no "?".
        let u = Url::parse("https://www.airbnb.com/s/x/homes?cursor=1").unwrap();
        assert_eq!(normalize(&u), "https://www.airbnb.com/s/x/homes");
        // Room links without search params, and a bad search url.
        assert_eq!(
            listing_url("https://www.airbnb.com/s/x/homes", 5),
            "https://www.airbnb.com/rooms/5"
        );
        assert_eq!(listing_url("garbage", 5), "https://www.airbnb.com/rooms/5");
    }

    #[test]
    fn pause_waits_for_the_configured_delay() {
        let f = Fetcher::new(&[])
            .unwrap()
            .with_page_delay(Duration::from_millis(30));
        let t = std::time::Instant::now();
        f.pause();
        assert!(t.elapsed() >= Duration::from_millis(30));
        let f = f.with_page_delay(Duration::ZERO);
        let t = std::time::Instant::now();
        f.pause();
        assert!(t.elapsed() < Duration::from_millis(30));
    }

    fn cal(days: &[(&str, bool, bool, bool)], min: i64, max: i64) -> Value {
        let days: Vec<Value> = days
            .iter()
            .map(|(d, avail, cin, cout)| {
                serde_json::json!({"calendarDate": d, "available": avail,
                    "availableForCheckin": cin, "availableForCheckout": cout,
                    "bookable": null, "minNights": min, "maxNights": max})
            })
            .collect();
        serde_json::json!({"data": {"merlin": {"pdpAvailabilityCalendar": {
            "calendarMonths": [{"days": days}]
        }}}})
    }

    /// 30 Nov – 3 Dec 2026 (3 nights across a month boundary), all free.
    fn free_stay() -> Vec<(&'static str, bool, bool, bool)> {
        vec![
            ("2026-11-30", true, true, false),
            ("2026-12-01", true, true, true),
            ("2026-12-02", true, true, true),
            ("2026-12-03", false, false, true),
        ]
    }

    #[test]
    fn calendar_rules() {
        let judge = |days: Vec<(&str, bool, bool, bool)>, min, max| {
            judge_calendar(&cal(&days, min, max), "2026-11-30", "2026-12-03")
        };
        assert_eq!(judge(free_stay(), 1, 30), Verdict::Available);

        let mut booked = free_stay();
        booked[2].1 = false;
        assert_eq!(
            judge(booked, 1, 30),
            Verdict::Unavailable("2026-12-02 is booked".into())
        );
        let mut no_checkin = free_stay();
        no_checkin[0].2 = false;
        assert!(
            matches!(judge(no_checkin, 1, 30), Verdict::Unavailable(w) if w.contains("check-in"))
        );
        let mut no_checkout = free_stay();
        no_checkout[3].3 = false;
        assert!(
            matches!(judge(no_checkout, 1, 30), Verdict::Unavailable(w) if w.contains("check-out"))
        );
        assert!(
            matches!(judge(free_stay(), 4, 30), Verdict::Unavailable(w) if w.contains("minimum stay is 4"))
        );
        assert!(
            matches!(judge(free_stay(), 1, 2), Verdict::Unavailable(w) if w.contains("maximum stay is 2"))
        );
        // maxNights 0 means "no limit".
        assert_eq!(judge(free_stay(), 1, 0), Verdict::Available);
        // The check-out day may be outside the returned months.
        assert_eq!(judge(free_stay()[..3].to_vec(), 1, 30), Verdict::Available);

        // Missing data → Unknown, never a false "booked".
        assert!(matches!(
            judge(free_stay()[1..].to_vec(), 1, 30),
            Verdict::Unknown(_)
        ));
        let mut gap = free_stay();
        gap.remove(1);
        assert!(
            matches!(judge(gap, 1, 30), Verdict::Unknown(w) if w.contains("2026-12-01 missing"))
        );
        assert!(matches!(
            judge_calendar(
                &serde_json::json!({"errors": []}),
                "2026-11-30",
                "2026-12-03"
            ),
            Verdict::Unknown(_)
        ));
        assert!(matches!(
            judge_calendar(&cal(&free_stay(), 1, 30), "bad", "2026-12-03"),
            Verdict::Unknown(_)
        ));

        // "bookable": false on the check-in day.
        let mut v = cal(&free_stay(), 1, 30);
        v["data"]["merlin"]["pdpAvailabilityCalendar"]["calendarMonths"][0]["days"][0]["bookable"] =
            false.into();
        assert!(matches!(
            judge_calendar(&v, "2026-11-30", "2026-12-03"),
            Verdict::Unavailable(_)
        ));
    }

    #[test]
    fn date_arithmetic() {
        assert_eq!(day_number("1970-01-01"), Some(0));
        assert_eq!(date_string(0), "1970-01-01");
        for d in [
            "2024-02-29",
            "2026-12-31",
            "2027-01-01",
            "2000-03-01",
            "1999-12-31",
        ] {
            assert_eq!(date_string(day_number(d).unwrap()), d);
        }
        assert_eq!(
            day_number("2024-03-01").unwrap() - day_number("2024-02-28").unwrap(),
            2,
            "leap year"
        );
        assert_eq!(
            day_number("2026-03-01").unwrap() - day_number("2026-02-28").unwrap(),
            1
        );
        for bad in [
            "2026-13-01",
            "2026-00-10",
            "2026-1-5",
            "x",
            "2026-01-01-01",
            "2026-01-32",
        ] {
            assert!(parse_date(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn search_dates_and_labels() {
        let u = "https://www.airbnb.com/s/x/homes?checkin=2026-11-10&checkout=2026-11-15&adults=2";
        let stay = search_dates(u).unwrap();
        assert_eq!(stay, ("2026-11-10".into(), "2026-11-15".into()));
        assert_eq!(stay_label(&stay), "10–15 Nov 2026 · 5 nights");
        assert_eq!(
            stay_label(&("2026-11-30".into(), "2026-12-01".into())),
            "30 Nov – 1 Dec 2026 · 1 night"
        );
        assert_eq!(
            stay_label(&("2026-12-30".into(), "2027-01-02".into())),
            "30 Dec 2026 – 2 Jan 2027 · 3 nights"
        );
        assert_eq!(stay_label(&("a".into(), "b".into())), "a → b");
        for no in [
            "https://www.airbnb.com/s/x/homes",
            "https://www.airbnb.com/s/x/homes?checkin=2026-11-10",
            "https://www.airbnb.com/s/x/homes?checkin=2026-11-15&checkout=2026-11-10",
            "https://www.airbnb.com/s/x/homes?checkin=soon&checkout=later",
            "not a url",
        ] {
            assert!(search_dates(no).is_none(), "{no}");
        }
    }

    #[test]
    fn listing_dates_and_matching() {
        let v = serde_json::json!({"__typename": "StaySearchResult", "listingId": 1,
            "listingParamOverrides": {"checkin": "2026-12-01", "checkout": "2026-12-06"}});
        let l = parse_listing(&v).unwrap();
        assert_eq!(l.dates, Some(("2026-12-01".into(), "2026-12-06".into())));
        let want = ("2026-11-10".to_string(), "2026-11-15".to_string());
        assert!(!l.matches_dates(Some(&want)));
        assert!(l.matches_dates(Some(&("2026-12-01".into(), "2026-12-06".into()))));
        assert!(l.matches_dates(None), "flexible searches match everything");
        let half = serde_json::json!({"listingId": 2, "__typename": "StaySearchResult",
            "listingParamOverrides": {"checkin": "2026-12-01", "checkout": null}});
        assert_eq!(parse_listing(&half).unwrap().dates, None);
        assert!(Listing::default().matches_dates(Some(&want)));
    }

    #[test]
    fn api_key_is_read_from_the_page() {
        assert_eq!(
            find_api_key(r#"x{"api_config":{"key":"abc123XYZ","baseUrl":"/api"}}"#),
            Some("abc123XYZ".into())
        );
        assert_eq!(find_api_key(r#"{"api_config":{"key":""}}"#), None);
        assert_eq!(find_api_key(r#"{"api_config":{"key":"<script>"}}"#), None);
        assert_eq!(find_api_key(r#"{"api_config":{"key":"unterminated"#), None);
        assert_eq!(find_api_key("nothing here"), None);
    }
}

#[cfg(test)]
mod flexible_tests {
    use super::*;

    fn day(s: &str) -> i64 {
        day_number(s).unwrap()
    }

    /// The link a user actually shared: a week in December, Poblenou.
    const POBLENOU: &str = "https://www.airbnb.es/s/Poblenou--Barcelona/homes?acp_id=64654265-c793-483e-93d6-46e7824c61d2&adults=4&children=1&date_picker_type=flexible_dates&flexible_trip_dates%5B%5D=december&infants=1&ref_fsid=815c6c77-3094-4eba-b1f8-aab5f0daa97f&ref_search_session_id=f48a0623-9cbe-4642-98bc-3b1da9ae37a8&search_mode=regular_search&place_id=ChIJoa4TSxWjpBIRM9ft9a1VYHo&refinement_paths%5B%5D=%2Fhomes&flexible_trip_lengths%5B%5D=one_week&ne_lat=41.40742331501068&sw_lat=41.388113708530284&ne_lng=2.172732506901326&sw_lng=2.1548323012462447&monthly_start_date=2026-12-01&monthly_length=3&monthly_end_date=2027-03-01&search_by_map=true&min_bedrooms=2&min_bathrooms=2&amenities%5B%5D=33&room_types%5B%5D=Entire%20home%2Fapt&price_max=1197&price_filter_input_type=2&price_filter_num_nights=5&channel=EXPLORE&selected_filter_order%5B%5D=min_bathrooms%3A2&selected_filter_order%5B%5D=amenities%3A33&selected_filter_order%5B%5D=price_max%3A1197&selected_filter_order%5B%5D=min_bedrooms%3A2&selected_filter_order%5B%5D=room_types%3AEntire%20home%2Fapt&zoom=15.11591208584444&search_type=user_map_move&zoom_level=15.11591208584444";

    #[test]
    fn reads_the_shared_flexible_link() {
        let f = flexible(POBLENOU, day("2026-11-30")).unwrap();
        assert_eq!(
            f,
            Flex {
                months: vec![(2026, 12)],
                min_nights: 7,
                max_nights: 7
            }
        );
        assert_eq!(flex_label(&f), "Dec 2026 · 7 nights");
        assert_eq!(search_dates(POBLENOU), None);
        // It's a valid search URL for the bot.
        assert!(is_search_url(&Url::parse(POBLENOU).unwrap()));
        assert_eq!(default_name(POBLENOU), "Poblenou, Barcelona");
    }

    #[test]
    fn flexible_variants() {
        let base = "https://www.airbnb.com/s/x/homes?date_picker_type=flexible_dates";
        // A past month means next year's.
        let f = flexible(
            &format!("{base}&flexible_trip_dates[]=december"),
            day("2027-01-15"),
        )
        .unwrap();
        assert_eq!(f.months, vec![(2027, 12)]);
        // The current month counts (rest of it).
        let f = flexible(
            &format!("{base}&flexible_trip_dates[]=january"),
            day("2027-01-15"),
        )
        .unwrap();
        assert_eq!(f.months, vec![(2027, 1)]);
        // Several months across the new year, in order; several lengths.
        let u = format!(
            "{base}&flexible_trip_dates[]=january&flexible_trip_dates[]=December&flexible_trip_dates[]=bogus\
             &flexible_trip_lengths[]=weekend_trip&flexible_trip_lengths[]=one_week"
        );
        let f = flexible(&u, day("2026-11-30")).unwrap();
        assert_eq!(f.months, vec![(2026, 12), (2027, 1)]);
        assert_eq!((f.min_nights, f.max_nights), (2, 7));
        assert_eq!(flex_label(&f), "Dec 2026, Jan 2027 · 2–7 nights");
        let f = flexible(
            &format!("{base}&flexible_trip_lengths[]=one_month"),
            day("2026-11-30"),
        )
        .unwrap();
        assert_eq!((f.min_nights, f.max_nights), (28, 28));
        // No months: the coming three. Unknown length: a week.
        let f = flexible(base, day("2026-11-30")).unwrap();
        assert_eq!(f.months, vec![(2026, 11), (2026, 12), (2027, 1)]);
        assert_eq!((f.min_nights, f.max_nights), (7, 7));
        let f = flexible(
            &format!("{base}&flexible_trip_lengths[]=whatever"),
            day("2026-11-30"),
        )
        .unwrap();
        assert_eq!(f.min_nights, 7);
        // Months alone make it flexible too.
        assert!(
            flexible(
                "https://www.airbnb.com/s/x/homes?flexible_trip_dates=march",
                day("2026-11-30")
            )
            .is_some()
        );
        // Not flexible.
        for u in [
            "https://www.airbnb.com/s/x/homes?adults=2",
            "https://www.airbnb.com/s/x/homes?date_picker_type=flexible_dates&checkin=2026-12-01&checkout=2026-12-08",
            "not a url",
        ] {
            assert!(flexible(u, day("2026-11-30")).is_none(), "{u}");
        }
    }

    fn cal(months: &[(i64, u32)], booked: &[&str], tweak: impl Fn(&str, &mut Value)) -> Value {
        let mut out = Vec::new();
        for &(y, m) in months {
            let (a, b) = month_bounds(y, m);
            let days: Vec<Value> = (a..b)
                .map(|d| {
                    let date = date_string(d);
                    let free = !booked.contains(&date.as_str());
                    let mut v = serde_json::json!({"calendarDate": date, "available": free,
                        "availableForCheckin": free, "availableForCheckout": true,
                        "minNights": 1, "maxNights": 365});
                    tweak(&date, &mut v);
                    v
                })
                .collect();
            out.push(serde_json::json!({"days": days}));
        }
        serde_json::json!({"data": {"merlin": {"pdpAvailabilityCalendar": {"calendarMonths": out}}}})
    }

    fn week_in_dec() -> Flex {
        Flex {
            months: vec![(2026, 12)],
            min_nights: 7,
            max_nights: 7,
        }
    }

    fn arrivals(stays: &[(i64, u32)]) -> Vec<String> {
        stays
            .iter()
            .map(|&(d, _)| date_string(d)[8..].to_string())
            .collect()
    }

    #[test]
    fn finds_every_free_stay() {
        let months = [(2026, 12), (2027, 1)];
        let today = day("2026-11-30");
        // Everything free: every check-in whose 7 nights fit in December
        // (check-out by 1 Jan), like the scanner script.
        let all = stays_in_calendar(&cal(&months, &[], |_, _| {}), &week_in_dec(), today).unwrap();
        assert_eq!(all.len(), 25);
        assert!(all.iter().all(|&(_, n)| n == 7));

        // 10 Dec booked: check-ins 3 Dec or earlier, or 11 Dec or later.
        let w = stays_in_calendar(
            &cal(&months, &["2026-12-10"], |_, _| {}),
            &week_in_dec(),
            today,
        )
        .unwrap();
        let got = arrivals(&w);
        assert_eq!(got.first().unwrap(), "01");
        assert!(got.contains(&"03".to_string()) && !got.contains(&"04".to_string()));
        assert!(!got.contains(&"10".to_string()) && got.contains(&"11".to_string()));
        assert_eq!(
            stays_summary(&w, 6),
            vec![
                "Dec 1–9, out Dec 10: any 7-night stay".to_string(),
                "Dec 11–31, out Jan 1: any 7-night stay".to_string()
            ]
        );

        // Minimum stay 10 on the 20th, no check-in on Saturdays-style flags.
        let w = stays_in_calendar(
            &cal(&months, &[], |d, v| {
                if d == "2026-12-20" {
                    v["minNights"] = 10.into();
                }
                if d == "2026-12-21" {
                    v["availableForCheckin"] = false.into();
                }
                if d == "2026-12-29" {
                    v["availableForCheckout"] = false.into();
                }
            }),
            &week_in_dec(),
            today,
        )
        .unwrap();
        let got = arrivals(&w);
        assert!(!got.contains(&"20".to_string()), "min 10 nights");
        assert!(!got.contains(&"21".to_string()), "no check-in");
        assert!(!got.contains(&"22".to_string()), "no check-out on 29th");

        // Check-ins before today are skipped.
        let w = stays_in_calendar(
            &cal(&months, &[], |_, _| {}),
            &week_in_dec(),
            day("2026-12-20"),
        )
        .unwrap();
        assert_eq!(arrivals(&w).first().unwrap(), "20");

        // A range of lengths.
        let flex = Flex {
            min_nights: 5,
            max_nights: 6,
            ..week_in_dec()
        };
        let w = stays_in_calendar(&cal(&months, &["2026-12-06"], |_, _| {}), &flex, today).unwrap();
        assert_eq!(
            stays_summary(&w, 6),
            vec![
                "Dec 1–5, out Dec 6: any 5-night stay".to_string(),
                "Dec 7–31, out Jan 1: any 5–6-night stay".to_string()
            ]
        );

        // Stays that need days outside the response are not offered.
        let w =
            stays_in_calendar(&cal(&[(2026, 12)], &[], |_, _| {}), &week_in_dec(), today).unwrap();
        assert_eq!(
            arrivals(&w).last().unwrap(),
            "25",
            "checkout 1 Jan is the last day we know"
        );

        // Missing months or junk.
        assert!(
            stays_in_calendar(&cal(&[(2027, 3)], &[], |_, _| {}), &week_in_dec(), today).is_err()
        );
        assert!(stays_in_calendar(&serde_json::json!({}), &week_in_dec(), today).is_err());
    }

    #[test]
    fn stays_summary_formatting() {
        let s = |d: &str, n: u32| (day(d), n);
        // Same check-ins for consecutive lengths are merged; months are split.
        let stays = vec![
            s("2026-12-30", 5),
            s("2026-12-31", 5),
            s("2027-01-02", 5),
            s("2026-12-30", 6),
            s("2026-12-31", 6),
            s("2027-01-02", 6),
            s("2026-12-30", 8),
        ];
        // Overlapping stays make one block of free nights; 1 Jan is
        // missing as a check-in, so not every stay of 5–8 nights fits.
        assert_eq!(
            stays_summary(&stays, 6),
            vec!["Dec 30 – Jan 7, out Jan 8: 5–8-night stays, not every check-in day".to_string()]
        );
        let mut two = stays.clone();
        two.push(s("2027-01-20", 5));
        assert_eq!(
            stays_summary(&two, 6)[1],
            "Jan 20–24, out Jan 25: any 5-night stay"
        );
        assert_eq!(stays_summary(&two, 1)[1], "…and 1 more free period");
        two.push(s("2027-02-20", 5));
        assert_eq!(stays_summary(&two, 1)[1], "…and 2 more free periods");
        assert!(stays_summary(&[], 3).is_empty());
        assert_eq!(
            stays_summary(&[s("2026-12-01", 1)], 3),
            vec!["Dec 1, out Dec 2: any 1-night stay".to_string()]
        );
    }

    #[test]
    fn links_for_a_chosen_stay() {
        let stay = ("2026-12-03".to_string(), "2026-12-10".to_string());
        assert_eq!(
            listing_url_for(POBLENOU, 42, Some(&stay)),
            "https://www.airbnb.es/rooms/42?adults=4&children=1&infants=1&check_in=2026-12-03&check_out=2026-12-10"
        );
        // A fixed-date search's own dates are replaced, not duplicated.
        let fixed =
            "https://www.airbnb.com/s/x/homes?checkin=2026-11-01&checkout=2026-11-05&adults=2";
        assert_eq!(
            listing_url_for(fixed, 1, Some(&stay)),
            "https://www.airbnb.com/rooms/1?adults=2&check_in=2026-12-03&check_out=2026-12-10"
        );
    }

    #[test]
    fn guests() {
        let g = Guests::from_url("https://x/?adults=4&children=1&infants=1&pets=2");
        assert_eq!(g.label(), "4 adults, 1 child, 1 infant, 2 pets");
        assert_eq!(Guests::from_url("https://x/?guests=5&children=2").adults, 3);
        assert_eq!(Guests::from_url("nonsense").label(), "1 adult");
        assert_eq!(Guests::from_url("https://x/?adults=0").adults, 1);
        let stay = ("2026-12-01".to_string(), "2026-12-06".to_string());
        assert_eq!(
            g.booking_url("www.airbnb.es", 7, &stay),
            "https://www.airbnb.es/rooms/7?check_in=2026-12-01&check_out=2026-12-06&adults=4&children=1&infants=1&pets=2"
        );
    }

    #[test]
    fn finds_the_current_price_query_id() {
        let home = r#"<script src="https://a0.muscache.com/airbnb/static/packages/web/en/frontend/airmetro/browser/asyncRequire.ab12.js"></script>"#;
        assert_eq!(
            find_asset(home, "/frontend/airmetro/browser/asyncRequire.").unwrap(),
            "https://a0.muscache.com/airbnb/static/packages/web/en/frontend/airmetro/browser/asyncRequire.ab12.js"
        );
        assert!(find_asset("no bundle here", "/asyncRequire.").is_none());
        let loader = r#"{"a":"common/x.js","b":'es-ES/frontend/gp-stays-pdp-route/routes/PdpPlatformRoute.cd34.js'}"#;
        assert_eq!(
            find_relative_asset(
                loader,
                "frontend/gp-stays-pdp-route/routes/PdpPlatformRoute"
            )
            .unwrap(),
            "es-ES/frontend/gp-stays-pdp-route/routes/PdpPlatformRoute.cd34.js"
        );
        let hash = "a".repeat(64);
        let code = format!(
            "x={{name:'StaysPdpSections',type:'query',operationId:'short'}};y={{name:\"StaysPdpSections\",type:\"query\",operationId:\"{hash}\"}}"
        );
        assert_eq!(operation_id(&code, "StaysPdpSections").unwrap(), hash);
        assert!(operation_id("name:'StaysPdpSections'", "StaysPdpSections").is_none());
        assert!(operation_id(&code, "Other").is_none());
    }

    #[test]
    fn listing_titles() {
        assert_eq!(
            og_title(r#"<meta property="og:title" content="Loft &amp; terrace &#39;Sol&#39;">"#)
                .unwrap(),
            "Loft & terrace 'Sol'"
        );
        assert_eq!(og_title(r#"<meta property="og:title" content="  ">"#), None);
        assert_eq!(og_title("<title>x</title>"), None);
    }

    #[test]
    fn price_request_shape() {
        let g = Guests::from_url("https://x/?adults=4&children=1&infants=1");
        let stay = ("2026-12-01".to_string(), "2026-12-06".to_string());
        let r = pdp_request(42, &stay, &g, "HASH");
        let v = &r["variables"];
        let decode = |s: &Value| {
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(s.as_str().unwrap())
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(decode(&v["id"]), "StayListing:42");
        assert_eq!(decode(&v["demandStayListingId"]), "DemandStayListing:42");
        assert_eq!(v["pdpSectionsRequest"]["adults"], "4");
        assert_eq!(v["pdpSectionsRequest"]["children"], "1");
        assert_eq!(v["pdpSectionsRequest"]["checkIn"], "2026-12-01");
        assert_eq!(v["dateRange"]["endDate"], "2026-12-06");
        assert_eq!(v["numberOfInfants"], 1);
        assert_eq!(r["extensions"]["persistedQuery"]["sha256Hash"], "HASH");
        assert!(v["p3ImpressionId"].as_str().unwrap().starts_with("p3_"));
    }
}
