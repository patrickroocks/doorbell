use crate::common::APP_PATHS;
use crate::crawlers::deliveryWindow::DeliveryWindow;
use crate::notifications::notifier::ThreadStore;

use chrono::{DateTime, Local, TimeZone, Utc};
use rusqlite::Connection;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use tracing::{error, info};

// Table and column names, used to build the SQL statements below.
const TABLE_NAME: &str = "deliveryAnnouncements";
const DELIVERY_ID_COL: &str = "deliveryId";
const PACKAGE_NO_COL: &str = "packageNo";
const SOURCE_COL: &str = "sourceName";
const CRAWLER_COL: &str = "crawlerName";
const RULE_ID_COL: &str = "ruleId";
const WINDOW_FROM_COL: &str = "windowFrom";
const WINDOW_TO_COL: &str = "windowTo";
const STATE_COL: &str = "state";
const FIRST_SEEN_COL: &str = "firstSeen";
const LAST_UPDATED_COL: &str = "lastUpdated";
const ANNOUNCED_AT_COL: &str = "announcedAt";

const PRODUCTS_TABLE: &str = "packageProducts";
const TITLE_COL: &str = "title";
const QUANTITY_COL: &str = "quantity";
const DELIVERED_COL: &str = "delivered";

const THREADS_TABLE: &str = "notificationThreads";
const MESSAGE_ID_COL: &str = "messageId";

const STATE_ACTIVE: &str = "active";
const STATE_EXPIRED: &str = "expired";
const STATE_DELIVERED: &str = "delivered";
const STATE_DONE: &str = "done";

/// Where a package stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnouncementState {
    /// The window is still to come or running. A rule in the doorbell service covers it - unless
    /// the rule could not be created, see `DeliveryAnnouncement::ruleId`.
    Active,
    /// The window has passed without a delivery report. Only for packages with products: a later
    /// mail with a window still ahead brings it back - Amazon is late now and then.
    Expired,
    /// Every product of the package was reported as delivered, and its rule deleted. Final.
    Delivered,
    /// Over for good: the window of a package without products has passed, its rule is gone, or its
    /// products moved to other packages. Kept, so the mails about it can never produce a rule again.
    Done,
}

impl AnnouncementState {
    fn asStr(&self) -> &'static str {
        match self {
            AnnouncementState::Active => STATE_ACTIVE,
            AnnouncementState::Expired => STATE_EXPIRED,
            AnnouncementState::Delivered => STATE_DELIVERED,
            AnnouncementState::Done => STATE_DONE,
        }
    }

    fn fromStr(stored: &str) -> Self {
        match stored {
            STATE_ACTIVE => AnnouncementState::Active,
            STATE_EXPIRED => AnnouncementState::Expired,
            STATE_DELIVERED => AnnouncementState::Delivered,
            // Anything unknown counts as finished: that is the state that does nothing.
            _ => AnnouncementState::Done,
        }
    }
}

impl fmt::Display for AnnouncementState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.asStr())
    }
}

/// One product of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageProduct {
    pub title: String,
    pub quantity: u32,
    /// Reported as delivered by a mail.
    pub delivered: bool,
}

/// One announced package and the doorbell rule that covers it.
///
/// A carrier whose delivery id is the package (a DHL piececode) has exactly one package, number 1,
/// without products. An Amazon order is split into several packages, numbered 1, 2, ... in the order
/// they became known, each with the products it contains.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryAnnouncement {
    /// The delivery id of the carrier, e.g. a DHL piececode or an Amazon order number.
    pub deliveryId: String,
    /// Number of the package within the delivery id, from 1. Never reused.
    pub packageNo: u32,
    pub sourceName: String,
    pub crawlerName: String,
    /// Id of the rule in the doorbell service. `None` if the doorbell service could not be reached
    /// when the package was announced, or once its rule was deleted.
    pub ruleId: Option<i64>,
    /// The window the doorbell service *knows*, not the one just parsed. The difference is what makes
    /// the reconciliation idempotent: as long as they are equal there is nothing to send. Without a
    /// rule it is the window that was announced.
    pub window: DeliveryWindow,
    pub state: AnnouncementState,
    /// Empty for a carrier whose delivery id is the package.
    pub products: Vec<PackageProduct>,
    pub firstSeen: DateTime<Local>,
    pub lastUpdated: DateTime<Local>,
    /// Send time of the mail that last described the package. A block of an older mail - read again
    /// after a re-scan or an update - must not undo what a newer one said.
    pub announcedAt: DateTime<Local>,
}

