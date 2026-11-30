# airbnb-notifier

A small Telegram bot that watches Airbnb searches and messages you when a **new**
listing shows up. It ships as a single static Rust binary, built to run on a
Raspberry Pi.

```
you ──(Airbnb search link)──> bot ──every 15 min──> Airbnb
you <──(🏠 new listing: photo, price, rating, link)── bot
```

## How it works

1. Open Airbnb (web or app), search, and set all your filters: dates, guests,
   price, room type, amenities, map area, and so on.
2. Copy or share the link to the results page and send it to the bot.
3. The bot saves every listing that matches right now **without** notifying you.
   After that, each check sends you only listings it hasn't seen before.
4. Optionally give the search a name. The bot asks right after you create it.
   Use `/list` to **pause / resume / rename / delete** it. You can have as many
   searches as you want.

### What counts as "new" (and why alerts are bookable)

For a search with dates, a listing is alerted only when all three hold:

- **It's offered for your dates.** When few places are free, Airbnb fills the
  results with places free on *other* dates ("available for similar dates").
  Those look like matches but open as unavailable. The bot reads which dates
  each result is for and ignores the others. If one later opens up for your
  dates, you get an alert.
- **Its live calendar confirms the stay.** Search results lag behind bookings,
  so right before alerting, the bot checks the listing's availability calendar
  for your dates: every night free, check-in and check-out allowed, and your
  stay within the minimum/maximum nights. If the place is listed but booked, it
  stays quiet and checks again next time. If the check itself fails, you still
  get the alert, marked "⚠️ couldn't confirm", so nothing is missed.
- **You haven't been alerted about it yet, or it came back.** A place you were
  alerted about that disappears (booked) for at least 30 minutes and then
  returns (a cancellation) is alerted again as **🔁 Available again**.

### Flexible searches ("a week in December")

Links with flexible dates (`date_picker_type=flexible_dates`, e.g. *a week in
December*) work too. The bot reads the months and trip length from the link
(weekend = 2 nights, week = 7, month = 28). For every new or returning listing
it fetches the calendar and works out **every** bookable stay: each check-in
day in those months, each length, with the same rules as above. Like the
`airbnb-scan` script, a stay must lie entirely within the months (check-out
by the 1st of the next month). A listing is alerted only if at least one stay
fits, and the alert describes the free nights:

```
📅 Free stays (calendar checked just now):
  Dec 1–16, out Dec 17: any 5–15-night stay
  Dec 20–31, out Jan 1: 5–8-night stays, not every check-in day
```

The button opens the first free stay. `/nights <id> 5 15` looks for any length
from 5 to 15 nights instead, and `/nights <id> default` goes back to the link's.
`/nights` is set per search, like `/every`.

### Prices for one listing: `/prices`

`/prices <listing link> [month] [min] [max]` prices every bookable stay of
one listing in a month and shows the best dates:

```
/prices https://www.airbnb.es/rooms/123?adults=4&children=1 2026-12 5 15
```

- The month is `2026-12` or `december`/`dec`. Without one, the link's
  check-in month is used, else this month (next month after the 20th).
  Lengths default to 5–15 nights. Guests come from the link.
- The calendar first removes stays that can't be booked. Each remaining stay
  then gets a live quote from Airbnb, one every few seconds. A month of
  5–15-night stays can take ~15 minutes; the bot says how many stays and
  roughly how long once it starts. One scan runs at a time, at most 400
  quotes, and it stops early (keeping what it has) if Airbnb answers 403/429.
- The result is a **picture** with the answer as its caption:
  - ⭐ **Value** (lowest €/night) and 💰 **Budget** (lowest total) stays, and
    what Value costs on top of Budget ("+€446 for 3 more nights").
  - A **price calendar**: each check-in day's cheapest €/night (and its
    length); booked days struck through. Green is cheap, amber is dear.
  - **Best stay per length** on the month's timeline, with what one more night
    adds (`+€152`), under a strip of the nights (booked ones striped).
  - The caption repeats it with links that open Airbnb with those dates and
    guests. `*` marks prices where fees or taxes may be missing.
