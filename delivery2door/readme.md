# delivery2door

Service that watches configured sources for delivery announcements and creates a door rule in the doorbell server (`../doorbell/server`) for the announced time span - so the door opens by itself while a delivery is expected.

It has its own web UI (login, delivery overview, service log) on `httpPort`.

## Architecture

Two abstractions for reading, both extensible by one more variant / match arm:

* **Source** (`src/sources/`) - a place announcements are read from. `mailSource` reads one IMAP
  account, restricted to a single folder. Fetching happens in `spawn_blocking`, since the `imap`
  crate is blocking.
* **Crawler** (`src/crawlers/`) - extracts delivery ids and the delivery window out of a fetched
  item. `regexCrawler` applies the configured `deliveryIdentifier` regex and the date patterns;
  the `dhl-mail` crawler is just this crawler with DHL patterns. With `productLine` configured it
  works in block mode (`blockMode.rs`): one announcement per package, with its products - see
  [Packages](#packages-amazon).

`src/pollService.rs` glues them together: it queries every source at startup and then every
`queryIntervalSeconds`, runs the source's crawler over the new items and hands what it finds to the
reconciler.

### From an announcement to a door rule

* `src/deliveries/announcementStore.rs` maps a delivery id (the DHL piececode) to the rule that covers
  it, together with the window the doorbell service *knows*. Comparing against that window is what
  keeps the whole thing idempotent - as long as it matches, nothing is sent.
* `src/deliveries/ruleMapper.rs` turns a window into a rule: one day, two times of day. A window
  running past midnight becomes the doorbell's wrap-around form. A window that has already ended, is
  empty or longer than a day is rejected.
* `src/doorbell/ruleApiClient.rs` speaks the doorbell's `/api/rules` (see its readme), with the token
  from the config.
* `src/deliveries/reconciler.rs` decides between create, update and skip:

| Situation                       | What happens                                                   |
| ------------------------------- | -------------------------------------------------------------- |
| delivery id not known yet       | rule created, id remembered                                    |
| known, window unchanged         | nothing is sent                                                |
| known, window changed           | rule moved (the newest announcement wins, even if it is wider) |
| known, but the rule answers 404 | delivery counts as done, never recreated                       |
| window already ended            | no rule; the delivery is closed                                |

The rules are created with `deleteAtEnd`, so the doorbell service removes them itself once their
window is over.

### Packages (Amazon)

An Amazon order (one `Bestellnr.`) comes in several packages with different days, and Amazon splits
them again after the order confirmation: four products announced for Friday may arrive as three on
Thursday and one later. So a delivery id can have several packages, each with its own rule, named
`Amazon 302-1111111-1111111 (2)` - without the number while the order has only one package.

The crawler reads the mail's plain text part block by block (day line, receiver, `Bestellnr.`,
products) and reports each block with its products. `src/deliveries/packagePlanner.rs` decides what
a block means, `reconciler.rs` carries it out:

| Block                                            | What happens                                                                |
| ------------------------------------------------ | --------------------------------------------------------------------------- |
| announced, products not known yet                | new package, rule created                                                   |
| announced, products in a package                 | that package (most products in common) takes the block's window: rule moved |
| ... the package has more products than the block | the others are split into a new package that keeps the old window, own rule |
| ... products of the block sit in another package | they move over; a package left empty is closed and its rule deleted         |
| delivered                                        | its products are marked; all products of a package delivered: rule deleted  |
| delivered, products never announced              | remembered as delivered, so an older mail read later creates no rule        |

* The **latest mail wins**: a package remembers the send time of the mail that last described it, and
  a block of an older mail - read again after a re-scan or an update - changes nothing. Mails are
  processed by send time, not by UID, for the same reason.
* A package whose window passes without a delivery report is **expired**, not done: Amazon is late
  now and then, and a later mail with a window still ahead brings its rule back. **Delivered** is final.