type PackageKey = (String, u32);

struct StoreInner {
    connection: Connection,
    announcements: HashMap<PackageKey, DeliveryAnnouncement>,
}

/// Maps delivery ids and their packages to the doorbell rules that cover them.
///
/// Built like the doorbell server's `RuleStore`: the whole table in memory behind one mutex that also
/// guards the connection, so the database and the memory can never drift apart, and cheaply cloneable
/// so the poll service and the HTTP handlers share it.
#[derive(Clone)]
pub struct AnnouncementStore {
    inner: Arc<Mutex<StoreInner>>,
}

impl AnnouncementStore {
    pub fn new() -> Self {
        let connection = Connection::open(&APP_PATHS.deliveryDbFile).unwrap_or_else(|e| {
            error!("Failed to open delivery database {}: {}", APP_PATHS.deliveryDbFile.display(), e);
            std::process::exit(1);
        });
        Self::withConnection(connection)
    }

    pub(crate) fn withConnection(connection: Connection) -> Self {
        Self::initSchema(&connection);

        let announcements = Self::loadFromDb(&connection);
        info!("Loaded {} delivery package(s)", announcements.len());

        AnnouncementStore {
            inner: Arc::new(Mutex::new(StoreInner { connection, announcements })),
        }
    }

    fn initSchema(connection: &Connection) {
        // An old table has to be migrated before `CREATE TABLE IF NOT EXISTS` would skip it.
        Self::migrateToPackages(connection);
        let schema = format!(
            "{}
             CREATE TABLE IF NOT EXISTS {PRODUCTS_TABLE} (
                 {DELIVERY_ID_COL} TEXT NOT NULL,
                 {PACKAGE_NO_COL}  INTEGER NOT NULL,
                 {TITLE_COL}       TEXT NOT NULL,
                 {QUANTITY_COL}    INTEGER NOT NULL,
                 {DELIVERED_COL}   INTEGER NOT NULL,
                 PRIMARY KEY ({DELIVERY_ID_COL}, {PACKAGE_NO_COL}, {TITLE_COL})
             );
             CREATE TABLE IF NOT EXISTS {THREADS_TABLE} (
                 {DELIVERY_ID_COL} TEXT PRIMARY KEY,
                 {MESSAGE_ID_COL}  TEXT NOT NULL
             );",
            Self::createTableSql(TABLE_NAME)
        );
        connection.execute_batch(&schema).unwrap_or_else(|e| {
            error!("Failed to initialize the announcement schema: {}", e);
            std::process::exit(1);
        });
    }