- Buttons under the picture (taps redraw it in place):
  - **Any · 5n · 6n …** — the calendar for one length: each check-in day's
    real total for exactly that many nights.
  - **📅 Check-in day** — the buttons become a calendar; a day shows every
    length from it with links and what each extra night adds.
  - **🔢 All stays** — the check-in × nights grid as its own picture.
  - **📤 Share** — the picture and the grid as one album with a complete
    caption (address, guests, when prices were checked, links) and no bot
    buttons: forward it to anyone. The picture alone (a screenshot) also
    names the listing's address and when it was checked.
  - **📄 CSV** — every stay with status, total, €/night and link.
  - **🔄 Re-scan** — the same scan again.
  Buttons work for the last 10 scans and until the bot restarts.
- Flexible-search alerts have a **💶 Prices for these dates** button that
  runs it with the search's month, lengths and guests.
- From the terminal: `airbnb-notifier prices <link> [--month 2026-12] [--min 5] [--max 15] [--out DIR]`
  lists every quote and saves the picture, the grid and the CSV.

Prices are quoted in EUR, with the same rules as `airbnb-scan`: an explicit
"Total" line first, else a headline price for the whole stay, else a single
"N nights × €X" subtotal (marked `*`).

Each alert has a **🔗 Open in Airbnb** button that opens the listing with your
dates and guests filled in.

**Be fast on good places:** use `/every <id> 3` to check an important search
every 3 minutes. Adding the **Instant Book** filter on Airbnb (`ib=true` in the
link) limits results to places you can book without waiting for the host.

The bot accepts full search URLs (`airbnb.*/s/.../homes?...`) and app share or
short links. It follows short links until it reaches the search URL.

### Bot commands

| Command | |
|---|---|
| *(send a link)* | create a search |
| `/list` | your searches, each with ⏸ Pause / ✏️ Rename / 🗑 Delete buttons |
| `/check` | check all your searches now |
| `/every <id> <minutes>` | how often to check this search (2–1440, or `default`) |
| `/nights <id> <min> [max]` | flexible searches: stay lengths to look for (1–60, or `default`) |
| `/test <id>` | every result of the search right now: 🟢 free · 🔴 listed but booked · ⚪ other dates only |
| `/prices <link> [month] [min] [max]` | price every free stay of one listing, best dates per length |
| `/selftest` | check that Airbnb access and calendar checks work from the Pi |
| `/rename <id> <name>` | rename a search |
| `/pause <id>`, `/resume <id>`, `/delete <id>` | same actions as the buttons |

Only users in `allowed_users` can use the bot. If anyone else writes to it, the
bot replies with their Telegram ID so you can add them.

## Install on a Raspberry Pi

Works on Raspberry Pi OS 64-bit (Pi 3/4/5). All commands run on the Pi.

