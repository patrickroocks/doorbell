use crate::crawlers::crawler::{DeliveryAnnouncement, Product};
use crate::crawlers::deliveryWindow::{DatePatterns, WindowRules, findWindow};
use crate::util::textNormalize::normalizeForParsing;

use chrono::{DateTime, Local};
use regex::Regex;
use tracing::debug;

/// The patterns of a crawler in block mode, compiled.
///
/// Block mode is for mails that announce several packages, each in a block of its own - Amazon lists
/// every package of an order separately, with its own day and its own products:
///
/// ```text
/// Ankunft Mittwoch                <- day line: the window of this block
/// Patrick – Musterstadt           <- receiver
/// Bestellnr.                      <- delivery id, where the block is cut
/// 302-4444444-4444444
/// https://www.amazon.de/...
/// * Wandbehang Galaxie            <- products, up to the next delivery id
///   Menge: 1
/// ```
pub struct BlockPatterns {
    pub productLine: Regex,
    pub quantityLine: Option<Regex>,
    pub deliveredMarker: Option<Regex>,
    /// Already in the form `comparableReceiver` produces.
    pub receiver: Option<String>,
}

/// One announcement per block of the text.
///
/// The text is cut at every delivery id. A block's own lines are split around its id:
///
/// * before the id - after the previous block's last product - stand the day line and the receiver,
/// * after the id, up to the next one, stand its products.
///
/// A block whose receiver is not the configured one is skipped: it is somebody else's parcel.
pub fn findBlocks(
    text: &str,
    deliveryIdentifier: &Regex,
    patterns: &BlockPatterns,
    datePatterns: &DatePatterns,
    rules: &WindowRules,
    sentAt: DateTime<Local>,
) -> Vec<DeliveryAnnouncement> {
    let ids: Vec<(usize, usize, String)> = deliveryIdentifier
        .captures_iter(text)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            // Group 1 is the id; patterns without a group deliver the whole match instead.
            let id = captures.get(1).unwrap_or(whole).as_str().to_string();
            Some((whole.start(), whole.end(), id))
        })
        .collect();

    let mut announcements = Vec::new();
    let mut previousEnd = 0;
    for (index, (start, end, deliveryId)) in ids.iter().enumerate() {
        let nextStart = ids.get(index + 1).map_or(text.len(), |next| next.0);
        let before = &text[previousEnd..*start];
        let after = &text[*end..nextStart];
        previousEnd = *end;

        // The previous block's products stand before this block's day line, so they are cut off -
        // a product title must not be read as a day.
        let head = match patterns.productLine.find_iter(before).last() {
            Some(lastProduct) => &before[lastProduct.end()..],
            None => before,
        };

        if let Some(receiver) = &patterns.receiver {
            let receiverLine = head.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("");
            if comparableReceiver(receiverLine) != *receiver {
                debug!(
                    "Skipping block of {} for \"{}\": not the configured receiver",
                    deliveryId, receiverLine
                );
                continue;
            }
        }

        let delivered = patterns.deliveredMarker.as_ref().is_some_and(|marker| marker.is_match(head));
        // A delivered block names the day it arrived, not a window to open the door in.
        let window = if delivered {
            None
        } else {
            findWindow(&normalizeForParsing(head), datePatterns, rules, sentAt)
        };

        announcements.push(DeliveryAnnouncement {
            deliveryId: deliveryId.clone(),
            window,
            products: findProducts(after, patterns),
            delivered,
        });
    }
    announcements
}

/// The products of one block, each with the quantity that follows its line.
fn findProducts(block: &str, patterns: &BlockPatterns) -> Vec<Product> {
    let lines: Vec<regex::Captures<'_>> = patterns.productLine.captures_iter(block).collect();
    let mut products: Vec<Product> = Vec::new();
    for (index, captures) in lines.iter().enumerate() {
        let Some(whole) = captures.get(0) else { continue };
        let title = comparableTitle(captures.get(1).unwrap_or(whole).as_str());
        if title.is_empty() {
            continue;
        }
        // The quantity stands between this product line and the next one.
        let nextStart = lines.get(index + 1).and_then(|next| next.get(0)).map_or(block.len(), |next| next.start());
        let details = &block[whole.end()..nextStart];
        let quantity = patterns
            .quantityLine
            .as_ref()
            .and_then(|pattern| pattern.captures(details))
            .and_then(|found| found.get(1))
            .and_then(|number| number.as_str().parse().ok())
            .unwrap_or(1);

        // The same article twice in one package is one product with the summed quantity.
        match products.iter_mut().find(|product| product.title == title) {
            Some(product) => product.quantity += quantity,
            None => products.push(Product { title, quantity }),
        }
    }
    products
}

/// A product title as it is compared between mails: whitespace runs collapsed, trimmed.
fn comparableTitle(title: &str) -> String {
    title.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A receiver line as it is compared with the config: lower case, every dash a "-", no whitespace.
///
/// The mail writes "Patrick – Musterstadt" with an en dash, the config is typed by hand with a hyphen.
pub fn comparableReceiver(receiver: &str) -> String {
    receiver
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            other => other,
        })
        .flat_map(char::to_lowercase)
        .collect()
}