    /// The package table, under the given name. `ruleId` is NULL for a package without a rule.
    fn createTableSql(tableName: &str) -> String {
        format!(
            "CREATE TABLE IF NOT EXISTS {tableName} (
                 {DELIVERY_ID_COL}  TEXT NOT NULL,
                 {PACKAGE_NO_COL}   INTEGER NOT NULL,
                 {SOURCE_COL}       TEXT NOT NULL,
                 {CRAWLER_COL}      TEXT NOT NULL,
                 {RULE_ID_COL}      INTEGER,
                 {WINDOW_FROM_COL}  INTEGER NOT NULL,
                 {WINDOW_TO_COL}    INTEGER NOT NULL,
                 {STATE_COL}        TEXT NOT NULL,
                 {FIRST_SEEN_COL}   INTEGER NOT NULL,
                 {LAST_UPDATED_COL} INTEGER NOT NULL,
                 {ANNOUNCED_AT_COL} INTEGER NOT NULL,
                 PRIMARY KEY ({DELIVERY_ID_COL}, {PACKAGE_NO_COL})
             );"
        )
    }

    /// Databases of older versions have one row per delivery id, without a package number, and some
    /// declared `ruleId` as `NOT NULL`. SQLite cannot change a primary key, so the table is copied into
    /// the new layout - every old row becomes package 1. Once; afterwards the check finds nothing to do.
    fn migrateToPackages(connection: &Connection) {
        let tableExists = format!("SELECT COUNT(*) FROM pragma_table_info('{TABLE_NAME}')");
        let hasPackages = format!("SELECT COUNT(*) FROM pragma_table_info('{TABLE_NAME}') WHERE name = '{PACKAGE_NO_COL}'");
        let count = |sql: &str| connection.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap_or(0);
        if count(&tableExists) == 0 || count(&hasPackages) > 0 {
            return;
        }

        let migratedTable = format!("{TABLE_NAME}_migrated");
        let columns = format!(
            "{DELIVERY_ID_COL}, {SOURCE_COL}, {CRAWLER_COL}, {RULE_ID_COL}, {WINDOW_FROM_COL}, {WINDOW_TO_COL}, \
             {STATE_COL}, {FIRST_SEEN_COL}, {LAST_UPDATED_COL}"
        );
        let migration = format!(
            "BEGIN;
             DROP TABLE IF EXISTS {migratedTable};
             {create}
             INSERT INTO {migratedTable} ({PACKAGE_NO_COL}, {ANNOUNCED_AT_COL}, {columns}) \
                 SELECT 1, {LAST_UPDATED_COL}, {columns} FROM {TABLE_NAME};
             DROP TABLE {TABLE_NAME};
             ALTER TABLE {migratedTable} RENAME TO {TABLE_NAME};
             COMMIT;",
            create = Self::createTableSql(&migratedTable)
        );
        match connection.execute_batch(&migration) {
            Ok(()) => info!("Migrated {}: one row per package now", TABLE_NAME),
            Err(e) => {
                error!("Failed to migrate the announcement schema: {}", e);
                std::process::exit(1);
            }
        }
    }

    // --------------------------- Reads (in-memory) ---------------------------

    pub fn get(&self, deliveryId: &str, packageNo: u32) -> Option<DeliveryAnnouncement> {
        self.inner.lock().unwrap().announcements.get(&(deliveryId.to_string(), packageNo)).cloned()
    }

    /// All packages of a delivery id, by package number.
    pub fn packagesOf(&self, deliveryId: &str) -> Vec<DeliveryAnnouncement> {
        let inner = self.inner.lock().unwrap();
        let mut packages: Vec<DeliveryAnnouncement> =
            inner.announcements.values().filter(|a| a.deliveryId == deliveryId).cloned().collect();
        packages.sort_by_key(|a| a.packageNo);
        packages
    }

    /// All packages, the latest delivery window first - the one furthest in the future on top, for
    /// the web UI.
    pub fn all(&self) -> Vec<DeliveryAnnouncement> {
        let inner = self.inner.lock().unwrap();
        let mut all: Vec<DeliveryAnnouncement> = inner.announcements.values().cloned().collect();
        // Map order is arbitrary, so sort to keep the web UI stable.
        all.sort_by(|left, right| {
            right
                .window
                .from
                .cmp(&left.window.from)
                .then(right.window.to.cmp(&left.window.to))
                .then(left.deliveryId.cmp(&right.deliveryId))
                .then(left.packageNo.cmp(&right.packageNo))
        });
        all
    }

    pub fn countByState(&self, state: AnnouncementState) -> usize {
        self.inner.lock().unwrap().announcements.values().filter(|a| a.state == state).count()
    }

    /// The active packages whose window has passed by `now`, i.e. the deliveries that are over.
    pub fn activeAndPassed(&self, now: DateTime<Local>) -> Vec<DeliveryAnnouncement> {
        self.inner
            .lock()
            .unwrap()
            .announcements
            .values()
            .filter(|a| a.state == AnnouncementState::Active && a.window.to <= now)
            .cloned()
            .collect()
    }

    // --------------------------- Writes ---------------------------

    /// Stores packages, new or changed, together with their products - in one transaction, so a
    /// product moving from one package to another is never in both or in none.
    pub fn save(&self, packages: &[DeliveryAnnouncement]) {
        let mut inner = self.inner.lock().unwrap();
        let result = (|| -> rusqlite::Result<()> {
            let tx = inner.connection.unchecked_transaction()?;
            for package in packages {
                Self::writePackage(&tx, package)?;
            }
            tx.commit()
        })();
        match result {
            Ok(()) => {
                for package in packages {
                    inner.announcements.insert((package.deliveryId.clone(), package.packageNo), package.clone());
                }
            }
            Err(e) => error!(
                "Failed to store {} package(s) of delivery {}: {}",
                packages.len(),
                packages.first().map_or("?", |p| p.deliveryId.as_str()),
                e
            ),
        }
    }

    /// Stores one package, new or changed.
    pub fn upsert(&self, announcement: &DeliveryAnnouncement) {
        self.save(std::slice::from_ref(announcement));
    }

    fn writePackage(connection: &Connection, package: &DeliveryAnnouncement) -> rusqlite::Result<()> {
        let upsertPackage = format!(
            "INSERT OR REPLACE INTO {TABLE_NAME} ({DELIVERY_ID_COL}, {PACKAGE_NO_COL}, {SOURCE_COL}, {CRAWLER_COL}, \
             {RULE_ID_COL}, {WINDOW_FROM_COL}, {WINDOW_TO_COL}, {STATE_COL}, {FIRST_SEEN_COL}, {LAST_UPDATED_COL}, \
             {ANNOUNCED_AT_COL}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
        );
        connection.execute(
            &upsertPackage,
            rusqlite::params![
                package.deliveryId,
                package.packageNo,
                package.sourceName,
                package.crawlerName,
                package.ruleId,
                package.window.from.timestamp(),
                package.window.to.timestamp(),
                package.state.asStr(),
                package.firstSeen.timestamp(),
                package.lastUpdated.timestamp(),
                package.announcedAt.timestamp(),
            ],
        )?;

        let deleteProducts = format!("DELETE FROM {PRODUCTS_TABLE} WHERE {DELIVERY_ID_COL} = ?1 AND {PACKAGE_NO_COL} = ?2");
        connection.execute(&deleteProducts, rusqlite::params![package.deliveryId, package.packageNo])?;
        let insertProduct = format!(
            "INSERT OR REPLACE INTO {PRODUCTS_TABLE} ({DELIVERY_ID_COL}, {PACKAGE_NO_COL}, {TITLE_COL}, {QUANTITY_COL}, {DELIVERED_COL}) \
             VALUES (?1, ?2, ?3, ?4, ?5)"
        );
        for product in &package.products {
            connection.execute(
                &insertProduct,
                rusqlite::params![
                    package.deliveryId,
                    package.packageNo,
                    product.title,
                    product.quantity,
                    product.delivered
                ],
            )?;
        }
        Ok(())
    }

    /// Records the window the doorbell service now knows.
    pub fn setWindow(&self, deliveryId: &str, packageNo: u32, window: &DeliveryWindow, now: DateTime<Local>) {
        let Some(mut announcement) = self.get(deliveryId, packageNo) else {
            error!("Cannot update the window of unknown package {} ({})", deliveryId, packageNo);
            return;
        };
        announcement.window = window.clone();
        announcement.lastUpdated = now;
        self.upsert(&announcement);
    }

    /// Moves a package to another state. Nothing changes for a state that is already final.
    pub fn setState(&self, deliveryId: &str, packageNo: u32, state: AnnouncementState, now: DateTime<Local>) {
        let Some(mut announcement) = self.get(deliveryId, packageNo) else {
            return;
        };
        if announcement.state == state || matches!(announcement.state, AnnouncementState::Done | AnnouncementState::Delivered) {
            return;
        }
        announcement.state = state;
        announcement.lastUpdated = now;
        self.upsert(&announcement);
    }

    /// Drops the deliveries whose windows all ended before `cutoff`, with their products. Returns how
    /// many packages went.
    ///
    /// A delivery goes as a whole or not at all: an order whose last package is still recent keeps
    /// its old packages, so their numbers - and the rule names built from them - stay as they are.
    pub fn deleteEndedBefore(&self, cutoff: DateTime<Local>) -> usize {
        let deleteProducts = format!("DELETE FROM {PRODUCTS_TABLE} WHERE {DELIVERY_ID_COL} = ?1");
        let deletePackages = format!("DELETE FROM {TABLE_NAME} WHERE {DELIVERY_ID_COL} = ?1");
        // With the delivery, and those of deliveries a re-scan forgot and no mail brought back.
        let deleteThreads =
            format!("DELETE FROM {THREADS_TABLE} WHERE {DELIVERY_ID_COL} NOT IN (SELECT {DELIVERY_ID_COL} FROM {TABLE_NAME})");
        let mut inner = self.inner.lock().unwrap();

        let mut latestEnd: HashMap<&str, DateTime<Local>> = HashMap::new();
        for package in inner.announcements.values() {
            let end = latestEnd.entry(package.deliveryId.as_str()).or_insert(package.window.to);
            *end = (*end).max(package.window.to);
        }
        let old: Vec<String> = latestEnd.into_iter().filter(|(_, end)| *end < cutoff).map(|(id, _)| id.to_string()).collect();
        if old.is_empty() {
            return 0;
        }

        let result = (|| -> rusqlite::Result<usize> {
            let tx = inner.connection.unchecked_transaction()?;
            let mut count = 0;
            for deliveryId in &old {
                tx.execute(&deleteProducts, rusqlite::params![deliveryId])?;
                count += tx.execute(&deletePackages, rusqlite::params![deliveryId])?;
            }
            tx.execute(&deleteThreads, [])?;
            tx.commit()?;
            Ok(count)
        })();
        match result {
            Ok(count) => {
                inner.announcements.retain(|_, a| !old.contains(&a.deliveryId));
                count
            }
            Err(e) => {
                error!("Failed to delete old deliveries: {}", e);
                0
            }
        }
    }

    /// Drops every package of a source, for the "re-scan" button of the web UI. The rules in the
    /// doorbell service are left alone - they delete themselves at the end of their window.
    pub fn forgetSource(&self, sourceName: &str) {
        let deleteProducts = format!(
            "DELETE FROM {PRODUCTS_TABLE} WHERE {DELIVERY_ID_COL} IN \
             (SELECT {DELIVERY_ID_COL} FROM {TABLE_NAME} WHERE {SOURCE_COL} = ?1)"
        );
        let deletePackages = format!("DELETE FROM {TABLE_NAME} WHERE {SOURCE_COL} = ?1");
        let mut inner = self.inner.lock().unwrap();
        let result = (|| -> rusqlite::Result<usize> {
            let tx = inner.connection.unchecked_transaction()?;
            tx.execute(&deleteProducts, rusqlite::params![sourceName])?;
            let count = tx.execute(&deletePackages, rusqlite::params![sourceName])?;
            tx.commit()?;
            Ok(count)
        })();
        match result {
            Ok(count) => {
                inner.announcements.retain(|_, a| a.sourceName != sourceName);
                info!("Forgot {} delivery package(s) of source {}", count, sourceName);
            }
            Err(e) => error!("Failed to forget the packages of source {}: {}", sourceName, e),
        }
    }
}

