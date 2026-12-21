use crate::crawlers::deliveryWindow::DeliveryWindow;
use crate::deliveries::announcementStore::{AnnouncementState, DeliveryAnnouncement, PackageProduct};

use chrono::{DateTime, Local};

/// The widest a table gets, so it fits the line of a mail client without wrapping. Long article
/// titles are cut to make it fit.
const MAX_WIDTH: usize = 78;
/// An article column narrower than this says nothing any more; the table gets wider instead.
const MIN_ARTICLE_WIDTH: usize = 20;
/// What a cut title ends with.
const ELLIPSIS: &str = "...";

/// One delivery whose status a notification mail shows: an Amazon order, a DHL parcel.
pub struct DeliveryStatus<'a> {
    /// The rule name prefix of the delivery, e.g. "Amazon".
    pub carrier: &'a str,
    pub deliveryId: &'a str,
    /// All packages of the delivery, as stored.
    pub packages: &'a [DeliveryAnnouncement],
}

/// The status of every article of the given deliveries, as plain text tables - one per delivery, with
/// a heading line, separated by an empty line. Empty if there is nothing to show.
///
/// ```text
/// Amazon 305-6666666-6666666: 1 of 3 articles delivered
/// +-----+----------------------------------+-----------------------------------+
/// | Pkg | Article                          | Status                            |
/// +-----+----------------------------------+-----------------------------------+
/// | 1   | product 1 with a very long ti... | delivered                         |
/// | 2   | product 2                        | expected 2026-12-16 14:30-18:30   |
/// |     | 2x product 3                     | expected 2026-12-16 14:30-18:30   |
/// +-----+----------------------------------+-----------------------------------+
/// ```
///
/// An article is `delivered` once a mail reported it, `expected` with its window while that is still
/// ahead, and `expired` once the window passed without a delivery report. An expected one without a
/// rule in the doorbell service is marked, with a note below the table: the door does not open for it.
/// A carrier without article lists (DHL) gets one row per parcel.
pub fn renderStatusTables(deliveries: &[DeliveryStatus<'_>], now: DateTime<Local>) -> String {
    deliveries.iter().filter_map(|delivery| renderOne(delivery, now)).collect::<Vec<_>>().join("\n\n")
}

struct Row {
    package: String,
    article: String,
    status: String,
}

fn renderOne(delivery: &DeliveryStatus<'_>, now: DateTime<Local>) -> Option<String> {
    let mut packages: Vec<&DeliveryAnnouncement> = delivery
        .packages
        .iter()
        // A package closed because its products went with another one has nothing left to show.
        .filter(|package| !(package.state == AnnouncementState::Done && hasProducts(delivery) && package.products.is_empty()))
        .collect();
    packages.sort_by_key(|package| package.packageNo);

    let mut rows: Vec<Row> = Vec::new();
    for package in packages {
        let number = package.packageNo.to_string();
        if package.products.is_empty() {
            rows.push(Row {
                package: number,
                article: "-".to_string(),
                status: statusOf(package, None, now),
            });
            continue;
        }
        for (index, product) in package.products.iter().enumerate() {
            rows.push(Row {
                // The number on the first row only, so the packages stand out as groups.
                package: if index == 0 { number.clone() } else { String::new() },
                article: articleOf(product),
                status: statusOf(package, Some(product), now),
            });
        }
    }
    if rows.is_empty() {
        return None;
    }

    let name = format!("{} {}", delivery.carrier, delivery.deliveryId).trim().to_string();
    let heading = if hasProducts(delivery) {
        let delivered = rows.iter().filter(|row| row.status == STATUS_DELIVERED).count();
        let noun = if rows.len() == 1 { "article" } else { "articles" };
        format!("{}: {} of {} {} delivered", name, delivered, rows.len(), noun)
    } else {
        name
    };
    let mut text = format!("{}\n{}", heading, renderTable(&rows));
    if rows.iter().any(|row| row.status.ends_with(NO_RULE_MARK)) {
        text.push_str(NO_RULE_NOTE);
    }
    Some(text)
}

/// Whether the delivery lists articles at all - an Amazon order does, a DHL parcel does not.
fn hasProducts(delivery: &DeliveryStatus<'_>) -> bool {
    delivery.packages.iter().any(|package| !package.products.is_empty())
}

const STATUS_DELIVERED: &str = "delivered";
/// Marks an expected article the doorbell has no rule for - it could not be reached.
const NO_RULE_MARK: &str = " *";
const NO_RULE_NOTE: &str = "\n* no door rule: the doorbell service could not be reached";

fn statusOf(package: &DeliveryAnnouncement, product: Option<&PackageProduct>, now: DateTime<Local>) -> String {
    if package.state == AnnouncementState::Delivered || product.is_some_and(|p| p.delivered) {
        return STATUS_DELIVERED.to_string();
    }
    if package.window.to <= now {
        return "expired".to_string();
    }
    let noRule = if package.ruleId.is_none() { NO_RULE_MARK } else { "" };
    format!("expected {}{}", windowText(&package.window), noRule)
}

/// A window as short as it can be said: the day once if it starts and ends on it.
pub fn windowText(window: &DeliveryWindow) -> String {
    if window.from.date_naive() == window.to.date_naive() {
        format!("{}-{}", window.from.format("%Y-%m-%d %H:%M"), window.to.format("%H:%M"))
    } else {
        format!("{}-{}", window.from.format("%Y-%m-%d %H:%M"), window.to.format("%Y-%m-%d %H:%M"))
    }
}

fn articleOf(product: &PackageProduct) -> String {
    if product.quantity > 1 {
        format!("{}x {}", product.quantity, product.title)
    } else {
        product.title.clone()
    }
}

fn renderTable(rows: &[Row]) -> String {
    const PACKAGE_HEADER: &str = "Pkg";
    const ARTICLE_HEADER: &str = "Article";
    const STATUS_HEADER: &str = "Status";

    let widest = |header: &str, cell: fn(&Row) -> &str| rows.iter().map(|row| width(cell(row))).max().unwrap_or(0).max(width(header));
    let packageWidth = widest(PACKAGE_HEADER, |row| &row.package);
    let statusWidth = widest(STATUS_HEADER, |row| &row.status);
    // "| " + package + " | " + article + " | " + status + " |"
    let room = MAX_WIDTH.saturating_sub(packageWidth + statusWidth + 10).max(MIN_ARTICLE_WIDTH);
    let articleWidth = widest(ARTICLE_HEADER, |row| &row.article).min(room);

    let separator = format!(
        "+{}+{}+{}+",
        "-".repeat(packageWidth + 2),
        "-".repeat(articleWidth + 2),
        "-".repeat(statusWidth + 2)
    );
    let line = |package: &str, article: &str, status: &str| {
        format!(
            "| {} | {} | {} |",
            pad(package, packageWidth),
            pad(&cut(article, articleWidth), articleWidth),
            pad(status, statusWidth)
        )
    };

    let mut lines = vec![
        separator.clone(),
        line(PACKAGE_HEADER, ARTICLE_HEADER, STATUS_HEADER),
        separator.clone(),
    ];
    lines.extend(rows.iter().map(|row| line(&row.package, &row.article, &row.status)));
    lines.push(separator);
    lines.join("\n")
}

/// Width of a text in a monospaced font: one column per character. Good enough for the umlauts and
/// dashes of German article titles.
fn width(text: &str) -> usize {
    text.chars().count()
}

fn pad(text: &str, columns: usize) -> String {
    format!("{}{}", text, " ".repeat(columns.saturating_sub(width(text))))
}

/// The text cut to `columns`, ending in "..." if something was cut off.
fn cut(text: &str, columns: usize) -> String {
    if width(text) <= columns {
        return text.to_string();
    }
    let kept: String = text.chars().take(columns.saturating_sub(ELLIPSIS.len())).collect();
    format!("{}{}", kept.trim_end(), ELLIPSIS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, day, hour, minute, 0).unwrap()
    }

    fn product(title: &str, quantity: u32, delivered: bool) -> PackageProduct {
        PackageProduct {
            title: title.to_string(),
            quantity,
            delivered,
        }
    }

    fn package(
        packageNo: u32,
        state: AnnouncementState,
        window: (DateTime<Local>, DateTime<Local>),
        ruleId: Option<i64>,
        products: Vec<PackageProduct>,
    ) -> DeliveryAnnouncement {
        DeliveryAnnouncement {
            deliveryId: "305-6666666-6666666".to_string(),
            packageNo,
            sourceName: "mail".to_string(),
            crawlerName: "amazon-mail".to_string(),
            ruleId,
            window: DeliveryWindow {
                from: window.0,
                to: window.1,
            },
            state,
            products,
            firstSeen: at(14, 23, 27),
            lastUpdated: at(16, 9, 37),
            announcedAt: at(16, 9, 37),
        }
    }

    #[test]
    fn everyArticleOfAnOrderGetsARowWithItsStatus() {
        let packages = vec![
            package(
                1,
                AnnouncementState::Delivered,
                (at(16, 12, 30), at(16, 20, 30)),
                None,
                vec![product(
                    "product 1 with a very long title \u{2013} that has to be cut (15ml)",
                    1,
                    true,
                )],
            ),
            package(
                2,
                AnnouncementState::Active,
                (at(16, 15, 15), at(16, 21, 0)),
                Some(32),
                vec![
                    product("product 2 with a title that fits", 1, false),
                    product("product 3", 2, false),
                ],
            ),
            package(
                3,
                AnnouncementState::Expired,
                (at(15, 8, 0), at(15, 21, 0)),
                Some(33),
                vec![product("product 4", 1, false)],
            ),
            // Its products went with package 2: nothing to show.
            package(4, AnnouncementState::Done, (at(17, 8, 0), at(17, 21, 0)), None, Vec::new()),
            // Announced, but the doorbell service could not be reached.
            package(
                5,
                AnnouncementState::Active,
                (at(17, 8, 0), at(17, 21, 0)),
                None,
                vec![product("product 5", 1, false)],
            ),
        ];
        let table = renderStatusTables(
            &[DeliveryStatus {
                carrier: "Amazon",
                deliveryId: "305-6666666-6666666",
                packages: &packages,
            }],
            at(16, 13, 7),
        );
        let expected = "\
Amazon 305-6666666-6666666: 1 of 5 articles delivered
+-----+----------------------------------+-----------------------------------+
| Pkg | Article                          | Status                            |
+-----+----------------------------------+-----------------------------------+
| 1   | product 1 with a very long ti... | delivered                         |
| 2   | product 2 with a title that fits | expected 2026-12-16 15:15-21:00   |
|     | 2x product 3                     | expected 2026-12-16 15:15-21:00   |
| 3   | product 4                        | expired                           |
| 5   | product 5                        | expected 2026-12-17 08:00-21:00 * |
+-----+----------------------------------+-----------------------------------+
* no door rule: the doorbell service could not be reached";
        assert_eq!(table, expected, "\n{}", table);
        assert!(table.lines().all(|line| width(line) <= MAX_WIDTH));
    }

    #[test]
    fn aParcelWithoutArticlesIsOneRow() {
        let mut parcel = package(1, AnnouncementState::Active, (at(16, 11, 55), at(16, 17, 25)), Some(7), Vec::new());
        parcel.deliveryId = "00340434161234567890".to_string();
        let packages = [parcel];
        let dhl = DeliveryStatus {
            carrier: "DHL",
            deliveryId: "00340434161234567890",
            packages: &packages,
        };
        assert_eq!(
            renderStatusTables(&[dhl], at(16, 12, 0)),
            "\
DHL 00340434161234567890
+-----+---------+---------------------------------+
| Pkg | Article | Status                          |
+-----+---------+---------------------------------+
| 1   | -       | expected 2026-12-16 11:55-17:25 |
+-----+---------+---------------------------------+"
        );
        // Over without a report.
        let dhl = DeliveryStatus {
            carrier: "DHL",
            deliveryId: "00340434161234567890",
            packages: &packages,
        };
        assert!(renderStatusTables(&[dhl], at(16, 18, 0)).contains("| 1   | -       | expired |"));
    }

    #[test]
    fn severalDeliveriesAreSeparatedByAnEmptyLine() {
        let first = [package(
            1,
            AnnouncementState::Delivered,
            (at(16, 8, 0), at(16, 21, 0)),
            None,
            vec![product("A", 1, true)],
        )];
        let second = [package(
            1,
            AnnouncementState::Active,
            (at(17, 8, 0), at(17, 21, 0)),
            Some(1),
            vec![product("B", 1, false)],
        )];
        let table = renderStatusTables(
            &[
                DeliveryStatus {
                    carrier: "Amazon",
                    deliveryId: "305-1",
                    packages: &first,
                },
                DeliveryStatus {
                    carrier: "Amazon",
                    deliveryId: "305-2",
                    packages: &second,
                },
                // Nothing stored for it (any more): left out.
                DeliveryStatus {
                    carrier: "Amazon",
                    deliveryId: "305-3",
                    packages: &[],
                },
            ],
            at(16, 22, 0),
        );
        let blocks: Vec<&str> = table.split("\n\n").collect();
        assert_eq!(blocks.len(), 2, "{}", table);
        assert!(blocks[0].starts_with("Amazon 305-1: 1 of 1 article delivered\n"), "{}", blocks[0]);
        assert!(blocks[1].starts_with("Amazon 305-2: 0 of 1 article delivered\n"), "{}", blocks[1]);
    }

    #[test]
    fn aWindowOverMidnightNamesBothDays() {
        let window = DeliveryWindow {
            from: at(16, 22, 0),
            to: at(17, 1, 0),
        };
        assert_eq!(windowText(&window), "2026-12-16 22:00-2026-12-17 01:00");
    }

    #[test]
    fn longTitlesAreCutWithAnEllipsis() {
        assert_eq!(cut("product 1 title", 20), "product 1 title");
        // A space before the cut is dropped.
        assert_eq!(cut("product 1 with a long title", 20), "product 1 with a...");
        // Characters, not bytes: umlauts count once.
        assert_eq!(cut("Grüße für Größe äöü", 19), "Grüße für Größe äöü");
    }
}
