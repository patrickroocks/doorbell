use crate::common::CrawlItem;
use crate::configStore::CrawlerConfig;
use crate::crawlers::blockMode::{BlockPatterns, comparableReceiver, findBlocks};
use crate::crawlers::crawler::{Crawler, DeliveryAnnouncement};
use crate::crawlers::datePattern::{DatePattern, PatternError};
use crate::crawlers::deliveryWindow::{DatePatterns, DeliveryWindow, WindowRules, findWindow};
use crate::util::textNormalize::normalizeForParsing;

use regex::Regex;
use tracing::{debug, warn};

/// Crawler that finds delivery ids and delivery windows by applying configured patterns.
///
/// This covers the "dhl-mail" crawler and every other announcement that can be described by a
/// pattern - the crawler itself has no provider specific knowledge.
///
/// With `productLine` configured it works in block mode (see `blockMode`): one announcement per
/// package, read from the plain text part only.
pub struct RegexCrawler {
    name: String,
    namePrefix: String,
    deliveryIdentifier: Regex,
    datePatterns: DatePatterns,
    windowRules: WindowRules,
    blocks: Option<BlockPatterns>,
    deleteOrderDeliveredMails: bool,
    deleteProcessedMails: bool,
    keepMailSubject: Option<Regex>,
}

/// Why a crawler could not be built from its config entry.
///
/// The variants are named after the config keys they belong to, so the shared prefix is intended.
#[derive(Debug)]
#[allow(clippy::enum_variant_names)]
pub enum CrawlerError {
    DeliveryIdentifier(regex::Error),
    DeliveryDateToday(PatternError),
    DeliveryDateRelativeDay(PatternError),
    DeliveryDateFuture(PatternError),
    ProductLine(regex::Error),
    QuantityLine(regex::Error),
    DeliveredMarker(regex::Error),
    KeepMailSubject(regex::Error),
}

impl std::fmt::Display for CrawlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CrawlerError::DeliveryIdentifier(e) => write!(f, "deliveryIdentifier: {}", e),
            CrawlerError::DeliveryDateToday(e) => write!(f, "deliveryDateToday: {}", e),
            CrawlerError::DeliveryDateRelativeDay(e) => write!(f, "deliveryDateRelativeDay: {}", e),
            CrawlerError::DeliveryDateFuture(e) => write!(f, "deliveryDateFuture: {}", e),
            CrawlerError::ProductLine(e) => write!(f, "productLine: {}", e),
            CrawlerError::QuantityLine(e) => write!(f, "quantityLine: {}", e),
            CrawlerError::DeliveredMarker(e) => write!(f, "deliveredMarker: {}", e),
            CrawlerError::KeepMailSubject(e) => write!(f, "keepMailSubject: {}", e),
        }
    }
}

impl RegexCrawler {
    pub fn new(name: &str, cfg: &CrawlerConfig, windowRules: WindowRules) -> Result<Self, CrawlerError> {
        let compilePattern = |patterns: &Vec<String>| -> Result<Vec<DatePattern>, PatternError> {
            patterns.iter().map(|pattern| DatePattern::new(pattern)).collect()
        };
        let compileRegex = |pattern: &Option<String>| pattern.as_deref().map(Regex::new).transpose();

        let blocks = match compileRegex(&cfg.productLine).map_err(CrawlerError::ProductLine)? {
            Some(productLine) => Some(BlockPatterns {
                productLine,
                quantityLine: compileRegex(&cfg.quantityLine).map_err(CrawlerError::QuantityLine)?,
                deliveredMarker: compileRegex(&cfg.deliveredMarker).map_err(CrawlerError::DeliveredMarker)?,
                receiver: cfg.receiver.as_deref().map(comparableReceiver),
            }),
            None => None,
        };

        Ok(RegexCrawler {
            name: name.to_string(),
            namePrefix: cfg.namePrefix.clone().unwrap_or_default(),
            deliveryIdentifier: Regex::new(&cfg.deliveryIdentifier).map_err(CrawlerError::DeliveryIdentifier)?,
            datePatterns: DatePatterns {
                today: compilePattern(&cfg.deliveryDateToday).map_err(CrawlerError::DeliveryDateToday)?,
                relativeDay: compilePattern(&cfg.deliveryDateRelativeDay).map_err(CrawlerError::DeliveryDateRelativeDay)?,
                future: compilePattern(&cfg.deliveryDateFuture).map_err(CrawlerError::DeliveryDateFuture)?,
            },
            windowRules,
            blocks,
            deleteOrderDeliveredMails: cfg.deleteOrderDeliveredMails,
            deleteProcessedMails: cfg.deleteProcessedMails,
            keepMailSubject: compileRegex(&cfg.keepMailSubject).map_err(CrawlerError::KeepMailSubject)?,
        })
    }