impl ThreadStore for AnnouncementStore {
    /// The message id of the first notification about a delivery, which the later ones reply to so a
    /// mail client shows them as one thread. Not cached: read once per notification mail.
    fn threadOf(&self, deliveryId: &str) -> Option<String> {
        let sql = format!("SELECT {MESSAGE_ID_COL} FROM {THREADS_TABLE} WHERE {DELIVERY_ID_COL} = ?1");
        let inner = self.inner.lock().unwrap();
        match inner.connection.query_row(&sql, rusqlite::params![deliveryId], |row| row.get(0)) {
            Ok(messageId) => Some(messageId),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => {
                error!("Failed to read the notification thread of {}: {}", deliveryId, e);
                None
            }
        }
    }

    /// Makes `messageId` the start of the delivery's thread - unless it has one already, which stays.
    /// Kept when a re-scan forgets the delivery, so the notifications of the mails read again
    /// continue the thread; dropped with the delivery by `deleteEndedBefore`.
    fn startThread(&self, deliveryId: &str, messageId: &str) {
        let sql = format!("INSERT OR IGNORE INTO {THREADS_TABLE} ({DELIVERY_ID_COL}, {MESSAGE_ID_COL}) VALUES (?1, ?2)");
        let inner = self.inner.lock().unwrap();
        if let Err(e) = inner.connection.execute(&sql, rusqlite::params![deliveryId, messageId]) {
            error!("Failed to store the notification thread of {}: {}", deliveryId, e);
        }
    }
}

