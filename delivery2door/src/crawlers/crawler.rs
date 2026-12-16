use crate::common::CrawlItem;
use crate::crawlers::deliveryWindow::DeliveryWindow;

/// One product of a package, as a mail lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Product {
    /// The title with whitespace runs collapsed - the identity of the product within an order.
    pub title: String,
    pub quantity: u32,
}

/// One announced delivery: what is coming and when.
#[derive(Debug)]
pub struct DeliveryAnnouncement {
    pub deliveryId: String,
    /// `None` if the crawler has no date patterns configured or none of them matched - and for a
    /// delivered package.
    pub window: Option<DeliveryWindow>,
    /// What the package contains. Only a crawler in block mode knows this; empty for the others,
    /// whose delivery id already is the package (a DHL piececode).
    pub products: Vec<Product>,
    /// The block reports the package as delivered instead of announcing it.
    pub delivered: bool,
}

/// Extracts delivery announcements out of a fetched document.
///
/// A crawler knows the format of the announcement (DHL mail, ...) but not where it came from - the
/// source has already reduced everything to a `CrawlItem`.
pub trait Crawler: Send + Sync {
    /// Name of the crawler as configured in the "crawlers" section.
    fn name(&self) -> &str;

    /// What the rules of this crawler are named after, e.g. "DHL" or "Amazon". Empty if the crawler
    /// does not say, in which case the global default is used.
    fn namePrefix(&self) -> &str;

    /// All announcements found in the item. One document announces one delivery window but may
    /// mention several delivery ids, which then share that window.
    fn findAnnouncements(&self, item: &CrawlItem) -> Vec<DeliveryAnnouncement>;

    /// Whether the item goes to the trash once it is processed, judged by what this crawler found in
    /// it - see `deleteOrderDeliveredMails`, `deleteProcessedMails` and `keepMailSubject`. Only asked
    /// for an item with announcements.
    fn trashesAfterProcessing(&self, item: &CrawlItem, announcements: &[DeliveryAnnouncement]) -> bool;
}