    /// All delivery ids of the item, without duplicates, in order of appearance.
    fn findDeliveryIds(&self, item: &CrawlItem) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for text in item.searchTexts() {
            for captures in self.deliveryIdentifier.captures_iter(text) {
                // Group 1 is the id; patterns without a group deliver the whole match instead.
                let deliveryId = match captures.get(1) {
                    Some(group) => group.as_str(),
                    None => captures.get(0).map_or("", |m| m.as_str()),
                };
                // The same id usually appears in the raw source and again in the decoded parts.
                if !deliveryId.is_empty() && !ids.iter().any(|id| id == deliveryId) {
                    ids.push(deliveryId.to_string());
                }
            }
        }
        ids
    }

    /// The delivery window of the item, from the first of its texts that announces one.
    ///
    /// Every text is normalized first, because the announcement is torn apart by the mail's
    /// formatting. Usually the mail's plain text part is the one that answers.
    ///
    /// All dates are resolved against the item's send time, so a window does not depend on when the
    /// poll cycle happened to pick the item up.
    fn findDeliveryWindow(&self, item: &CrawlItem) -> Option<DeliveryWindow> {
        if self.datePatterns.isEmpty() {
            return None;
        }
        for text in item.searchTexts() {
            let normalized = normalizeForParsing(text);
            if let Some(window) = findWindow(&normalized, &self.datePatterns, &self.windowRules, item.sentAt) {
                return Some(window);
            }
        }
        debug!("No delivery window found in {}", item.itemId);
        None
    }
}

impl Crawler for RegexCrawler {
    fn name(&self) -> &str {
        &self.name
    }

    fn namePrefix(&self) -> &str {
        &self.namePrefix
    }

    fn trashesAfterProcessing(&self, item: &CrawlItem, announcements: &[DeliveryAnnouncement]) -> bool {
        if announcements.is_empty() || self.keepMailSubject.as_ref().is_some_and(|keep| keep.is_match(&item.title)) {
            return false;
        }
        if self.deleteOrderDeliveredMails && announcements.iter().all(|a| a.delivered) {
            return true;
        }
        // A block that is neither a window nor a delivery report was not understood - a cancellation,
        // a return, a new kind of mail. The mail stays, so it can be read by its owner.
        self.deleteProcessedMails && announcements.iter().all(|a| a.delivered || a.window.is_some())
    }