impl AnnouncementStore {
    // --------------------------- Loading ---------------------------

    fn loadFromDb(connection: &Connection) -> HashMap<PackageKey, DeliveryAnnouncement> {
        let mut products = Self::loadProducts(connection);
        let sql = format!(
            "SELECT {DELIVERY_ID_COL}, {PACKAGE_NO_COL}, {SOURCE_COL}, {CRAWLER_COL}, {RULE_ID_COL}, {WINDOW_FROM_COL}, \
             {WINDOW_TO_COL}, {STATE_COL}, {FIRST_SEEN_COL}, {LAST_UPDATED_COL}, {ANNOUNCED_AT_COL} FROM {TABLE_NAME}"
        );
        let mut stmt = match connection.prepare(&sql) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to prepare the announcement query: {}", e);
                return HashMap::new();
            }
        };
        let rows = stmt.query_map([], |row| {
            let state: String = row.get(7)?;
            Ok(DeliveryAnnouncement {
                deliveryId: row.get(0)?,
                packageNo: row.get(1)?,
                sourceName: row.get(2)?,
                crawlerName: row.get(3)?,
                ruleId: row.get(4)?,
                window: DeliveryWindow {
                    from: toLocal(row.get(5)?),
                    to: toLocal(row.get(6)?),
                },
                state: AnnouncementState::fromStr(&state),
                products: Vec::new(),
                firstSeen: toLocal(row.get(8)?),
                lastUpdated: toLocal(row.get(9)?),
                announcedAt: toLocal(row.get(10)?),
            })
        });
        match rows {
            Ok(iter) => iter
                .filter_map(|r| r.ok())
                .map(|mut a| {
                    let key = (a.deliveryId.clone(), a.packageNo);
                    a.products = products.remove(&key).unwrap_or_default();
                    (key, a)
                })
                .collect(),
            Err(e) => {
                error!("Failed to load the delivery packages: {}", e);
                HashMap::new()
            }
        }
    }

    fn loadProducts(connection: &Connection) -> HashMap<PackageKey, Vec<PackageProduct>> {
        let sql = format!(
            "SELECT {DELIVERY_ID_COL}, {PACKAGE_NO_COL}, {TITLE_COL}, {QUANTITY_COL}, {DELIVERED_COL} FROM {PRODUCTS_TABLE} \
             ORDER BY rowid"
        );
        let mut products: HashMap<PackageKey, Vec<PackageProduct>> = HashMap::new();
        let mut stmt = match connection.prepare(&sql) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to prepare the product query: {}", e);
                return products;
            }
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                (row.get::<_, String>(0)?, row.get::<_, u32>(1)?),
                PackageProduct {
                    title: row.get(2)?,
                    quantity: row.get(3)?,
                    delivered: row.get(4)?,
                },
            ))
        });
        match rows {
            Ok(iter) => {
                for (key, product) in iter.filter_map(|r| r.ok()) {
                    products.entry(key).or_default().push(product);
                }
            }
            Err(e) => error!("Failed to load the package products: {}", e),
        }
        products
    }
}