1. **Create the bot.** In Telegram, message [@BotFather](https://t.me/BotFather),
   send `/newbot`, and copy the token it gives you (`123456:ABC...`).

2. **Install the build tools** (one time, about 2 minutes):
   ```bash
   sudo apt update && sudo apt install -y git build-essential curl
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   source "$HOME/.cargo/env"
   ```

3. **Get the code and build it** (about 3–5 minutes on a Pi 5). The repository
   is private, so clone it with your GitHub login: SSH key, `gh auth login`, or
   a personal access token as the password.
   ```bash
   git clone https://github.com/claude-bot-nikitos/airbnb-notifier.git
   cd airbnb-notifier
   cargo build --release
   ```

4. **Install it as a service.** This copies the binary to `/opt/airbnb-notifier`,
   adds the `airbnb-notifier` command, and sets up systemd:
   ```bash
   sudo BINARY=target/release/airbnb-notifier sh deploy/install.sh
   sudo airbnb-notifier init --token 123456:ABC...
   sudo systemctl enable --now airbnb-notifier
   ```

5. **Allow yourself.** Send `/start` to your bot. It replies with your Telegram
   ID. Then:
   ```bash
   sudo airbnb-notifier user add 123456789
   ```
   You don't need to restart; the bot re-reads the config on every message.

6. **Check that Airbnb is reachable from your network** (recommended):
   ```bash
   sudo airbnb-notifier test 'https://www.airbnb.com/s/Lisbon--Portugal/homes?adults=2' --pages 2
   ```
   It should print about 36 listings with names and prices.

7. **Use it.** On Airbnb, set up a search with your filters, copy the link of
   the results page, and send it to the bot.

Useful commands:

```bash
journalctl -u airbnb-notifier -f          # live logs
sudo systemctl restart airbnb-notifier    # restart
sudo airbnb-notifier user list            # who can use the bot
```

**Updating:**
```bash
cd ~/airbnb-notifier && git pull && cargo build --release
sudo BINARY=target/release/airbnb-notifier sh deploy/install.sh   # restarts the service
```

Everything the bot keeps lives in `/opt/airbnb-notifier`: the binary,
`config.toml` (mode `0600`, holds the token), and `searches.json`.

### Prebuilt bundle (no Rust needed on the Pi)

A bundle holds `install.sh` plus static binaries for 64-bit (`aarch64`) and
32-bit (`armv7`) Pi OS. The installer picks the right binary itself:

```bash
tar xzf airbnb-notifier-rpi.tar.gz && cd airbnb-notifier-rpi
sudo ./install.sh
```

Build the binaries yourself with the cross-compile setup from
[Development](#development) (`cargo build --release --target ...`).

### Prebuilt binaries

`.github/workflows/release.yml` builds static binaries for `aarch64` (64-bit
Pi OS), `armv7` (32-bit Pi OS), and `x86_64` when you push a `v*` tag. If the
repository is public, `install.sh` without `BINARY` downloads the latest release:

```bash
curl -fsSL https://raw.githubusercontent.com/claude-bot-nikitos/airbnb-notifier/master/deploy/install.sh | sudo sh
```

## CLI

```
airbnb-notifier init [--token T]     create/update config.toml
airbnb-notifier run                  run the bot
airbnb-notifier user add <id>        allow a Telegram user
airbnb-notifier user remove <id>     revoke access (their searches pause)
airbnb-notifier user list
airbnb-notifier selftest             live smoke test of this machine (exit code 1 on failure)
airbnb-notifier prices <link> [--month 2026-12] [--min 5] [--max 15] [--out DIR]
                                     price every bookable stay of one listing; saves the
                                     picture, the grid and the CSV in DIR (default: here)
airbnb-notifier test <url> [--pages N] [--verify]
                                     fetch a search once and print the listings: whether each
                                     is for your dates, and with --verify if it is really free
```

The config path defaults to `./config.toml`. Change it with `--config` or
`AIRBNB_NOTIFIER_CONFIG`. The installed `/usr/local/bin/airbnb-notifier`
wrapper already points to `/opt/airbnb-notifier/config.toml`.

## Configuration (`config.toml`)

```toml
bot_token = "123456:ABC..."        # or env TELEGRAM_BOT_TOKEN
allowed_users = [123456789]
check_interval_minutes = 15         # per search
max_pages = 10                      # ~18 listings per page; Airbnb caps at 15 pages
data_file = "searches.json"         # relative to the config file
proxies = []                        # see below
```

If you break the file while the bot runs (a typo while editing), the bot logs
an error and keeps using the last version that loaded.

Advanced, rarely needed:

```toml
page_delay_ms = 1500                          # pause between Airbnb requests (+0–2s random)
telegram_api_url = "https://api.telegram.org" # e.g. a self-hosted Bot API server
airbnb_origin = "http://127.0.0.1:8080"       # testing only: fetch searches from a fake server
```

## Checking it works on your Pi

The automated tests run against fake Airbnb and Telegram servers. These checks
run against the **real** ones, from the machine the bot runs on:

```bash
sudo airbnb-notifier selftest
```
```
✅ Config: /opt/airbnb-notifier/config.toml
✅ Users: 1 allowed
✅ Telegram: token works, bot is @my_airbnb_bot
✅ Data file: /opt/airbnb-notifier/searches.json
✅ Airbnb search #1 Imperia: 11 listings on page 1, 3 for your dates
✅ Calendar check #1 Imperia: works (listing 1234 is free)

All good.
```

It checks up to 5 active searches (or a sample Lisbon search if there are none)
and exits with code 1 if anything failed, so you can also run it from cron.

From Telegram:

- `/selftest`: the same Airbnb and calendar checks, replied in the chat.
- `/test <id>`: every current result of a search with its live status. Compare
  it with Airbnb in your browser: 🟢 should be bookable, and ⚪ places are the
  "similar dates" filler that never triggers alerts.

## Avoiding blocks

The bot reads the same search page your browser loads, at a low rate: one page
request every couple of seconds while checking, and each search only once per
interval. A Raspberry Pi on your home connection already has a **residential
IP**, which is what Airbnb trusts most. For a handful of searches you most
likely need nothing else.

If Airbnb starts blocking you, the bot says so after 3 failed checks in a row.
`/list` shows the last error. In that case:

- Increase `check_interval_minutes` and/or lower `max_pages`.
- Add proxies. Requests go through the first proxy, and the bot moves to the
  next one on any failure (HTTP error, captcha page, timeout):
  ```toml
  proxies = [
    "http://user:pass@gateway.example-provider.com:8000",
    "socks5://10.0.0.2:1080",
  ]
  ```
  Use a residential proxy provider you pay for, or a proxy/VPN on a machine you
  control. Free "public proxy" lists are not a good fit. They are mostly
  datacenter IPs that Airbnb already blocks, they die within hours, and the free
  "residential" ones often run on hijacked devices.

Test the setup with `airbnb-notifier test '<search url>'`. It uses the same
proxies and prints what it found.

## Development

```bash
cargo test                     # unit, integration and end-to-end tests
cargo llvm-cov --all-targets --ignore-filename-regex '/tests/'   # coverage (~99% of lines)
```

The tests don't need network access:

- **`tests/real_payload.rs`** parses a genuine Airbnb search payload captured in
  September 2026 (`tests/fixtures`). When Airbnb changes its format, replace the
  fixture with a fresh capture and these tests show what broke.
- **`tests/fetcher.rs`** runs the Airbnb client against a local fake Airbnb:
  pagination, blocks, captcha pages, short-link resolution, and proxy rotation
  and authentication.
- **`tests/e2e.rs`** starts the real binary against a fake Telegram Bot API and
  a fake Airbnb, then plays a whole chat session: unknown user, sharing a link,
  the silent baseline, naming, new-listing alerts, the buttons, blocking and
  recovery, revoking access, and restart without duplicate alerts.
- **`tests/cli.rs`** covers `init`, `user` and `test`.

CI also cross-compiles the Raspberry Pi binary (`aarch64-unknown-linux-musl`)
and runs the whole suite on it under qemu. To do that locally:

```bash
rustup target add aarch64-unknown-linux-musl   # plus: apt install clang qemu-user-static
export CC_aarch64_unknown_linux_musl=clang \
  CFLAGS_aarch64_unknown_linux_musl=--target=aarch64-unknown-linux-musl \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUNNER=qemu-aarch64-static \
  TEST_BIN_RUNNER=qemu-aarch64-static
cargo test --target aarch64-unknown-linux-musl
```

## Limitations

- Airbnb has no public API. The bot reads the data embedded in the search results
  page, so it looks for listing objects anywhere in the embedded JSON rather than
  relying on exact paths. A big Airbnb redesign can still break it. If
  `airbnb-notifier test` finds 0 listings for a search that shows results in
  your browser, the page format changed.
- Only the first `max_pages` pages are scanned. For broad searches with hundreds
  of results, a listing that was always ranked beyond that limit and later moves
  up counts as "new". Narrow searches (map area, price, dates) avoid this.
- Returning listings are detected only when every result page is read
  (`max_pages` is high enough), and only after 30 minutes away.
- `/prices` uses the listing page's internal price API. Airbnb changes its
  query id from time to time; the bot then finds the new one in Airbnb's web
  app code and retries. If that fails, the scan reports the error.
- The calendar check uses Airbnb's internal API. If Airbnb changes it, alerts
  keep coming but say "couldn't confirm". `airbnb-notifier test <url> --verify`
  shows whether checks work.