    fn findAnnouncements(&self, item: &CrawlItem) -> Vec<DeliveryAnnouncement> {
        if let Some(blocks) = &self.blocks {
            let Some(plainText) = &item.plainText else {
                // Block mode reads the plain text only; the HTML part is not cut into blocks.
                if !self.findDeliveryIds(item).is_empty() {
                    warn!(
                        "{}: {} has no plain text part, its packages cannot be read",
                        self.name, item.description
                    );
                }
                return Vec::new();
            };
            return findBlocks(
                plainText,
                &self.deliveryIdentifier,
                blocks,
                &self.datePatterns,
                &self.windowRules,
                item.sentAt,
            );
        }

        let ids = self.findDeliveryIds(item);
        if ids.is_empty() {
            return Vec::new();
        }

        // The window is a property of the document, so it is searched once and shared by all ids.
        let window = self.findDeliveryWindow(item);
        ids.into_iter()
            .map(|deliveryId| DeliveryAnnouncement {
                deliveryId,
                window: window.clone(),
                products: Vec::new(),
                delivered: false,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Local, NaiveDate, TimeZone};

    /// Excerpt of a real DPD "Predict" mail, as its decoded `text/html` part reads. DPD sends no plain
    /// text part, and the announcement has a `<span>` in the middle of the sentence.
    const DPD_HTML: &str = r#"<td align="center" valign="top" style="font-family:Arial, sans-serif; font-size:21px; line-height:25px; color:#FFFFFF; font-weight:300;">Ihr Paket kommt heute<span class="em_mob_block"></span> zwischen 13:11 und 15:11 Uhr.</td></tr>
<td align="left" valign="top" style="font-family:Arial, sans-serif; font-size:16px; line-height:21px; color:#414042; font-weight:300;">Absender GmbH<br /><a href="https://my.dpd.de/redirect.aspx?action=2&parcelno=MPS0123456789012320261109&locale=de_DE&utm_source=predict&utm_medium=email&utm_campaign=pr-einr&utm_content=link-psnr" target="_blank" style="text-decoration:underline; color:#414042;"><span style="text-decoration:underline; color:#414042;">01234567890123</span></a></td>
<a href="https://my.dpd.de/redirect.aspx?action=2&parcelno=MPS0123456789012320261109&locale=de_DE&utm_source=predict&utm_medium=email&utm_campaign=pr-ausr&utm_content=btn-live-track" target="_blank">Paket live verfolgen</a>"#;

    /// Excerpt of a real Amazon "In Zustellung" mail of shipment-tracking@amazon.de, sent 2026-11-26
    /// 11:21, as its decoded `text/plain` part reads. No time of day, only "Ankunft heute".
    const AMAZON_ARRIVAL_TODAY_PLAIN: &str = "Bestellt\r\n\r\nVersendet\r\n\r\nIn Zustellung\r\n\r\nZugestellt\r\n\r\n\r\n\r\n\r\n\r\n\
        Ankunft heute\r\n\r\n\r\n\r\nPatrick \u{2013} Musterstadt\r\n\r\nBestellnr.\r\n302-1111111-1111111\r\n\r\n\r\n\r\n\
        Lieferung verfolgen\r\nhttps://www.amazon.de/progress-tracker/package?_encoding=UTF8&orderId=302-1111111-1111111&packageIndex=0\r\n";

    /// The same announcement in the mail's decoded `text/html` part. The order number is in a `<span>`
    /// of its own and starts with an invisible U+202B (right-to-left embedding).
    const AMAZON_ARRIVAL_TODAY_HTML: &str = "<span class=\"rio-text rio-text-2786\">Ankunft heute</span></div></td></tr>\
        <tr><td align=\"left\" style=\"font-size:0px;padding:0;word-break:break-word;\"><div style=\"font-size:15px;\">\
        <span class=\"rio-text rio-text-2789\"><b>Patrick \u{2013} Musterstadt</b></span></div></td></tr>\
        <tr><td align=\"left\" style=\"font-size:0px;padding:0;word-break:break-word;\"><div style=\"font-size:15px;\">\
        <span class=\"rio-text rio-text-2792\"><span>Bestellnr.</span> <span>\u{202b}302-1111111-1111111</span></span></div></td></tr>";

    fn localTime(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> chrono::DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(year, month, day).unwrap().and_hms_opt(hour, minute, 0).unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    fn testRules() -> WindowRules {
        WindowRules {
            tolerance: Duration::minutes(120),
            fullDayStartHour: 8,
            fullDayEndHour: 20,
        }
    }

    /// The "dpd-mail" entry of the config.
    fn dpdCrawler() -> RegexCrawler {
        let cfg = CrawlerConfig {
            namePrefix: Some("DPD".to_string()),
            deliveryIdentifier: r#"dpd\.de/[^"\s]*parcelno=(?:MPS)?([0-9]{14})"#.to_string(),
            deliveryDateToday: vec!["zwischen {HH:MM} und {HH:MM} Uhr".to_string()],
            ..CrawlerConfig::default()
        };
        RegexCrawler::new("dpd-mail", &cfg, testRules()).unwrap()
    }

    /// The "amazon-mail" entry of the config. Between "Bestellnr." and the number the identifier
    /// skips whitespace, HTML tags and invisible format characters, so the HTML part works as well.
    fn amazonCrawler() -> RegexCrawler {
        let cfg = CrawlerConfig {
            namePrefix: Some("Amazon".to_string()),
            deliveryIdentifier: r"Bestellnr\.(?:\s|<[^>]*>|\p{Cf})*([0-9]{3}-[0-9]{7}-[0-9]{7})".to_string(),
            deliveryDateToday: vec!["Zustellung heute {Time} - {Time}".to_string()],
            deliveryDateRelativeDay: vec!["Ankunft {RelativeDay}".to_string()],
            ..CrawlerConfig::default()
        };
        RegexCrawler::new("amazon-mail", &cfg, testRules()).unwrap()
    }

    fn itemOf(decodedText: &str) -> CrawlItem {
        mailItem(&[decodedText], localTime(2026, 11, 10, 9, 52))
    }

    fn mailItem(decodedTexts: &[&str], sentAt: chrono::DateTime<Local>) -> CrawlItem {
        CrawlItem {
            itemId: "<test@example.de>".to_string(),
            sequence: None,
            description: "test".to_string(),
            title: "test".to_string(),
            sender: "test@example.de".to_string(),
            sentAt,
            rawText: String::new(),
            decodedTexts: decodedTexts.iter().map(|t| t.to_string()).collect(),
            plainText: None,
        }
    }

    #[test]
    fn dpdMailYieldsParcelNumberAndTodayWindow() {
        let announcements = dpdCrawler().findAnnouncements(&itemOf(DPD_HTML));
        // The same parcel is linked twice; the "MPS" prefix and the date suffix are not part of the id,
        // which is the parcel number the mail shows.
        assert_eq!(announcements.len(), 1);
        assert_eq!(announcements[0].deliveryId, "01234567890123");
        let window = announcements[0].window.as_ref().expect("window has to be found");
        assert_eq!(window.from, localTime(2026, 11, 10, 11, 11));
        assert_eq!(window.to, localTime(2026, 11, 10, 17, 11));
    }

    #[test]
    fn dpdCrawlerIgnoresOtherCarriers() {
        let dhl = r#"<a href="https://www.dhl.de/de/privatkunden/pakete-empfangen/verfolgen.html?piececode=123456789012">"#;
        assert!(dpdCrawler().findAnnouncements(&itemOf(dhl)).is_empty());
    }

    // ---------------------------- Amazon ----------------------------

    /// The whole day the mail was sent on: "Ankunft heute" names no time.
    fn assertArrivalOn26thOfNovember(announcements: &[DeliveryAnnouncement]) {
        assert_eq!(announcements.len(), 1);
        assert_eq!(announcements[0].deliveryId, "302-1111111-1111111");
        let window = announcements[0].window.as_ref().expect("window has to be found");
        assert_eq!(window.from, localTime(2026, 11, 26, 8, 0));
        assert_eq!(window.to, localTime(2026, 11, 26, 20, 0));
    }

    #[test]
    fn amazonArrivalTodayMailYieldsOrderNumberAndWholeDay() {
        // Both parts, as the mail source delivers them; the order number is reported once.
        let item = mailItem(
            &[AMAZON_ARRIVAL_TODAY_PLAIN, AMAZON_ARRIVAL_TODAY_HTML],
            localTime(2026, 11, 26, 11, 21),
        );
        assertArrivalOn26thOfNovember(&amazonCrawler().findAnnouncements(&item));
    }

    #[test]
    fn amazonArrivalTodayIsFoundInThePlainTextPartAlone() {
        let item = mailItem(&[AMAZON_ARRIVAL_TODAY_PLAIN], localTime(2026, 11, 26, 11, 21));
        assertArrivalOn26thOfNovember(&amazonCrawler().findAnnouncements(&item));
    }

    #[test]
    fn amazonArrivalTodayIsFoundInTheHtmlPartAlone() {
        // The tags and the U+202B between "Bestellnr." and the number must not hide it.
        let item = mailItem(&[AMAZON_ARRIVAL_TODAY_HTML], localTime(2026, 11, 26, 11, 21));
        assertArrivalOn26thOfNovember(&amazonCrawler().findAnnouncements(&item));
    }

    #[test]
    fn amazonCrawlerIgnoresOtherCarriers() {
        assert!(amazonCrawler().findAnnouncements(&itemOf(DPD_HTML)).is_empty());
    }

    // ---------------------------- Amazon, block mode ----------------------------

    const ORDER_2026_11_23: &str = include_str!("testdata/amazon-order-confirmation-2026-11-23.txt");
    const IN_DELIVERY_2026_11_26: &str = include_str!("testdata/amazon-in-delivery-2026-11-26.txt");
    const DELIVERED_2026_11_26: &str = include_str!("testdata/amazon-delivered-2026-11-26.txt");
    const ORDER_2026_12_07: &str = include_str!("testdata/amazon-order-confirmation-2026-12-07.txt");
    const IN_DELIVERY_HOURS_2026_12_21: &str = include_str!("testdata/amazon-in-delivery-hours-2026-12-21.txt");

    /// The "amazon-mail" entry of the config, in block mode.
    fn amazonBlockCrawler() -> RegexCrawler {
        let cfg = CrawlerConfig {
            namePrefix: Some("Amazon".to_string()),
            receiver: Some("Patrick - Musterstadt".to_string()),
            deliveryIdentifier: r"Bestellnr\.(?:\s|<[^>]*>|\p{Cf})*([0-9]{3}-[0-9]{7}-[0-9]{7})".to_string(),
            deliveryDateToday: vec!["Zustellung heute {Time} - {Time}".to_string()],
            deliveryDateRelativeDay: vec!["Ankunft {RelativeDay}".to_string()],
            deliveryDateFuture: vec!["Ankunft {Weekday}".to_string(), "Zustellung: {Weekday}".to_string()],
            deliveredMarker: Some(r"\bzugestellt\b".to_string()),
            productLine: Some(r"(?m)^\* (.+)$".to_string()),
            quantityLine: Some(r"Menge: (\d+)".to_string()),
            deleteOrderDeliveredMails: true,
            deleteProcessedMails: false,
            keepMailSubject: None,
        };
        RegexCrawler::new("amazon-mail", &cfg, testRules()).unwrap()
    }

    /// A mail with only its plain text part, with the line ends a mail really has.
    fn plainMail(text: &str, sentAt: chrono::DateTime<Local>) -> CrawlItem {
        let mut item = mailItem(&[], sentAt);
        item.plainText = Some(text.replace('\n', "\r\n"));
        item
    }

    fn titlesOf(announcement: &DeliveryAnnouncement) -> Vec<&str> {
        announcement.products.iter().map(|product| product.title.as_str()).collect()
    }

    fn fullDay(year: i32, month: u32, day: u32) -> Option<DeliveryWindow> {
        Some(DeliveryWindow {
            from: localTime(year, month, day, 8, 0),
            to: localTime(year, month, day, 20, 0),
        })
    }

    #[test]
    fn orderConfirmationYieldsOneBlockPerPackage() {
        // Sent Monday 2026-11-23: one order in three packages (Sa, Fr, Mi), and a second order.
        let blocks = amazonBlockCrawler().findAnnouncements(&plainMail(ORDER_2026_11_23, localTime(2026, 11, 23, 8, 55)));
        let ids: Vec<&str> = blocks.iter().map(|block| block.deliveryId.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "302-1111111-1111111",
                "302-1111111-1111111",
                "302-1111111-1111111",
                "302-2222222-2222222"
            ]
        );
        assert_eq!(blocks[0].window, fullDay(2026, 11, 28));
        assert_eq!(blocks[1].window, fullDay(2026, 11, 27));
        assert_eq!(blocks[2].window, fullDay(2026, 11, 25));
        assert_eq!(blocks[3].window, fullDay(2026, 11, 27));
        assert_eq!(titlesOf(&blocks[0]), vec!["product 1"]);
        assert_eq!(titlesOf(&blocks[1]), vec!["product 2", "product 3", "product 4", "product 5"]);
        assert_eq!(titlesOf(&blocks[2]), vec!["product 6", "product 7"]);
        assert_eq!(titlesOf(&blocks[3]), vec!["product 8"]);
        // The "Zugestellt" step of the progress bar at the top is not a delivery.
        assert!(blocks.iter().all(|block| !block.delivered));
        assert!(blocks.iter().all(|block| block.products.iter().all(|product| product.quantity == 1)));
    }

    #[test]
    fn orderConfirmationWithSeveralPackagesOfTheSameDay() {
        // Sent Monday 2026-12-07: the second order comes in three packages, Mi / Do / Mi.
        let blocks = amazonBlockCrawler().findAnnouncements(&plainMail(ORDER_2026_12_07, localTime(2026, 12, 7, 11, 21)));
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].deliveryId, "302-3333333-3333333");
        assert!(blocks[1..].iter().all(|block| block.deliveryId == "302-4444444-4444444"));
        assert_eq!(blocks[1].window, fullDay(2026, 12, 9));
        assert_eq!(blocks[2].window, fullDay(2026, 12, 10));
        assert_eq!(titlesOf(&blocks[2]), vec!["product 12"]);
        assert_eq!(blocks[3].window, fullDay(2026, 12, 9));
        assert_eq!(blocks[3].products.len(), 12);
    }