/// Local time of a stored unix timestamp. A timestamp out of range cannot happen for a value this
/// service wrote itself, so the epoch is a good enough fallback.
fn toLocal(timestamp: i64) -> DateTime<Local> {
    Utc.timestamp_opt(timestamp, 0).single().unwrap_or_else(|| Utc.timestamp_opt(0, 0).unwrap()).with_timezone(&Local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn localTime(day: u32, hour: u32) -> DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(2026, 12, day).unwrap().and_hms_opt(hour, 0, 0).unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    fn package(deliveryId: &str, packageNo: u32, ruleId: Option<i64>, products: &[&str]) -> DeliveryAnnouncement {
        DeliveryAnnouncement {
            deliveryId: deliveryId.to_string(),
            packageNo,
            sourceName: "mail".to_string(),
            crawlerName: "amazon-mail".to_string(),
            ruleId,
            window: DeliveryWindow {
                from: localTime(9, 8),
                to: localTime(9, 20),
            },
            state: AnnouncementState::Active,
            products: products
                .iter()
                .map(|title| PackageProduct {
                    title: title.to_string(),
                    quantity: 1,
                    delivered: false,
                })
                .collect(),
            firstSeen: localTime(7, 11),
            lastUpdated: localTime(7, 11),
            announcedAt: localTime(7, 11),
        }
    }

    fn packageEnding(deliveryId: &str, packageNo: u32, day: u32) -> DeliveryAnnouncement {
        let mut p = package(deliveryId, packageNo, None, &["Kissen"]);
        p.window = DeliveryWindow {
            from: localTime(day, 8),
            to: localTime(day, 20),
        };
        p
    }

    #[test]
    fn oldDeliveriesAreDeletedAsAWhole() {
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        store.save(&[
            packageEnding("old", 1, 1),
            // An order whose first package is old, but whose second one is still recent.
            packageEnding("mixed", 1, 1),
            packageEnding("mixed", 2, 20),
            packageEnding("recent", 1, 20),
        ]);

        assert_eq!(store.deleteEndedBefore(localTime(10, 0)), 1);
        assert!(store.packagesOf("old").is_empty());
        assert_eq!(store.packagesOf("mixed").len(), 2);
        assert_eq!(store.packagesOf("recent").len(), 1);
        // Nothing left to delete.
        assert_eq!(store.deleteEndedBefore(localTime(10, 0)), 0);
    }

    #[test]
    fn aThreadStartsOnceAndGoesWithItsDelivery() {
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        store.save(&[packageEnding("old", 1, 1), packageEnding("recent", 1, 20)]);
        assert_eq!(store.threadOf("old"), None);

        store.startThread("old", "<first@d2d>");
        store.startThread("recent", "<first@d2d>");
        // A later message does not take over a thread that has started.
        store.startThread("old", "<second@d2d>");
        assert_eq!(store.threadOf("old").as_deref(), Some("<first@d2d>"));

        store.deleteEndedBefore(localTime(10, 0));
        assert_eq!(store.threadOf("old"), None);
        assert_eq!(store.threadOf("recent").as_deref(), Some("<first@d2d>"));
    }

    #[test]
    fn allListsTheLatestWindowFirst() {
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        store.save(&[packageEnding("a", 1, 5), packageEnding("b", 1, 20), packageEnding("c", 1, 12)]);
        let order: Vec<String> = store.all().into_iter().map(|p| p.deliveryId).collect();
        assert_eq!(order, vec!["b", "c", "a"]);
    }

    /// A database file shared by two store instances, so a test can look at what a restart loads.
    fn tempDb(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("delivery2door-test-{}-{}.sqlite", name, std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn packagesAndProductsSurviveARestart() {
        let path = tempDb("packages");
        let store = AnnouncementStore::withConnection(Connection::open(&path).unwrap());
        store.save(&[
            package("302-4444444-4444444", 1, Some(40), &["Lichterkette", "Wandbehang"]),
            package("302-4444444-4444444", 2, None, &["Heißklebesticks"]),
            package("123456789012", 1, Some(32), &[]),
        ]);

        let reloaded = AnnouncementStore::withConnection(Connection::open(&path).unwrap());
        let packages = reloaded.packagesOf("302-4444444-4444444");
        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0], store.get("302-4444444-4444444", 1).unwrap());
        assert_eq!(packages[1].ruleId, None);
        assert_eq!(packages[1].products[0].title, "Heißklebesticks");
        assert!(reloaded.get("123456789012", 1).unwrap().products.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn savingAPackageReplacesItsProducts() {
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        store.upsert(&package(
            "302-1111111-1111111",
            2,
            Some(41),
            &["Wandteppich", "Kleinteilboxen", "Etikettendrucker", "Gießkanne"],
        ));
        store.upsert(&package(
            "302-1111111-1111111",
            2,
            Some(41),
            &["Wandteppich", "Kleinteilboxen", "Etikettendrucker"],
        ));
        let products = &store.get("302-1111111-1111111", 2).unwrap().products;
        assert_eq!(products.len(), 3);
    }

    #[test]
    fn finalStatesAreNotLeft() {
        let store = AnnouncementStore::withConnection(Connection::open_in_memory().unwrap());
        store.upsert(&package("302-1111111-1111111", 1, Some(41), &["Nagellack"]));
        store.setState("302-1111111-1111111", 1, AnnouncementState::Delivered, localTime(8, 9));
        store.setState("302-1111111-1111111", 1, AnnouncementState::Expired, localTime(8, 21));
        assert_eq!(store.get("302-1111111-1111111", 1).unwrap().state, AnnouncementState::Delivered);
    }

    #[test]
    fn oldSchemaWithoutPackagesIsMigrated() {
        let path = tempDb("migration");
        {
            // The table as older versions created it: one row per delivery id, rule id mandatory.
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE deliveryAnnouncements (
                     deliveryId TEXT PRIMARY KEY, sourceName TEXT NOT NULL, crawlerName TEXT NOT NULL,
                     ruleId INTEGER NOT NULL, windowFrom INTEGER NOT NULL, windowTo INTEGER NOT NULL,
                     state TEXT NOT NULL, firstSeen INTEGER NOT NULL, lastUpdated INTEGER NOT NULL);
                 INSERT INTO deliveryAnnouncements VALUES ('12345', 'mail', 'dhl-mail', 32, 1, 2, 'done', 3, 4);",
            )
            .unwrap();
        }

        let store = AnnouncementStore::withConnection(Connection::open(&path).unwrap());
        // The old row is package 1 now ...
        let old = store.get("12345", 1).expect("old row has to survive the migration");
        assert_eq!(old.ruleId, Some(32));
        assert_eq!(old.state, AnnouncementState::Done);
        // ... and packages without a rule can be stored.
        store.upsert(&package("302-3333333-3333333", 1, None, &["Spannbettlaken"]));
        let reloaded = AnnouncementStore::withConnection(Connection::open(&path).unwrap());
        assert_eq!(reloaded.get("302-3333333-3333333", 1).unwrap().ruleId, None);
        let _ = std::fs::remove_file(&path);
    }
}