* Deleting a rule because the package was delivered sends a notification (`bodyDeliveryDone`); the
  status table of the mail shows how far the order is (`{deliveryStatus}` says it in words, e.g. "2 of
  3 packages received for this delivery").

### Fetching only what is new

Every item is fetched and parsed exactly once - per build, see below. Without that, every poll would download the
whole folder again, including all the mail that has nothing to do with deliveries.
`src/deliveries/processedItemStore.rs` remembers two things, and `mailSource` uses both:

1. **`lookBackDays`** becomes an IMAP `SINCE` key - server-side.
2. A **UID high-water mark** per (folder, `UIDVALIDITY`) becomes `UID <highest+1>:*` - server-side.
   It never moves backwards, and it stops below an item that could not be read, so nothing is skipped
   for good.
3. The **`Message-ID`** of the remaining candidates is fetched header-only; only unknown ones get
   their body downloaded. This also covers a `UIDVALIDITY` reset and a mail moved into the folder with
   a low UID, which a high-water mark alone would miss.

In the steady state a poll is a single IMAP search with no hits and no download at all. The
**Re-scan** button on the deliveries page makes a source deliver all its items again.

**After an update**, the items of the current day are read again: a new build or a new
`configVersion` may find what the previous one missed. The database remembers which build and config
version crawled last (table `storeInfo`). On startup with another one, it forgets the items processed
since midnight and the UID mark of their sources, so the first poll fetches exactly those again - the
older ones are still known by their `Message-ID`. Reading a mail again is harmless: a delivery that is
unchanged or over stays as it is. The service log shows this as "Today's items read again after an
update".

### Date parsing

The date parsing has three parts:

* `src/util/textNormalize.rs` reduces mail text to a plain sentence - the announcement is torn apart
  by bold markers, line breaks and non-breaking spaces encoded as `=C2=A0`.
* `src/crawlers/datePattern.rs` compiles a readable config pattern with `{Weekday}`, `{DD.MM}`,
  `{HH:MM}` and `{Time}` placeholders into a regex. Literal spaces match any whitespace, a `-` between
  two times any dash or `bis`.
* `src/crawlers/deliveryWindow.rs` turns a match into a `from`/`to` window. Its reference time is the
  mail's `Date` header, not the clock: "heute" means the day the mail was *sent*, and that also
  completes a "05.01." with the right year. It is passed in, which is what makes it unit-testable.

Run the tests with `cargo test`.

## Setup

Needs the Rust toolchain plus the native TLS dependencies:

```
sudo apt-get install build-essential libssl-dev pkg-config
```

## Build & run

```
cargo build
cargo run -- --config config/config-test.json [--log-debug]
```

Release build:

```
cargo build --release
./target/release/delivery2door --config config/config-test.json
```

## Configuration

```json
{
    "configVersion": 1,
    "general": {
        "queryIntervalSeconds": 600,
        "toleranceMinutes": 120,
        "fullDayStartHour": 8,
        "fullDayEndHour": 20,
        "logRetentionDays": 180
    },
    "httpPort": 3002,
    "users": [
        { "username": "...", "password": "..." }
    ],
    "doorbell": {
        "baseUrl": "http://localhost:3001",
        "apiToken": "one of the doorbell's apiTokens"
    },
    "ruleCreation": {
        "namePrefix": "DHL",
        "autoAck": true,
        "singleShot": false,
        "deleteAtEnd": true
    },
    "sources": [
        {
            "type": "mail",
            "server": "mail.example.de",
            "port": 143,
            "user": "...",
            "pass": "...",
            "restrictToFolder": "Inbox/test-delivery",
            "senderMasks": ["@dhl.de"],
            "lookBackDays": 14,
            "crawler": "dhl-mail"
        }
    ],
    "crawlers": {
        "dhl-mail": {
            "deliveryIdentifier": "piececode=([A-Za-z0-9]+)",
            "deliveryDateToday": "heute zwischen {Time} - {Time} Uhr",
            "deliveryDateFuture": "am {Weekday}, den {DD.MM}"
        }
    }
}
```

### configVersion

A number raised by hand with every change of the config. It is shown on the main
page, and running the service with a raised config version means that mails are processed again.

### general

`toleranceMinutes` (default 120), `fullDayStartHour` (8), `fullDayEndHour` (20) and
`logRetentionDays` (180) may be omitted.

`fullDayStartHour` / `fullDayEndHour` do two jobs. They are the span assumed for a day announced
without a time - and they are the hard bound of *every* window, whatever a mail announces. An
announcement is an unauthenticated mail and could be faked, so a delivery announced for 15:00 - 24:00
opens the door from 13:00 to 20:00, not into the night. During the day the bound costs nothing:
whoever is at home opens for a parcel service anyway. An announcement lying outside the hours
completely is refused with a warning, and no rule is created for it.

`fullDayEndHour` may be 24, which means midnight and leaves the evening unbounded. Startup fails if
the two do not span anything, since that would refuse every announcement.

### users, doorbell, ruleCreation

* `users` - login for the web UI, plain text in the config, same as in the doorbell server.
* `doorbell.apiToken` - has to be one of the tokens in the doorbell's own `apiTokens`. Startup fails if
  it is empty, since reaching the doorbell service is the whole point.
* `ruleCreation` - the whole section may be omitted; the defaults are `autoAck` on, `singleShot` off
  and `deleteAtEnd` on. `singleShot` is deliberately off: the courier may ring twice, and a second
  parcel can arrive in the same window.

### sources

* `restrictToFolder` - only this IMAP folder is searched. Mails are fetched with `BODY.PEEK`, so
  they stay unread.
* `senderMasks` - optional list, becomes an IMAP `FROM` search (substring match per entry, OR-ed).
  A list because one carrier may write from several addresses - Amazon uses `shipment-tracking@` and
  `versandbestaetigung@`. Omit it to search all mails of the folder. DHL changes its local part
  (`noreply@`, `livetracking@`, ...), so the mask is the domain `@dhl.de`; what really decides
  whether a mail is an announcement is the crawler's `deliveryIdentifier`, not the sender.
* `lookBackDays` - default 14. Mails older than this are never looked at; the IMAP server filters by
  it, so they are not even transferred.
* `crawlers` - list of entries of the `crawlers` section, all checked at startup. Every mail of the
  folder is offered to each of them, so one folder can hold the announcements of several carriers -
  only the crawler whose `deliveryIdentifier` matches reports anything. Do **not** configure two
  sources on the same folder instead: they share the record of what has already been processed and
  would skip each other's mails.
* `trashFolder` - optional, where the mails of a crawler with `deleteOrderDeliveredMails` or
  `deleteProcessedMails` go. Without
  it the mailbox the server marks as `\Trash` (RFC 6154) is used, else one named `Trash` or
  `Papierkorb`. The move is an IMAP `UID MOVE`; a server without `MOVE` gets copy, `\Deleted` and a
  `UID EXPUNGE` of exactly these mails.
* Port `993` connects with TLS, every other port with STARTTLS. A server offering neither is an
  error - the login never falls back to plaintext.

### crawlers

* `namePrefix` - optional, prefixed to the delivery id to name the rule, e.g. `DHL 123456789012` or
  `Amazon 302-5555555-5555555`. It belongs to the crawler because it says which carrier the parcel
  came from; `ruleCreation.namePrefix` is only the fallback.
* `deliveryIdentifier` - a regex. Capture group 1 is the delivery id; patterns without a group use
  the whole match. It also decides *whether* a crawler feels responsible for a mail at all, so it has
  to be specific enough not to fire on another carrier's mail.
* `deliveryDateToday` / `deliveryDateRelativeDay` / `deliveryDateFuture` - all optional; a crawler
  without any of them reports `window unknown`. Each takes one pattern or a list of them, e.g.
  `["Ankunft {Weekday}", "Zustellung: {Weekday}"]`. They are **not** regexes but literal text with
  placeholders:

  | Placeholder     | Matches                          | Example    |
  | --------------- | -------------------------------- | ---------- |
  | `{Weekday}`     | a German weekday name            | `Mittwoch` |
  | `{RelativeDay}` | a day named relative to the mail | `morgen`   |
  | `{DD.MM}`       | day and month                    | `12.08`    |
  | `{HH:MM}`       | a time of day, exactly so        | `13:45`    |
  | `{Time}`        | a time of day, any usual form    | `12h`, `12`, `12 Uhr`, `12:30`, `12.30` |

  A run of spaces in the pattern matches any whitespace, so line breaks inside the announcement do
  not break the match. A `-` standing between two placeholders (`{Time} - {Time}`) matches any dash
  or `bis`, with or without whitespace around it. Every other character is literal - `.` and `(` need
  no escaping.

  Prefer `{Time}` for a time span: carriers change how they write it. Amazon wrote
  `Zustellung heute 15:15 - 18:15` and later `Zustellung heute 12h - 16h`; the pattern
  `Zustellung heute {Time} - {Time}` takes both, as well as `12-16 Uhr` or `12 Uhr bis 16 Uhr`. A
  `{Time}` without minutes is the full hour.

  Keep a pattern as short as the announcement allows. The normalization removes the mail's own
  formatting, but not HTML markup - DHL's newer mails put HTML in the `text/plain` part as well, so
  the announcement reads `heute zwischen 13:55 - 15:25 Uhr</strong> durch Ihre Paketzustellkraft`.
  Every word beyond what identifies the announcement is one more place for a tag to break the match.

  They are checked most-precise-first, and the first one that matches decides:

  1. `deliveryDateToday` needs two `{HH:MM}` or `{Time}`; the window is those two times on the day the mail was
     **sent**, widened by `toleranceMinutes` on both sides.
  2. `deliveryDateRelativeDay` needs a `{RelativeDay}` (`heute`, `morgen`, `uebermorgen`); the window
     is the whole of that day, counted from the send day.
  3. `deliveryDateFuture` needs a `{DD.MM}` or a `{Weekday}`; the window is the whole of that day.
     With a `{DD.MM}` the year follows from the send day, and a `{Weekday}` next to it is only
     cross-checked against the date - the match is rejected if the two disagree. A `{Weekday}` alone
     (`Ankunft {Weekday}`) is the next such day after the send day, at most a week ahead: a `Montag`
     written on a Monday is the Monday after, since for the send day itself the mail says `heute`.

  "The whole of a day" is `fullDayStartHour` to `fullDayEndHour`, without tolerance - it is wide
  enough already. Whichever of the three matched, the window is narrowed to those same hours of the
  day it starts on afterwards, so the tolerance can never push a rule into the night.

  A time of `24:00` (or `24h`) is read as the end of the day.

* Block mode, for mails that list several packages - all optional, `productLine` switches it on:
  * `productLine` - regex of one product line, group 1 is the title, e.g. `(?m)^\* (.+)$`.
  * `quantityLine` - regex of the quantity after a product line, group 1 is the number, e.g.
    `Menge: (\d+)`. Without it every product counts once.
  * `deliveredMarker` - regex that makes a block a delivery report, e.g. `\bzugestellt\b`. It is
    case-sensitive on purpose: "Heute zugestellt" counts, the "Zugestellt" step of Amazon's progress
    bar at the top of every mail does not.
  * `receiver` - the receiver line a block must carry, e.g. `Patrick - Musterstadt`. Blocks for anybody
    else are skipped, even in the same mail or the same order - they are not for this door. Dashes,
    whitespace and case are not compared (the mail writes an en dash). Without it every block counts.
  * `deleteOrderDeliveredMails` - default `false`. A mail in which every block is a delivery report
    (Amazon's "Zugestellt" mail) is moved to the trash folder of the mailbox once it is processed - it
    is only noise in the inbox. A mail that also announces a package, or has no block for `receiver`,
    stays. Every move is in the service log ("Processed mail moved to trash").

  In block mode only the mail's `text/plain` part is read: it is linear and free of markup, while the
  HTML part puts tables, spans and invisible characters between the words. A mail without a plain
  text part is logged and skipped.

* Cleaning up the inbox - both optional, for any crawler:
  * `deleteProcessedMails` - default `false`. Every mail the crawler reported something in is moved to
    the trash folder once it is processed: the notification mail says what it announced, and its status
    table (see [notificationSinks](#notificationsinks)) keeps the overview. Two kinds of mail stay
    nevertheless: one with a block that is neither a window nor a delivery report - a cancellation, a
    return, a kind of mail the crawler does not know - and one whose changes the doorbell service did
    not take (it was unreachable), so reading it again after an update or a re-scan can retry them.
  * `keepMailSubject` - regex on the subject: a mail that matches is never moved, by neither of the two
    delete options. `^Bestellt:` keeps Amazon's order confirmations - the one mail of an order that is
    worth keeping, with prices and the link to the order.

  Mind that a re-scan can only read what is still in the folder: with `deleteProcessedMails`, that is
  the kept mails, so the windows of later mails are gone until the next mail about the package.

### notificationSinks

Every sink gets a `subject` and two body templates:

* `bodyDeliveryExpected` - a rule was created or moved: a delivery is expected.
* `bodyDeliveryDone` - a rule was deleted because (a package of) the delivery has arrived.

The example config keeps them to one line each, as the status table below says the rest:

```text
Amazon 305-6666666-6666666 (2): door rule moved, 2026-12-16 15:15 - 2026-12-16 21:00 (previously 2026-12-16 12:30 - 2026-12-16 20:30)
Amazon 305-6666666-6666666 (4): delivered, door rule deleted
```

Placeholders, in all three: `{event}` (`created`, `moved`, `deleted`), `{carrier}`, `{trackingNumber}`
(with the package number if the order has several), `{deliveryDate}`, `{deliveryWindow}`,
`{previousWindow}`, `{previousWindowNote}` (" (previously ...)" for a moved rule, else empty),
`{ruleId}`, `{ruleName}`, `{source}`, `{itemTitle}`, `{itemSender}`, `{itemDate}` (subject, sender and
send time of the mail that caused the notification - for a deleted rule the delivery report) and
`{remainingRulesCount}` (how many other rules of the same order are still active, 0 for a delivery that
is not split into packages), `{partialFlag}` (`"partially "`, with the trailing space, if other
packages of the order are still on their way, else empty - for `has been {partialFlag}completed`),
`{packagesDelivered}` and `{packagesTotal}` (packages of the order received, and all of them) and
`{deliveryStatus}` ("This delivery is completed", or "2 of 3 packages received for this delivery").
The last four are only set for a deleted rule.
An unknown placeholder stops the service at startup.

All notifications of one poll cycle go out as **one mail** per sink: the subject is rendered for the
first notification, with " (+N more)" if there are more, and the body holds the rendered body of each
notification, separated by an empty line.

The mails about one order form a **thread**: the first mail about a delivery id becomes the start of
its thread, and every later one replies to it (`In-Reply-To` and `References`), so Thunderbird shows
them together and the newest status table is at the end of the thread. A mail about several orders
joins the thread of the one its subject names, and starts the thread of those that have none yet. The
thread start is kept in the delivery database (table `notificationThreads`) and goes with the delivery.
Gmail threads only mails with the same subject as well, which these do not have.

Every mail ends with three parts that are not templates:

* The **status table** of every delivery the mail talks about: one row per article of every package of
  the order, not only the packages that changed. A carrier without article lists (DHL) gets one row
  per parcel. Long titles are cut, so the table stays within 78 columns:

  ```text
  Amazon 305-6666666-6666666: 1 of 5 articles delivered
  +-----+------------------------------------+---------------------------------+
  | Pkg | Article                            | Status                          |
  +-----+------------------------------------+---------------------------------+
  | 1   | product 1 with a very long titl... | expected 2026-12-16 12:30-20:30 |
  | 2   | product 2                          | expected 2026-12-16 15:15-21:00 |
  | 3   | product 3                          | expired                         |
  |     | product 4                          | expired                         |
  | 4   | product 5                          | delivered                       |
  +-----+------------------------------------+---------------------------------+
  ```

  `delivered` once a mail reported it, `expected` with the window while that is still ahead, `expired`
  once the window passed without a delivery report. An expected article without a door rule (the
  doorbell service could not be reached) is marked with `*` and a note below the table. `Pkg` is the
  number in the tracking number and the rule name, `Amazon 305-6666666-6666666 (2)`.
* `Next active delivery window: ...` - when the door opens next, over the rules of all deliveries:
  `None`, `Currently, active until 2026-12-10 20:00`, or the next window such as
  `2026-12-10 08:00 - 2026-12-10 20:00`. Overlapping windows count as one.
* A signature with version and build time, the same as the footer of the web UI.

### Supported carriers

All of them come out of the same `regexCrawler`, only the config differs:

| Crawler       | Senders                                                                                                                      | Id                                                     | Announcements                                                                                                     |
| ------------- | ---------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------- |
| `dhl-mail`    | `@dhl.de`                                                                                                                    | `piececode=...`                                        | `heute zwischen 13:45 - 15:15 Uhr ...`, `am Mittwoch, den 12.08.`                                                 |
| `amazon-mail` | `@amazon.de` - Amazon writes from `shipment-tracking@`, `versandbestaetigung@`, `bestellbestaetigung@`, `order-update@`, ... | `Bestellnr. 302-5555555-5555555`, one rule per package | `Zustellung heute 15:15 - 18:15`, `Zustellung heute 12h - 16h`, `Ankunft morgen`, `Ankunft Mittwoch`, `Zustellung: Freitag`, `Heute zugestellt` |
| `dpd-mail`    | `@service.dpd.de`                                                                                                            | `parcelno=MPS01234567890123...`                        | `heute zwischen 13:11 und 15:11 Uhr`                                                                              |

DPD sends an HTML-only mail ("Predict") on the delivery day. Its tracking links carry the parcel
number as `parcelno=MPS<parcel number><shipping date>`; the crawler takes the 14 digit parcel number
that the mail also shows, so `DPD 01234567890123`:

```json
"dpd-mail": {
    "namePrefix": "DPD",
    "deliveryIdentifier": "dpd\\.de/[^\"\\s]*parcelno=(?:MPS)?([0-9]{14})",
    "deliveryDateToday": "zwischen {Time} und {Time} Uhr"
}
```

The pattern starts at `zwischen` because DPD puts a `<span>` between `heute` and `zwischen`.

Amazon sends the order confirmation (`Zustellung: Freitag` or `Ankunft Mittwoch`), the shipping
confirmation (`Ankunft morgen`), the `In Zustellung` mail on the delivery day (`Ankunft heute`, or a
precise `Zustellung heute 15:15 - 18:15` or `Zustellung heute 12h - 16h`) and the `Zugestellt` mail. Every one of them lists the
packages as blocks, so the crawler runs in block mode, see [Packages](#packages-amazon):

```json
"amazon-mail": {
    "namePrefix": "Amazon",
    "receiver": "Patrick - Musterstadt",
    "deliveryIdentifier": "Bestellnr\\.(?:\\s|<[^>]*>|\\p{Cf})*([0-9]{3}-[0-9]{7}-[0-9]{7})",
    "deliveryDateToday": "Zustellung heute {Time} - {Time}",
    "deliveryDateRelativeDay": "Ankunft {RelativeDay}",
    "deliveryDateFuture": ["Ankunft {Weekday}", "Zustellung: {Weekday}"],
    "deliveredMarker": "\\bzugestellt\\b",
    "productLine": "(?m)^\\* (.+)$",
    "quantityLine": "Menge: (\\d+)",
    "deleteOrderDeliveredMails": true,
    "deleteProcessedMails": true,
    "keepMailSubject": "^Bestellt:"
}
```

Note that all searching happens in the MIME parts decoded to text, not in the raw mail source -
`piececode=3D123456789012` in a raw link would otherwise yield the delivery id `3D123456789012`,
since `=3D` is an encoded "=". The raw source is only used for documents that cannot be decoded.

## Web UI

On `http://localhost:<httpPort>`, login with one of the configured `users`:

* **Main page** - sources, last and next poll, how many deliveries are active, how many mails have
  been looked at, and the `configVersion` of the loaded config. **Poll mails now** starts a poll
  cycle right away instead of waiting for `queryIntervalSeconds`.
* **Deliveries** - one row per package with its window, products (titles on hover), state and rule
  id. The rule id only shows while the package is still to come - `not created` if the doorbell
  service could not be reached (the next mail about the package tries again). Every other row says
  `deleted`: removed on delivery, or by the doorbell itself at the end of the window. States: `active`, `expired` (window passed without a delivery report), `delivered` and
  `done`. Below it the mails
  that were looked at, including the ones with no delivery id in them, each with its **processing
  result**: what it did per delivery or package (`302-1111111-1111111 (2): window updated,
  2026-12-21 10:00-18:00`, `rule created, ...`, `unchanged`, `delivered`, ...), `no delivery window
  found` for an announcement no date pattern matched - the sign that a pattern needs an update - and
  `nothing found` for a mail without a delivery id. Per source a **Re-scan**
  button, which forgets its processed items, its read position and its deliveries so the next poll
  reads the folder again from `lookBackDays`. Existing rules are left alone - they delete themselves.
  Mails moved to the trash (`deleteProcessedMails`, `deleteOrderDeliveredMails`) are not read again.
* **Service log** - the persistent event log (`data/serviceLog.sqlite`), same layout as the doorbell's
  server log.

## Data directory

Created on the first start, `.gitignore`d:

* `data/deliveries.sqlite` - processed items, source positions and the delivery-to-rule mapping.
  Kept for 30 days: after every poll cycle, deliveries whose windows all ended longer ago and mails
  processed longer ago are deleted - never less than `lookBackDays` + 1, so a forgotten mail is out of
  the search and cannot be processed again. The service log keeps its own `logRetentionDays`.
* `data/serviceLog.sqlite` - the service log
* `data/sessions.json` - web UI sessions

```
sqlite3 -header -column data/deliveries.sqlite "SELECT * FROM deliveryAnnouncements;"
sqlite3 -header -column data/deliveries.sqlite "SELECT * FROM sourceState;"
```

## Build and deploy for Raspberry Pi

Mirrors the doorbell server's `scripts/`, minus the broker and the tunnel - this service only reaches
out as a client (IMAP to the provider, HTTP to the doorbell service).

* `scripts/prepare-raspi.sh` once: Rust, build tools, `sqlite3`, the directories, and the systemd
  service. Skips rustup if the Pi already has it from the doorbell setup.
* `scripts/build-and-deploy-raspi.sh` for every deployment: transfers `src/`, `static/`, `templates/`,
  `Cargo.toml`, `Cargo.lock`, `build.rs` and `config/config-release.json`, builds on the Pi and
  restarts the service. `data/` is never touched, so the databases survive.
* `scripts/prepare-service-raspi.sh` to (re-)install just the systemd unit.
* `scripts/terminate-service-sigterm.sh` to stop a locally running instance the way systemd would.

The unit is ordered `After=doorbell.service` and waits 15 s before the first poll, so the doorbell's
HTTP port is open by the time the first rule is created.

```
sudo systemctl {start|stop|restart|status} delivery2door.service
journalctl -u delivery2door.service -f
```