    #[test]
    fn inDeliveryMailYieldsTheShippedPackage() {
        // Only three of the four "Freitag" products of the order confirmation are in it.
        let blocks = amazonBlockCrawler().findAnnouncements(&plainMail(IN_DELIVERY_2026_11_26, localTime(2026, 11, 26, 11, 21)));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].window, fullDay(2026, 11, 26));
        assert!(!blocks[0].delivered);
        assert_eq!(titlesOf(&blocks[0]), vec!["product 4", "product 3", "product 2"]);
    }

    #[test]
    fn inDeliveryMailWithFullHoursYieldsTheWindowWithTolerance() {
        // "Zustellung heute 12h - 16h": full hours, no minutes. Sent 2026-12-21 11:04.
        let blocks = amazonBlockCrawler().findAnnouncements(&plainMail(IN_DELIVERY_HOURS_2026_12_21, localTime(2026, 12, 21, 11, 4)));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].deliveryId, "302-5555555-5555555");
        assert_eq!(
            blocks[0].window,
            Some(DeliveryWindow {
                from: localTime(2026, 12, 21, 10, 0),
                to: localTime(2026, 12, 21, 18, 0),
            })
        );
        assert!(!blocks[0].delivered);
        assert_eq!(titlesOf(&blocks[0]), vec!["product 25", "product 26", "product 27"]);
        assert_eq!(blocks[0].products[2].quantity, 2);
    }

    #[test]
    fn deliveredMailYieldsADeliveredBlockWithoutWindow() {
        let blocks = amazonBlockCrawler().findAnnouncements(&plainMail(DELIVERED_2026_11_26, localTime(2026, 11, 26, 17, 26)));
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].delivered);
        assert_eq!(blocks[0].window, None);
        assert_eq!(titlesOf(&blocks[0]), vec!["product 4", "product 3", "product 2"]);
    }

    #[test]
    fn blocksOfOtherReceiversAreSkipped() {
        // The order confirmation with the first package going to somebody else.
        let mixed = ORDER_2026_11_23.replacen("Patrick \u{2013} Musterstadt", "Erika \u{2013} Beispielort", 1);
        let blocks = amazonBlockCrawler().findAnnouncements(&plainMail(&mixed, localTime(2026, 11, 23, 8, 55)));
        assert_eq!(blocks.len(), 3);
        assert_eq!(titlesOf(&blocks[0]), vec!["product 2", "product 3", "product 4", "product 5"]);

        let foreign = IN_DELIVERY_2026_11_26.replace("Patrick \u{2013} Musterstadt", "Erika \u{2013} Beispielort");
        assert!(amazonBlockCrawler().findAnnouncements(&plainMail(&foreign, localTime(2026, 11, 26, 11, 21))).is_empty());
    }

    #[test]
    fn receiverIgnoresDashesWhitespaceAndCase() {
        // The config has a hyphen, the mail an en dash.
        assert_eq!(
            comparableReceiver("Patrick - Musterstadt"),
            comparableReceiver("Patrick \u{2013} Musterstadt")
        );
        assert_eq!(
            comparableReceiver("patrick-MUSTERSTADT"),
            comparableReceiver("Patrick \u{2014}  Musterstadt")
        );
        assert_ne!(
            comparableReceiver("Patrick - Musterstadt"),
            comparableReceiver("Erika - Beispielort")
        );
    }

    #[test]
    fn quantitiesAreReadAndRepeatedTitlesAdded() {
        let text = "Ankunft morgen\nPatrick \u{2013} Musterstadt\nBestellnr.\n305-0000000-0000001\n\
                    * product A\n  Menge: 2\n  9.99 EUR\n* product B\n  Menge: 1\n* product A\n  Menge: 1\n";
        let blocks = amazonBlockCrawler().findAnnouncements(&plainMail(text, localTime(2026, 11, 23, 8, 55)));
        let products: Vec<(&str, u32)> = blocks[0].products.iter().map(|p| (p.title.as_str(), p.quantity)).collect();
        assert_eq!(products, vec![("product A", 3), ("product B", 1)]);
    }

    #[test]
    fn blockModeNeedsThePlainTextPart() {
        // Only the HTML part: the order number is there, but no package can be read from it.
        let item = mailItem(&[AMAZON_ARRIVAL_TODAY_HTML], localTime(2026, 11, 26, 11, 21));
        assert!(amazonBlockCrawler().findAnnouncements(&item).is_empty());
    }

    // ---------------------------- Moving processed mails to the trash ----------------------------

    /// The Amazon crawler with `deleteProcessedMails`, keeping the order confirmations.
    fn trashingCrawler(deleteProcessedMails: bool) -> RegexCrawler {
        let cfg = CrawlerConfig {
            namePrefix: Some("Amazon".to_string()),
            receiver: Some("Patrick - Musterstadt".to_string()),
            deliveryIdentifier: r"Bestellnr\.(?:\s|<[^>]*>|\p{Cf})*([0-9]{3}-[0-9]{7}-[0-9]{7})".to_string(),
            deliveryDateToday: vec!["Zustellung heute {Time} - {Time}".to_string()],
            deliveryDateRelativeDay: vec!["Ankunft {RelativeDay}".to_string()],
            deliveryDateFuture: vec!["Ankunft {Weekday}".to_string(), "Zustellung: {Weekday}".to_string()],
            deliveredMarker: Some(r"\bzugestellt\b".to_string()),
            productLine: Some(r"(?m)^\* (.+)$".to_string()),
            quantityLine: Some(r"Menge: (\d+)".to_string()),
            deleteOrderDeliveredMails: false,
            deleteProcessedMails,
            keepMailSubject: Some("^Bestellt:".to_string()),
        };
        RegexCrawler::new("amazon-mail", &cfg, testRules()).unwrap()
    }

    /// Whether the crawler moves this mail to the trash, with the given subject.
    fn trashes(crawler: &RegexCrawler, text: &str, subject: &str, sentAt: chrono::DateTime<Local>) -> bool {
        let mut item = plainMail(text, sentAt);
        item.title = subject.to_string();
        let announcements = crawler.findAnnouncements(&item);
        crawler.trashesAfterProcessing(&item, &announcements)
    }

    #[test]
    fn processedMailsGoToTheTrashExceptTheKeptOnes() {
        let crawler = trashingCrawler(true);
        let order = localTime(2026, 11, 23, 8, 55);
        let inDelivery = localTime(2026, 11, 26, 11, 21);
        assert!(trashes(
            &crawler,
            IN_DELIVERY_2026_11_26,
            "In Zustellung: \u{201e}product 2...\u{201c}",
            inDelivery
        ));
        assert!(trashes(
            &crawler,
            DELIVERED_2026_11_26,
            "Zugestellt: \u{201e}product 2...\u{201c}",
            inDelivery
        ));
        // The whitelist: the order confirmation is kept.
        assert!(!trashes(
            &crawler,
            ORDER_2026_11_23,
            "Bestellt: \u{201e}product 2...\u{201c} und 4 weitere Artikel",
            order
        ));
        // Without a match in the subject it would go as well - it was understood completely.
        assert!(trashes(&crawler, ORDER_2026_11_23, "Your order", order));
    }

    #[test]
    fn aMailThatWasNotUnderstoodStays() {
        let crawler = trashingCrawler(true);
        // A block for this receiver without a window and without a delivery report: a cancellation,
        // a return, something new - nothing that may vanish unread.
        let cancelled = "Storniert\nPatrick \u{2013} Musterstadt\nBestellnr.\n305-0000000-0000001\n* product A\n  Menge: 1\n";
        assert!(!trashes(
            &crawler,
            cancelled,
            "Storniert: \u{201e}product A\u{201c}",
            localTime(2026, 11, 23, 8, 55)
        ));
        // Nothing for this receiver: not this crawler's mail at all.
        let foreign = IN_DELIVERY_2026_11_26.replace("Patrick \u{2013} Musterstadt", "Erika \u{2013} Beispielort");
        assert!(!trashes(&crawler, &foreign, "In Zustellung", localTime(2026, 11, 26, 11, 21)));
    }

    #[test]
    fn withoutDeleteProcessedMailsOnlyDeliveryReportsGo() {
        let crawler = trashingCrawler(false);
        assert!(!trashes(
            &crawler,
            IN_DELIVERY_2026_11_26,
            "In Zustellung",
            localTime(2026, 11, 26, 11, 21)
        ));
        // `deleteOrderDeliveredMails` is off in this crawler as well.
        assert!(!trashes(
            &crawler,
            DELIVERED_2026_11_26,
            "Zugestellt",
            localTime(2026, 11, 26, 17, 26)
        ));

        let deliveredOnly = amazonBlockCrawler();
        assert!(trashes(
            &deliveredOnly,
            DELIVERED_2026_11_26,
            "Zugestellt",
            localTime(2026, 11, 26, 17, 26)
        ));
        assert!(!trashes(
            &deliveredOnly,
            IN_DELIVERY_2026_11_26,
            "In Zustellung",
            localTime(2026, 11, 26, 11, 21)
        ));
    }
}
